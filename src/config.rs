use crate::i18n::LangSetting;
use anyhow::Context as _;
use directories::{ProjectDirs, UserDirs};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub username: Option<String>,
    pub lang: LangSetting,
    pub ascii_paths: bool,
    pub mount_point: Option<PathBuf>,
    pub current_term_ttl_secs: u64,
    pub past_term_ttl_secs: u64,
    pub max_disk_cache_mb: u64,
    pub max_concurrency: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            username: None,
            lang: LangSetting::Auto,
            ascii_paths: false,
            mount_point: None,
            current_term_ttl_secs: 15 * 60,
            past_term_ttl_secs: 24 * 60 * 60,
            max_disk_cache_mb: 2048,
            max_concurrency: 6,
        }
    }
}

#[derive(Debug, Clone)]
pub struct AppPaths {
    pub config_dir: PathBuf,
    pub cache_dir: PathBuf,
}

impl AppPaths {
    pub fn resolve() -> anyhow::Result<Self> {
        let proj = ProjectDirs::from("com", "3bfuse", "3bfuse")
            .context("could not determine application directories")?;

        let config_dir = std::env::var_os("BB3FUSE_CONFIG_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| proj.config_dir().to_path_buf());

        let cache_dir = std::env::var_os("BB3FUSE_CACHE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| proj.cache_dir().to_path_buf());

        Ok(Self {
            config_dir,
            cache_dir,
        })
    }

    pub fn ensure_dirs(&self) -> anyhow::Result<()> {
        fs::create_dir_all(&self.config_dir)
            .with_context(|| format!("create config dir {}", self.config_dir.display()))?;
        fs::create_dir_all(&self.cache_dir)
            .with_context(|| format!("create cache dir {}", self.cache_dir.display()))?;
        fs::create_dir_all(self.blobs_dir())
            .with_context(|| format!("create blobs dir {}", self.blobs_dir().display()))?;
        Ok(())
    }

    pub fn config_file(&self) -> PathBuf {
        self.config_dir.join("config.toml")
    }

    pub fn cookies_file(&self) -> PathBuf {
        self.cache_dir.join("cookies.json")
    }

    pub fn metadata_db(&self) -> PathBuf {
        self.cache_dir.join("metadata.db")
    }

    pub fn blobs_dir(&self) -> PathBuf {
        self.cache_dir.join("blobs")
    }

    pub fn ipc_socket(&self) -> PathBuf {
        self.cache_dir.join("control.sock")
    }

    pub fn pid_file(&self) -> PathBuf {
        self.cache_dir.join("3bfuse.pid")
    }

    pub fn daemon_log(&self) -> PathBuf {
        self.cache_dir.join("daemon.log")
    }

    pub fn default_mount_point(&self) -> PathBuf {
        if let Some(user_dirs) = UserDirs::new() {
            user_dirs.home_dir().join("Blackboard")
        } else {
            PathBuf::from("/tmp/Blackboard")
        }
    }
}

impl Config {
    pub fn load(paths: &AppPaths) -> anyhow::Result<Self> {
        let path = paths.config_file();
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw =
            fs::read_to_string(&path).with_context(|| format!("read config {}", path.display()))?;
        let cfg: Self =
            toml::from_str(&raw).with_context(|| format!("parse config {}", path.display()))?;
        Ok(cfg)
    }

    pub fn save(&self, paths: &AppPaths) -> anyhow::Result<()> {
        paths.ensure_dirs()?;
        let path = paths.config_file();
        let body = toml::to_string_pretty(self).context("serialize config")?;
        write_private_file(&path, body.as_bytes())
            .with_context(|| format!("write config {}", path.display()))?;
        Ok(())
    }

    pub fn effective_mount_point(
        &self,
        cli_override: Option<PathBuf>,
        paths: &AppPaths,
    ) -> PathBuf {
        let raw = cli_override
            .or_else(|| self.mount_point.clone())
            .unwrap_or_else(|| paths.default_mount_point());
        expand_tilde(raw)
    }
}

pub fn expand_tilde(path: PathBuf) -> PathBuf {
    let Some(s) = path.to_str() else {
        return path;
    };
    if s == "~" {
        return UserDirs::new()
            .map(|u| u.home_dir().to_path_buf())
            .unwrap_or(path);
    }
    if let Some(rest) = s.strip_prefix("~/")
        && let Some(user_dirs) = UserDirs::new()
    {
        return user_dirs.home_dir().join(rest);
    }
    path
}

pub fn write_private_file(path: &Path, content: &[u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        let mut f = fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(path)?;
        f.write_all(content)?;
        f.sync_all()?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        fs::write(path, content)
    }
}
