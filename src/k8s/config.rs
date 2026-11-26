use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use serde::Deserialize;

#[derive(Clone)]
pub struct Config(pub Arc<InnerConfig>);

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InnerConfig {
    pub context: String,
    pub pod: String,
    pub namespace: String,
    pub pod_port: u16,
    pub local_port: u16,
}

impl From<InnerConfig> for Config {
    fn from(config: InnerConfig) -> Self {
        Self(Arc::new(config))
    }
}

impl Config {
    pub fn podspec(&self) -> String {
        format!("{}/{}", self.0.namespace, self.0.pod)
    }
}

/// `$XDG_CONFIG_HOME/k8s-pf/config.yaml` (default `~/.config`) on Linux,
/// `~/Library/Application Support` on macOS, `%APPDATA%` on Windows.
pub fn path() -> anyhow::Result<PathBuf> {
    let dir = dirs_next::config_dir().context("Could not determine the config directory")?;
    Ok(dir.join("k8s-pf").join("config.yaml"))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct File {
    /// Absolute path. Defaults to `$KUBECONFIG`, then `~/.kube/config`.
    pub kubeconfig: Option<PathBuf>,
    pub forwards: Vec<InnerConfig>,
}

/// See the test below for the file format.
pub fn load() -> anyhow::Result<File> {
    let path = path()?;
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("Failed to read config file {}", path.display()))?;
    serde_yaml::from_str(&text)
        .with_context(|| format!("Failed to parse config file {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_config_file() {
        let yaml = "
kubeconfig: /home/me/.kube/other-config
forwards:
  - context: staging
    namespace: default
    pod: postgres-0
    pod_port: 5432
    local_port: 15432
";
        let file: File = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(file.kubeconfig, Some("/home/me/.kube/other-config".into()));
        assert_eq!(file.forwards.len(), 1);
        assert_eq!(
            Config::from(file.forwards[0].clone()).podspec(),
            "default/postgres-0"
        );
        assert_eq!(file.forwards[0].local_port, 15432);

        let file: File = serde_yaml::from_str("forwards: []").unwrap();
        assert_eq!(file.kubeconfig, None);

        assert!(serde_yaml::from_str::<File>("forwrds: []").is_err());
    }
}
