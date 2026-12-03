use std::path::{Path, PathBuf};

use anyhow::Context;
use directories::ProjectDirs;

#[derive(Debug, Clone)]
pub struct DataLayout {
    pub root: PathBuf,
}

impl DataLayout {
    pub fn resolve(override_dir: Option<&Path>) -> anyhow::Result<Self> {
        let root = if let Some(path) = override_dir {
            path.to_path_buf()
        } else {
            ProjectDirs::from("io", "world-qc", "wqc-miner")
                .context("could not resolve platform data directory")?
                .data_dir()
                .to_path_buf()
        };
        Ok(Self { root })
    }

    /// Creates the data directories. `keys/`, the node key and `settings.toml`
    /// (which holds `node_key`) are made readable by their owner only, including
    /// files an older miner wrote with the umask.
    pub fn ensure_dirs(&self) -> anyhow::Result<()> {
        let keys = self.root.join("keys");
        std::fs::create_dir_all(&self.root)?;
        // Created owner-only, so it is never open between creation and restrict.
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        if !keys.is_dir() {
            builder.create(&keys)?;
        }
        std::fs::create_dir_all(self.root.join("logs"))?;
        restrict(&keys, 0o700)?;
        for path in [self.node_private_key_path(), self.settings_path()] {
            if path.exists() {
                restrict(&path, 0o600)?;
            }
        }
        Ok(())
    }

    pub fn settings_path(&self) -> PathBuf {
        self.root.join("settings.toml")
    }

    pub fn node_private_key_path(&self) -> PathBuf {
        self.root.join("keys").join("node_private_key.b64")
    }

    pub fn node_db_path(&self) -> PathBuf {
        self.root.join("node.db")
    }

    pub fn core_socket_path(&self) -> PathBuf {
        self.root.join("wqc-core.sock")
    }

    pub fn core_log_path(&self) -> PathBuf {
        self.root.join("logs").join("core.log")
    }

    pub fn node_log_path(&self) -> PathBuf {
        self.root.join("logs").join("node.log")
    }
}

/// Writes `contents` to `path`, readable and writable by its owner only.
pub fn write_private(path: &Path, contents: &str) -> anyhow::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options
        .open(path)
        .with_context(|| format!("open {}", path.display()))?;
    // `mode` applies only when the file is created.
    restrict(path, 0o600)?;
    std::io::Write::write_all(&mut file, contents.as_bytes())
        .with_context(|| format!("write {}", path.display()))
}

/// Sets `path`'s Unix permission bits; elsewhere the platform's defaults stand.
fn restrict(path: &Path, mode: u32) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
            .with_context(|| format!("restrict {}", path.display()))?;
    }
    #[cfg(not(unix))]
    let _ = (path, mode);
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::config::MinerSettings;
    use crate::keys::ensure_node_private_key;

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new(name: &str) -> Self {
            let root =
                std::env::temp_dir().join(format!("wqc-miner-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            Self(root)
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    // The node key and settings.toml (node_key) are readable by their owner
    // only, whatever the umask.
    #[test]
    fn keys_and_settings_are_private() {
        let root = TempRoot::new("private");
        let layout = DataLayout {
            root: root.0.clone(),
        };
        layout.ensure_dirs().unwrap();
        ensure_node_private_key(&layout).unwrap();
        MinerSettings::default().save(&layout).unwrap();
        assert_eq!(mode(&layout.root.join("keys")), 0o700);
        assert_eq!(mode(&layout.node_private_key_path()), 0o600);
        assert_eq!(mode(&layout.settings_path()), 0o600);
    }

    // A save while running (admin PUT /api/settings) does not pass through
    // ensure_dirs: rewriting an existing file makes it private too.
    #[test]
    fn a_rewritten_settings_file_is_private() {
        let root = TempRoot::new("rewrite");
        let layout = DataLayout {
            root: root.0.clone(),
        };
        std::fs::create_dir_all(&layout.root).unwrap();
        std::fs::write(layout.settings_path(), "x").unwrap();
        std::fs::set_permissions(
            layout.settings_path(),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        MinerSettings::default().save(&layout).unwrap();
        assert_eq!(mode(&layout.settings_path()), 0o600);
    }

    // Files an older miner wrote with the umask are tightened at startup.
    #[test]
    fn existing_files_are_tightened() {
        let root = TempRoot::new("tighten");
        let layout = DataLayout {
            root: root.0.clone(),
        };
        let keys = layout.root.join("keys");
        std::fs::create_dir_all(&keys).unwrap();
        std::fs::set_permissions(&keys, std::fs::Permissions::from_mode(0o755)).unwrap();
        for path in [layout.node_private_key_path(), layout.settings_path()] {
            std::fs::write(&path, "x").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        layout.ensure_dirs().unwrap();
        assert_eq!(mode(&keys), 0o700);
        assert_eq!(mode(&layout.node_private_key_path()), 0o600);
        assert_eq!(mode(&layout.settings_path()), 0o600);
    }
}
