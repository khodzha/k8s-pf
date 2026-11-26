use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::path::Path;

use anyhow::Context;
use config::{Config, InnerConfig, Kind};
use forwarding::E;
use k8s_openapi::api::core::v1::{Namespace, Pod, PodSpec, Service, ServiceSpec};
use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;
use kube::api::ListParams;
use kube::config::{KubeConfigOptions, Kubeconfig};
use kube::Api;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::runtime::Runtime;
use tokio::sync::watch;
use tracing::{error, info, warn};

/// Owns the tokio runtime that every cluster call and forward runs on.
pub struct K8s {
    runtime: Runtime,
    kubeconfig: Kubeconfig,
}

/// A running forward. Dropping it stops its listeners and closes its connections.
pub struct Forward {
    _stop: watch::Sender<bool>,
}

impl K8s {
    /// `kubeconfig` defaults to `$KUBECONFIG`, then `~/.kube/config`.
    pub fn new(kubeconfig: Option<&Path>) -> anyhow::Result<Self> {
        let kubeconfig = match kubeconfig {
            Some(path) => Kubeconfig::read_from(path),
            None => Kubeconfig::read(),
        }
        .context("Failed to read kubeconfig")?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .context("Failed to start the tokio runtime")?;

        Ok(Self {
            runtime,
            kubeconfig,
        })
    }

    pub fn contexts(&self) -> Vec<String> {
        let contexts = self.kubeconfig.contexts.iter();
        contexts.map(|context| context.name.clone()).collect()
    }

    /// The context kubectl would use, if the kubeconfig names one that exists.
    pub fn current_context(&self) -> Option<String> {
        let current = self.kubeconfig.current_context.clone()?;
        self.contexts().contains(&current).then_some(current)
    }

    /// The namespace kubectl would use for `context`.
    pub fn default_namespace(&self, context: &str) -> String {
        let mut contexts = self.kubeconfig.contexts.iter();
        contexts
            .find(|named| named.name == context)
            .and_then(|named| named.context.namespace.clone())
            .unwrap_or_else(|| "default".to_owned())
    }

    /// The future resolves once the local listeners are bound and accepting connections.
    pub fn forward(&self, config: Config) -> (Forward, impl Future<Output = anyhow::Result<()>>) {
        let (stop, shutdown_rx) = watch::channel(false);
        let started = self.spawn(start_forward(config, self.kubeconfig.clone(), shutdown_rx));
        (Forward { _stop: stop }, started)
    }

    pub fn namespaces(&self, context: String) -> impl Future<Output = anyhow::Result<Vec<String>>> {
        let kubeconfig = self.kubeconfig.clone();
        self.spawn(async move {
            let client = build_client(&context, kubeconfig).await?;
            let list = Api::<Namespace>::all(client)
                .list(&ListParams::default())
                .await?;
            Ok(list
                .items
                .into_iter()
                .filter_map(|ns| ns.metadata.name)
                .collect())
        })
    }

    /// The names of the namespace's pods or services, each with the first TCP port it declares.
    pub fn targets(
        &self,
        context: String,
        namespace: String,
        kind: Kind,
    ) -> impl Future<Output = anyhow::Result<Vec<(String, Option<u16>)>>> {
        let kubeconfig = self.kubeconfig.clone();
        self.spawn(async move {
            let client = build_client(&context, kubeconfig).await?;
            let params = ListParams::default();
            Ok(match kind {
                Kind::Pod => {
                    let list = Api::<Pod>::namespaced(client, &namespace)
                        .list(&params)
                        .await?;
                    let pods = list.items.into_iter();
                    pods.filter_map(|pod| Some((pod.metadata.name?, first_tcp_port(pod.spec))))
                        .collect()
                }
                Kind::Service => {
                    let list = Api::<Service>::namespaced(client, &namespace)
                        .list(&params)
                        .await?;
                    let services = list.items.into_iter();
                    services
                        .filter_map(|svc| Some((svc.metadata.name?, first_service_port(svc.spec))))
                        .collect()
                }
            })
        })
    }

    /// Runs `future` on the tokio runtime. The result can be awaited from any executor.
    fn spawn<T: Send + 'static>(
        &self,
        future: impl Future<Output = anyhow::Result<T>> + Send + 'static,
    ) -> impl Future<Output = anyhow::Result<T>> {
        let task = self.runtime.spawn(future);
        async move { task.await? }
    }
}

