use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context;
use serde::{Deserialize, Serialize};
use yaml_edit::{Document, Sequence};

#[derive(Clone)]
pub struct Config(pub Arc<InnerConfig>);

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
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

#[derive(Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct File {
    /// Absolute path. Defaults to `$KUBECONFIG`, then `~/.kube/config`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kubeconfig: Option<PathBuf>,
    pub forwards: Vec<InnerConfig>,
}

/// See the tests below for the file format. A missing file is an empty config.
pub fn load() -> anyhow::Result<File> {
    Ok(read(&path()?)?.1)
}

pub fn add_forward(forward: &InnerConfig) -> anyhow::Result<()> {
    let path = path()?;
    let (text, mut file) = read(&path)?;
    file.forwards.push(forward.clone());
    let text = render(&text, &file, |list| {
        // Parsed from serde's output rather than built by hand, so quoting and field order match.
        let item = serde_yaml::to_string(forward).ok()?;
        list.push(item.parse::<Document>().ok()?.as_mapping()?);
        Some(())
    })?;
    write(&path, &text)
}

pub fn remove_forward(forward: &InnerConfig) -> anyhow::Result<()> {
    let path = path()?;
    let (text, mut file) = read(&path)?;
    // Looked up in the file itself, which may have been edited by hand since it was loaded.
    let Some(idx) = file.forwards.iter().position(|other| other == forward) else {
        return Ok(());
    };
    file.forwards.remove(idx);
    let text = render(&text, &file, |list| list.remove(idx).map(|_| ()))?;
    write(&path, &text)
}

/// The file's text and its parsed content.
fn read(path: &Path) -> anyhow::Result<(String, File)> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Default::default()),
        Err(e) => {
            return Err(e).with_context(|| format!("Failed to read config file {}", path.display()))
        }
    };
    let file = serde_yaml::from_str(&text)
        .with_context(|| format!("Failed to parse config file {}", path.display()))?;
    Ok((text, file))
}

/// `file` as YAML. Applies `edit` to the `forwards` list of the existing `text` when that
/// works, which keeps comments and formatting. Otherwise `file` is serialized from scratch.
fn render(
    text: &str,
    file: &File,
    edit: impl FnOnce(&Sequence) -> Option<()>,
) -> anyhow::Result<String> {
    let edited = text.parse::<Document>().ok().and_then(|doc| {
        edit(&doc.get_sequence("forwards")?)?;
        Some(doc.to_string())
    });
    // The edited text is only trusted if it reads back as exactly the intended config.
    match edited.filter(|text| serde_yaml::from_str::<File>(text).is_ok_and(|read| read == *file)) {
        Some(text) => Ok(text),
        None => serde_yaml::to_string(file).context("Failed to serialize config"),
    }
}

fn write(path: &Path, text: &str) -> anyhow::Result<()> {
    // Write a sibling file and rename it, so a crash mid-write cannot truncate the config.
    let tmp = path.with_extension("yaml.tmp");
    std::fs::create_dir_all(
        path.parent()
            .context("Config path has no parent directory")?,
    )
    .and_then(|_| std::fs::write(&tmp, text))
    .and_then(|_| std::fs::rename(&tmp, path))
    .with_context(|| format!("Failed to write config file {}", path.display()))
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
        assert!(!serde_yaml::to_string(&file).unwrap().contains("kubeconfig"));

        assert!(serde_yaml::from_str::<File>("forwrds: []").is_err());
    }

    fn forward(pod: &str, local_port: u16) -> InnerConfig {
        InnerConfig {
            // Needs quoting in YAML.
            context: "arn:aws:eks:eu-west-1:123:cluster/x".into(),
            pod: pod.into(),
            namespace: "default".into(),
            pod_port: 80,
            local_port,
        }
    }

    #[test]
    fn edits_keep_comments() {
        let text = "\
# my forwards
kubeconfig: /home/me/.kube/other-config  # work cluster

forwards:
  # the database
  - context: staging
    namespace: default  # ns
    pod: postgres-0
    pod_port: 5432
    local_port: 15432
# the end
";
        let mut file: File = serde_yaml::from_str(text).unwrap();

        // Add: everything already in the file is still there, followed by the new item.
        file.forwards.push(forward("web-0", 8080));
        let added = render(text, &file, |list| {
            let item = serde_yaml::to_string(&file.forwards[1]).ok()?;
            list.push(item.parse::<Document>().ok()?.as_mapping()?);
            Some(())
        })
        .unwrap();
        for kept in [
            "# my forwards",
            "# work cluster",
            "# the database",
            "# ns",
            "# the end",
        ] {
            assert!(added.contains(kept), "{kept} is missing from:\n{added}");
        }
        assert_eq!(serde_yaml::from_str::<File>(&added).unwrap(), file);

        // Remove: the other item and the comments outside the list stay.
        file.forwards.remove(0);
        let removed = render(&added, &file, |list| list.remove(0).map(|_| ())).unwrap();
        for kept in ["# my forwards", "# work cluster", "# the end", "web-0"] {
            assert!(removed.contains(kept), "{kept} is missing from:\n{removed}");
        }
        assert_eq!(serde_yaml::from_str::<File>(&removed).unwrap(), file);

        // Removing the last item leaves a valid, empty list.
        file.forwards.clear();
        let emptied = render(&removed, &file, |list| list.remove(0).map(|_| ())).unwrap();
        assert_eq!(serde_yaml::from_str::<File>(&emptied).unwrap(), file);
        assert!(emptied.contains("# work cluster"), "{emptied}");
    }

    #[test]
    fn falls_back_to_a_full_rewrite() {
        let file = File {
            kubeconfig: None,
            forwards: vec![forward("web-0", 8080)],
        };
        // No file yet, so there is no list to edit.
        let fresh = render("", &file, |_| Some(())).unwrap();
        assert_eq!(serde_yaml::from_str::<File>(&fresh).unwrap(), file);
        // An edit that does not produce the intended config is thrown away.
        let wrong = render("forwards: []\n", &file, |_| Some(())).unwrap();
        assert_eq!(serde_yaml::from_str::<File>(&wrong).unwrap(), file);
    }
}
