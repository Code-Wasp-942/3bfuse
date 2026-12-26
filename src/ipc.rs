use crate::cache::CacheStats;
use crate::vfs::Vfs;
use anyhow::Context as _;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Notify;

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum IpcRequest {
    Status,
    Refresh { path: Option<String> },
    Unmount,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct MountStatus {
    pub pid: u32,
    pub mount_point: String,
    pub username: Option<String>,
    pub locale: String,
    pub ascii_paths: bool,
    pub inode_count: usize,
    pub cache: CacheStats,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum IpcResponse {
    Status(MountStatus),
    Refreshed { invalidated: usize },
    Unmounting,
    Error { message: String },
}

pub async fn run_ipc_server(
    socket_path: PathBuf,
    mount_point: PathBuf,
    username: Option<String>,
    vfs: Arc<Vfs>,
    shutdown: Arc<Notify>,
) -> anyhow::Result<()> {
    if socket_path.exists() {
        let _ = std::fs::remove_file(&socket_path);
    }
    if let Some(parent) = socket_path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let listener = UnixListener::bind(&socket_path)
        .with_context(|| format!("bind IPC socket {}", socket_path.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600));
    }

    loop {
        tokio::select! {
            _ = shutdown.notified() => break,
            accept_res = listener.accept() => {
                let Ok((stream, _)) = accept_res else {
                    continue;
                };
                let vfs = vfs.clone();
                let shutdown = shutdown.clone();
                let mount_point = mount_point.clone();
                let username = username.clone();
                tokio::spawn(async move {
                    if let Err(e) = handle_client(stream, &mount_point, username, vfs, shutdown).await {
                        log::debug!("IPC client error: {e}");
                    }
                });
            }
        }
    }

    let _ = std::fs::remove_file(&socket_path);
    Ok(())
}

async fn handle_client(
    stream: UnixStream,
    mount_point: &Path,
    username: Option<String>,
    vfs: Arc<Vfs>,
    shutdown: Arc<Notify>,
) -> anyhow::Result<()> {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    reader.read_line(&mut line).await?;

    let req: IpcRequest = serde_json::from_str(line.trim())?;
    let resp = match req {
        IpcRequest::Status => IpcResponse::Status(MountStatus {
            pid: std::process::id(),
            mount_point: mount_point.display().to_string(),
            username,
            locale: match vfs.i18n.locale {
                crate::i18n::Locale::En => "en".to_string(),
                crate::i18n::Locale::Zh => "zh".to_string(),
            },
            ascii_paths: vfs.i18n.ascii_paths,
            inode_count: vfs.inode_count(),
            cache: vfs.cache_stats(),
        }),
        IpcRequest::Refresh { path } => match vfs.refresh(path.as_deref()) {
            Ok(invalidated) => IpcResponse::Refreshed { invalidated },
            Err(e) => IpcResponse::Error {
                message: e.to_string(),
            },
        },
        IpcRequest::Unmount => {
            shutdown.notify_waiters();
            IpcResponse::Unmounting
        }
    };

    let mut payload = serde_json::to_string(&resp)?;
    payload.push('\n');
    write_half.write_all(payload.as_bytes()).await?;
    write_half.flush().await?;
    Ok(())
}

pub async fn send_ipc(socket_path: &Path, req: &IpcRequest) -> anyhow::Result<IpcResponse> {
    let mut stream = UnixStream::connect(socket_path)
        .await
        .with_context(|| format!("connect to IPC socket {}", socket_path.display()))?;
    let mut payload = serde_json::to_string(req)?;
    payload.push('\n');
    stream.write_all(payload.as_bytes()).await?;
    stream.flush().await?;

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).await?;
    let resp: IpcResponse = serde_json::from_str(line.trim())?;
    Ok(resp)
}