fn first_tcp_port(spec: Option<PodSpec>) -> Option<u16> {
    let ports = spec?
        .containers
        .into_iter()
        .flat_map(|c| c.ports.unwrap_or_default());
    ports
        // An unset protocol means TCP.
        .filter(|port| port.protocol.as_deref().unwrap_or("TCP") == "TCP")
        .find_map(|port| u16::try_from(port.container_port).ok())
}

fn first_service_port(spec: Option<ServiceSpec>) -> Option<u16> {
    let ports = spec?.ports.unwrap_or_default().into_iter();
    ports
        .filter(|port| port.protocol.as_deref().unwrap_or("TCP") == "TCP")
        .find_map(|port| u16::try_from(port.port).ok())
}

/// The pod and port that a connection for `config` goes to. A service is resolved on every
/// connection, so a forward keeps working when the pods behind it are replaced.
async fn resolve(client: &kube::Client, config: &InnerConfig) -> anyhow::Result<(String, u16)> {
    if config.kind == Kind::Pod {
        return Ok((config.name.clone(), config.remote_port));
    }

    let services = Api::<Service>::namespaced(client.clone(), &config.namespace);
    let spec = services.get(&config.name).await?.spec.unwrap_or_default();
    let selector = spec.selector.clone().unwrap_or_default();
    anyhow::ensure!(
        !selector.is_empty(),
        "the service has no selector to find its pods by"
    );
    let labels: Vec<_> = selector
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect();
    let params = ListParams::default().labels(&labels.join(","));
    let pods = Api::<Pod>::namespaced(client.clone(), &config.namespace);
    pick_backend(config.remote_port, spec, pods.list(&params).await?.items)
}

/// What kubectl does for `port-forward service/...`: a ready pod behind the service, and the
/// container port that the service port maps to.
fn pick_backend(
    service_port: u16,
    spec: ServiceSpec,
    pods: Vec<Pod>,
) -> anyhow::Result<(String, u16)> {
    let mut ports = spec.ports.unwrap_or_default().into_iter();
    let port = ports
        .find(|port| port.port == i32::from(service_port))
        .with_context(|| format!("the service has no port {service_port}"))?;
    let pod = pods
        .into_iter()
        .find(is_ready)
        .context("the service has no ready pod")?;

    let container_port = match port.target_port {
        // Unset means the same number as the service port.
        None => i32::from(service_port),
        Some(IntOrString::Int(number)) => number,
        Some(IntOrString::String(name)) => {
            let containers = pod.spec.into_iter().flat_map(|spec| spec.containers);
            let mut ports = containers.flat_map(|container| container.ports.unwrap_or_default());
            ports
                .find(|port| port.name.as_deref() == Some(name.as_str()))
                .with_context(|| format!("the pod has no port named {name}"))?
                .container_port
        }
    };
    Ok((
        pod.metadata.name.context("the pod has no name")?,
        u16::try_from(container_port).context("the target port is out of range")?,
    ))
}

fn is_ready(pod: &Pod) -> bool {
    let conditions = pod
        .status
        .as_ref()
        .and_then(|status| status.conditions.as_ref());
    pod.metadata.deletion_timestamp.is_none()
        && conditions.is_some_and(|conditions| {
            conditions
                .iter()
                .any(|c| c.type_ == "Ready" && c.status == "True")
        })
}

