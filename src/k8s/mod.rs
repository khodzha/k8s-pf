use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::path::Path;

use anyhow::Context;
use config::Config;
use forwarding::E;
use k8s_openapi::api::core::v1::{Namespace, Pod, PodSpec};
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

    /// Pod names, each with the first TCP port its containers declare.
    pub fn pods(
        &self,
        context: String,
        namespace: String,
    ) -> impl Future<Output = anyhow::Result<Vec<(String, Option<u16>)>>> {
        let kubeconfig = self.kubeconfig.clone();
        self.spawn(async move {
            let client = build_client(&context, kubeconfig).await?;
            let pods = Api::<Pod>::namespaced(client, &namespace);
            let list = pods.list(&ListParams::default()).await?;
            Ok(list
                .items
                .into_iter()
                .filter_map(|pod| Some((pod.metadata.name?, first_tcp_port(pod.spec))))
                .collect())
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
                    let pods: Api<Pod> = Api::namespaced(client, &config.0.namespace);

                    let mut p = match pods.portforward(&config.0.pod, &[config.0.pod_port]).await {
                        Ok(p) => p,
                        Err(e) => {
                            error!("Pods error = {:?}", e);
                            return;
                        }
                    };

                    info!(
                        pod = config.0.pod,
                        pod_port = config.0.pod_port,
                        "Portforwarder set up correctly"
                    );

                    let mut stream = p.take_stream(config.0.pod_port).unwrap();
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
        config.0.pod_port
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

pub mod config;
mod forwarding;