async fn start_forward(
    config: Config,
    kubeconfig: Kubeconfig,
    shutdown_rx: watch::Receiver<bool>,
) -> anyhow::Result<()> {
    let client = build_client(&config.0.context, kubeconfig).await?;

    // Bind both addresses before accepting on either, so a failure leaves nothing half-started.
    let mut listeners = vec![];
    for addr in [
        SocketAddr::from(("::1".parse::<IpAddr>().unwrap(), config.0.local_port)),
        SocketAddr::from(("127.0.0.1".parse::<IpAddr>().unwrap(), config.0.local_port)),
    ] {
        let listener = TcpListener::bind(addr)
            .await
            .with_context(|| format!("Failed to bind {addr}"))?;
        listeners.push(listener);
    }

    for listener in listeners {
        let config = config.clone();
        let client = client.clone();
        let mut shutdown_rx = shutdown_rx.clone();

        tokio::task::spawn(async move {
            loop {
                match shutdown_rx.has_changed() {
                    Err(_) => break,
                    Ok(_) => {
                        if *shutdown_rx.borrow_and_update() {
                            break;
                        }
                    }
                }

                let (mut socket, peer) = tokio::select! {
                    accepted = listener.accept() => match accepted {
                        Ok(v) => v,
                        Err(e) => {
                            error!("Failed to accept client, reason = {:?}", e);
                            continue;
                        }
                    },
                    // Stop waiting for clients as soon as the forward is stopped; the top of the
                    // loop then sees the new state and leaves.
                    _ = shutdown_rx.changed() => continue,
                };

                if let Err(e) = socket.set_nodelay(true) {
                    error!("Failed to set nodelay, reason = {:?}", e);
                    continue;
                }

                info!(
                    port = config.0.local_port,
                    podspec = config.podspec(),
                    ?peer,
                    "Accepted new connection"
                );

                let config = config.clone();
                let client = client.clone();
                let shutdown_rx = shutdown_rx.clone();

                tokio::task::spawn(async move {
                    let (pod, port) = match resolve(&client, &config.0).await {
                        Ok(target) => target,
                        Err(e) => {
                            error!("Failed to resolve {} = {:?}", config.podspec(), e);
                            return;
                        }
                    };
                    let pods: Api<Pod> = Api::namespaced(client, &config.0.namespace);

                    let mut p = match pods.portforward(&pod, &[port]).await {
                        Ok(p) => p,
                        Err(e) => {
                            error!("Pods error = {:?}", e);
                            return;
                        }
                    };

                    info!(pod, port, "Portforwarder set up correctly");

                    let mut stream = p.take_stream(port).unwrap();
                    match forwarding::process_socket(&mut socket, &mut stream, shutdown_rx).await {
                        E::ClientSocketClosed => {}
                        E::ClientSocketErr(_) => {}
                        E::KubeSocketErr(_) | E::KubeSocketClosed => {
                            if let Err(e) = socket.shutdown().await {
                                warn!("Failed to shutdown socket, reason = {:?}", e);
                            }
                        }
                        E::Exit => {
                            return;
                        }
                    }
                });
            }
        });
    }

    info!(
        "Forwarding {}, local port = {}, remote port = {}",
        config.podspec(),
        config.0.local_port,
        config.0.remote_port
    );

    Ok(())
}

async fn build_client(context: &str, kubeconfig: Kubeconfig) -> anyhow::Result<kube::Client> {
    let opts = KubeConfigOptions {
        context: Some(context.to_owned()),
        cluster: None,
        user: None,
    };
    let config = kube::Config::from_custom_kubeconfig(kubeconfig, &opts)
        .await
        .map_err(|e| {
            error!("Error& loading config = {:?}", e);
            e
        })?;
    let client = kube::Client::try_from(config).map_err(|e| {
        error!("Error creating kube client = {:?}", e);
        e
    })?;

    Ok(client)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_port_maps_to_a_ready_pod() {
        let spec: ServiceSpec = serde_yaml::from_str(
            "
ports:
  - port: 80
    targetPort: http
  - port: 9090
    targetPort: 9091
  - port: 5432
",
        )
        .unwrap();
        let pod = |name: &str, ready: &str| -> Pod {
            serde_yaml::from_str(&format!(
                "
metadata:
  name: {name}
spec:
  containers:
    - name: app
      ports:
        - name: http
          containerPort: 8080
status:
  conditions:
    - type: Ready
      status: '{ready}'
"
            ))
            .unwrap()
        };
        let pods = || vec![pod("starting", "False"), pod("serving", "True")];

        // A named target port is looked up on the pod, and the pod that is not ready is skipped.
        let backend = pick_backend(80, spec.clone(), pods()).unwrap();
        assert_eq!(backend, ("serving".to_owned(), 8080));
        // A numeric target port is used as it is.
        assert_eq!(pick_backend(9090, spec.clone(), pods()).unwrap().1, 9091);
        // Without a target port, the service port is also the container port.
        assert_eq!(pick_backend(5432, spec.clone(), pods()).unwrap().1, 5432);

        assert!(pick_backend(1234, spec.clone(), pods()).is_err());
        assert!(pick_backend(80, spec, vec![pod("starting", "False")]).is_err());
    }
}

pub mod config;
mod forwarding;
