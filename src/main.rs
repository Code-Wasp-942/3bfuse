mod agent;
mod auth;
mod blackboard;
mod cache;
mod config;
mod fuse_fs;
mod i18n;
mod ipc;
mod markdown;
mod models;
mod repo;
mod sync;
mod vfs;

use anyhow::Context as _;
use auth::{AuthManager, store_password};
use blackboard::BlackboardClient;
use cache::CacheStore;
use clap::{Parser, Subcommand};
use config::{AppPaths, Config};
use fuse_fs::FuseMount;
use i18n::{I18n, LangSetting};
use ipc::{IpcRequest, IpcResponse, run_ipc_server, send_ipc};
use repo::LiveBlackboardRepo;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead as _, Write as _};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;
use vfs::Vfs;

#[derive(Parser)]
#[command(
    name = "3bfuse",
    version,
    about = "Mount Peking University Blackboard (course.pku.edu.cn) as a read-only macFUSE filesystem"
)]
struct Cli {
    /// Interface & mount language (auto, en, zh)
    #[arg(long, global = true, env = "BB3FUSE_LANG")]
    lang: Option<LangSetting>,

    /// Keep mounted directory/file names in English even when UI/Markdown uses Chinese
    #[arg(long, global = true)]
    ascii_paths: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Sign in to PKU IAAA and store credentials in macOS Keychain
    Login {
        /// PKU student/staff ID
        #[arg(short, long)]
        username: Option<String>,
        /// Read password from stdin instead of prompting interactively
        #[arg(long)]
        password_stdin: bool,
        /// Mobile OTP token code (if enabled on your account)
        #[arg(long, default_value = "")]
        otp_code: String,
        /// Graphical CAPTCHA code (if requested by IAAA)
        #[arg(long, default_value = "")]
        rand_code: String,
    },
    /// Clear saved cookies and remove credentials from macOS Keychain
    Logout,
    /// Mount Blackboard at the target directory (default: ~/Blackboard)
    Mount {
        /// Directory where the filesystem will be mounted
        mount_point: Option<PathBuf>,
        /// Run in the background as a detached daemon
        #[arg(short, long)]
        daemon: bool,
    },
    /// Unmount the mounted Blackboard filesystem
    Unmount {
        /// Mount point to unmount (defaults to configured mount point)
        mount_point: Option<PathBuf>,
    },
    /// Show status of the running mount and cache statistics
    Status,
    /// Invalidate cached metadata and refresh from Blackboard
    Refresh {
        /// Optional relative path inside the mount (e.g. Current/操作系统)
        path: Option<String>,
    },
    /// Inspect or clear local metadata and downloaded file cache
    Cache {
        #[command(subcommand)]
        action: CacheAction,
    },
    /// Show or update configuration
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// Install, uninstall, or inspect macOS LaunchAgent for auto-mount at login
    Agent {
        #[command(subcommand)]
        action: AgentAction,
    },
    /// Inspect a virtual path directly without mounting (useful for diagnostics)
    Inspect {
        /// Virtual path inside the filesystem (e.g. /, /Current, /Terms/...)
        #[arg(default_value = "/")]
        path: String,
    },
}

#[derive(Subcommand)]
enum CacheAction {
    /// Show metadata & blob cache size
    Show,
    /// Clear all cached metadata and downloaded files
    Clear,
}

#[derive(Subcommand)]
enum ConfigAction {
    /// Print current configuration
    Show,
    /// Set language (auto, en, zh)
    SetLang { lang: LangSetting },
    /// Toggle ASCII mounted path names (true/false)
    SetAsciiPaths { enabled: bool },
    /// Set default mount point
    SetMountPoint { path: PathBuf },
    /// Set current-term metadata TTL in seconds
    SetCurrentTtl { seconds: u64 },
    /// Set past-term metadata TTL in seconds
    SetPastTtl { seconds: u64 },
    /// Set maximum local disk blob cache size in MiB
    SetMaxCacheMb { mb: u64 },
}

#[derive(Subcommand)]
enum AgentAction {
    /// Install & load macOS LaunchAgent
    Install { mount_point: Option<PathBuf> },
    /// Unload & remove macOS LaunchAgent
    Uninstall,
    /// Show LaunchAgent status
    Status,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    let cli = Cli::parse();
    let paths = AppPaths::resolve()?;
    let mut cfg = Config::load(&paths)?;

    let effective_lang = cli.lang.unwrap_or(cfg.lang);
    let effective_ascii = cli.ascii_paths || cfg.ascii_paths;
    let i18n = I18n::new(effective_lang.resolve(), effective_ascii);

    match cli.command {
        Commands::Login {
            username,
            password_stdin,
            otp_code,
            rand_code,
        } => {
            cmd_login(
                &paths,
                &mut cfg,
                username,
                password_stdin,
                otp_code,
                rand_code,
                i18n,
            )
            .await
        }
        Commands::Logout => cmd_logout(&paths, &mut cfg, i18n),
        Commands::Mount {
            mount_point,
            daemon,
        } => {
            let mp = cfg.effective_mount_point(mount_point, &paths);
            if daemon {
                cmd_mount_daemon(&paths, &mp, effective_lang, effective_ascii, i18n).await
            } else {
                cmd_mount_foreground(&paths, &cfg, mp, i18n).await
            }
        }
        Commands::Unmount { mount_point } => {
            let mp = cfg.effective_mount_point(mount_point, &paths);
            cmd_unmount(&paths, &mp, i18n).await
        }
        Commands::Status => cmd_status(&paths, i18n).await,
        Commands::Refresh { path } => cmd_refresh(&paths, path, i18n).await,
        Commands::Cache { action } => cmd_cache(&paths, &cfg, action, i18n),
        Commands::Config { action } => cmd_config(&paths, &mut cfg, action, i18n),
        Commands::Agent { action } => match action {
            AgentAction::Install { mount_point } => {
                let mp = cfg.effective_mount_point(mount_point, &paths);
                agent::install(&paths, &mp, effective_lang, effective_ascii, i18n)
            }
            AgentAction::Uninstall => agent::uninstall(i18n),
            AgentAction::Status => agent::status(i18n),
        },
        Commands::Inspect { path } => cmd_inspect(&paths, &cfg, &path, i18n).await,
    }
}

async fn cmd_login(
    paths: &AppPaths,
    cfg: &mut Config,
    username_opt: Option<String>,
    password_stdin: bool,
    mut otp_code: String,
    rand_code: String,
    i18n: I18n,
) -> anyhow::Result<()> {
    paths.ensure_dirs()?;

    let username = match username_opt {
        Some(u) if !u.trim().is_empty() => u.trim().to_string(),
        _ => {
            print!(
                "{}: ",
                i18n.t("PKU Username (student/staff ID)", "北大学号 / 职工号")
            );
            io::stdout().flush()?;
            let mut input = String::new();
            io::stdin().lock().read_line(&mut input)?;
            input.trim().to_string()
        }
    };
    anyhow::ensure!(
        !username.is_empty(),
        "{}",
        i18n.t("Username cannot be empty.", "学号不能为空。")
    );

    let password = if password_stdin {
        let mut line = String::new();
        io::stdin().lock().read_line(&mut line)?;
        line.trim_end_matches(&['\r', '\n'][..]).to_string()
    } else {
        let prompt = format!("{}: ", i18n.t("IAAA Password", "IAAA 密码"));
        rpassword::prompt_password(prompt).context("read password")?
    };
    anyhow::ensure!(
        !password.is_empty(),
        "{}",
        i18n.t("Password cannot be empty.", "密码不能为空。")
    );

    let auth = Arc::new(AuthManager::new(paths, Some(username.clone()), i18n)?);

    if otp_code.is_empty()
        && !password_stdin
        && let Ok(true) = auth.requires_otp(&username).await
    {
        print!("{}: ", i18n.t("OTP Code", "手机令牌验证码"));
        io::stdout().flush()?;
        let mut line = String::new();
        io::stdin().lock().read_line(&mut line)?;
        otp_code = line.trim().to_string();
    }

    println!(
        "{}",
        i18n.t(
            "Signing in via PKU IAAA...",
            "正在通过北大统一身份认证登录..."
        )
    );
    auth.login(&username, &password, &otp_code, &rand_code)
        .await?;

    let bb = BlackboardClient::new(auth.clone(), cfg.max_concurrency);
    let profile = bb
        .profile()
        .await
        .context("verify Blackboard REST API session after login")?;

    store_password(&username, &password)?;
    cfg.username = Some(username.clone());
    cfg.save(paths)?;

    println!(
        "{}: {} ({})",
        i18n.t("Logged in as", "登录成功"),
        if profile.given_name.is_empty() {
            profile.user_name
        } else {
            profile.given_name
        },
        username
    );
    Ok(())
}

fn cmd_logout(paths: &AppPaths, cfg: &mut Config, i18n: I18n) -> anyhow::Result<()> {
    let auth = AuthManager::new(paths, cfg.username.clone(), i18n)?;
    auth.clear_session()?;
    cfg.username = None;
    cfg.save(paths)?;
    println!(
        "{}",
        i18n.t(
            "Logged out and removed saved credentials.",
            "已退出登录并清除已保存的凭据。"
        )
    );
    Ok(())
}

async fn cmd_mount_daemon(
    paths: &AppPaths,
    mount_point: &PathBuf,
    lang: LangSetting,
    ascii_paths: bool,
    i18n: I18n,
) -> anyhow::Result<()> {
    paths.ensure_dirs()?;

    if send_ipc(&paths.ipc_socket(), &IpcRequest::Status)
        .await
        .is_ok()
    {
        anyhow::bail!(
            "{}",
            i18n.t(
                "3bfuse is already running. Run `3bfuse status` or `3bfuse unmount` first.",
                "3bfuse 已在运行。请先执行 `3bfuse status` 或 `3bfuse unmount`。"
            )
        );
    }

    let exe = std::env::current_exe().context("locate 3bfuse executable")?;
    let log_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(paths.daemon_log())
        .with_context(|| format!("open daemon log {}", paths.daemon_log().display()))?;
    let log_err = log_file.try_clone()?;

    let mut cmd = Command::new(exe);
    match lang {
        LangSetting::En => {
            cmd.args(["--lang", "en"]);
        }
        LangSetting::Zh => {
            cmd.args(["--lang", "zh"]);
        }
        LangSetting::Auto => {}
    }
    if ascii_paths {
        cmd.arg("--ascii-paths");
    }
    cmd.arg("mount")
        .arg(mount_point)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_err));

    let child = cmd.spawn().context("spawn 3bfuse daemon")?;
    let pid = child.id();

    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(150)).await;
        if let Ok(IpcResponse::Status(st)) =
            send_ipc(&paths.ipc_socket(), &IpcRequest::Status).await
        {
            println!(
                "{} {} (PID {})",
                i18n.t("Mounted Blackboard at", "已挂载教学网至"),
                st.mount_point,
                st.pid
            );
            return Ok(());
        }
    }

    anyhow::bail!(
        "{} (PID {pid}, log: {})",
        i18n.t(
            "Daemon started but mount did not become ready in time",
            "后台进程已启动，但挂载未在超时时间内就绪"
        ),
        paths.daemon_log().display()
    );
}

async fn cmd_mount_foreground(
    paths: &AppPaths,
    cfg: &Config,
    mount_point: PathBuf,
    i18n: I18n,
) -> anyhow::Result<()> {
    paths.ensure_dirs()?;
    fs::create_dir_all(&mount_point)
        .with_context(|| format!("create mount point {}", mount_point.display()))?;

    let auth = Arc::new(AuthManager::new(paths, cfg.username.clone(), i18n)?);
    let bb = Arc::new(BlackboardClient::new(auth.clone(), cfg.max_concurrency));

    // Verify existing cookies or perform Keychain re-auth before mounting.
    let profile = match bb.profile().await {
        Ok(p) => p,
        Err(e) => {
            anyhow::bail!(
                "{}: {e:#}",
                i18n.t(
                    "Authentication failed (run `3bfuse login` first)",
                    "认证失败（请先运行 `3bfuse login`）"
                )
            );
        }
    };
    log::info!(
        "authenticated as {} ({})",
        profile.given_name,
        profile.user_name
    );

    let cache = Arc::new(CacheStore::open(paths, cfg.max_disk_cache_mb)?);
    let source = Arc::new(LiveBlackboardRepo::new(bb.clone(), cache));
    let vfs = Arc::new(Vfs::new(source, cfg.clone(), i18n));
    let handle = tokio::runtime::Handle::current();

    let session = FuseMount::mount(vfs.clone(), handle, &mount_point, i18n.volume_name())
        .with_context(|| format!("mount macFUSE at {}", mount_point.display()))?;

    let _ = fs::write(paths.pid_file(), std::process::id().to_string());

    println!(
        "{} {}",
        i18n.t("Mounted PKU Blackboard at", "已挂载北大教学网至"),
        mount_point.display()
    );

    let shutdown = Arc::new(Notify::new());
    let ipc_task = tokio::spawn(run_ipc_server(
        paths.ipc_socket(),
        mount_point.clone(),
        auth.username(),
        vfs.clone(),
        shutdown.clone(),
    ));

    wait_for_shutdown(shutdown.clone()).await;
    log::info!("unmounting {}", mount_point.display());

    shutdown.notify_waiters();
    let _ = ipc_task.await;
    session.unmount();
    let _ = fs::remove_file(paths.pid_file());
    let _ = fs::remove_file(paths.ipc_socket());

    Ok(())
}

async fn wait_for_shutdown(shutdown: Arc<Notify>) {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        let mut sigint = signal(SignalKind::interrupt()).ok();
        tokio::select! {
            _ = shutdown.notified() => {}
            _ = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
            _ = async {
                if let Some(ref mut s) = sigint {
                    s.recv().await;
                } else {
                    let _ = tokio::signal::ctrl_c().await;
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        tokio::select! {
            _ = shutdown.notified() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
    }
}

async fn cmd_unmount(paths: &AppPaths, mount_point: &PathBuf, i18n: I18n) -> anyhow::Result<()> {
    let ipc_ok = send_ipc(&paths.ipc_socket(), &IpcRequest::Unmount)
        .await
        .is_ok();
    if ipc_ok {
        for _ in 0..20 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if !paths.ipc_socket().exists() {
                println!(
                    "{} {}",
                    i18n.t("Unmounted", "已卸载"),
                    mount_point.display()
                );
                return Ok(());
            }
        }
    }

    #[cfg(target_os = "macos")]
    let unmount_cmds: &[(&str, &[&str])] = &[("/sbin/umount", &[]), ("diskutil", &["unmount"])];
    #[cfg(target_os = "linux")]
    let unmount_cmds: &[(&str, &[&str])] = &[
        ("fusermount3", &["-u"]),
        ("fusermount", &["-u"]),
        ("umount", &[]),
    ];
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let unmount_cmds: &[(&str, &[&str])] = &[("umount", &[])];

    for (prog, args) in unmount_cmds {
        if let Ok(st) = Command::new(prog).args(*args).arg(mount_point).status()
            && st.success()
        {
            println!(
                "{} {}",
                i18n.t("Unmounted", "已卸载"),
                mount_point.display()
            );
            return Ok(());
        }
    }

    anyhow::bail!(
        "{}: {}",
        i18n.t("Failed to unmount", "卸载失败"),
        mount_point.display()
    );
}

async fn cmd_status(paths: &AppPaths, i18n: I18n) -> anyhow::Result<()> {
    match send_ipc(&paths.ipc_socket(), &IpcRequest::Status).await {
        Ok(IpcResponse::Status(st)) => {
            println!(
                "{}: {}",
                i18n.t("State", "状态"),
                i18n.t("mounted", "已挂载")
            );
            println!("{}: {}", i18n.t("Mount point", "挂载点"), st.mount_point);
            println!("PID: {}", st.pid);
            if let Some(u) = st.username {
                println!("{}: {}", i18n.t("Account", "账号"), u);
            }
            println!(
                "{}: {} (ascii_paths={})",
                i18n.t("Locale", "语言"),
                st.locale,
                st.ascii_paths
            );
            println!(
                "{}: {}",
                i18n.t("Loaded inodes", "已加载节点"),
                st.inode_count
            );
            println!(
                "{}: {} {} ({:.2} MiB)",
                i18n.t("Disk cache", "磁盘缓存"),
                st.cache.blob_count,
                i18n.t("files", "个文件"),
                st.cache.blob_bytes as f64 / (1024.0 * 1024.0)
            );
        }
        _ => {
            println!(
                "{}: {}",
                i18n.t("State", "状态"),
                i18n.t("not mounted", "未挂载")
            );
        }
    }
    Ok(())
}

async fn cmd_refresh(
    paths: &AppPaths,
    target_path: Option<String>,
    i18n: I18n,
) -> anyhow::Result<()> {
    match send_ipc(
        &paths.ipc_socket(),
        &IpcRequest::Refresh { path: target_path },
    )
    .await
    {
        Ok(IpcResponse::Refreshed { invalidated }) => {
            println!(
                "{} ({} {})",
                i18n.t("Cache refreshed.", "缓存已刷新。"),
                invalidated,
                i18n.t("nodes invalidated", "个节点已失效")
            );
            Ok(())
        }
        Ok(IpcResponse::Error { message }) => anyhow::bail!("{message}"),
        _ => {
            // Not mounted — still clear SQLite metadata cache directly.
            let cache = CacheStore::open(paths, 0)?;
            cache.invalidate_all_metadata_sync()?;
            println!(
                "{}",
                i18n.t(
                    "Mount not running; cleared offline SQLite metadata cache.",
                    "当前未挂载；已清空本地 SQLite 元数据缓存。"
                )
            );
            Ok(())
        }
    }
}

fn cmd_cache(
    paths: &AppPaths,
    cfg: &Config,
    action: CacheAction,
    i18n: I18n,
) -> anyhow::Result<()> {
    let cache = CacheStore::open(paths, cfg.max_disk_cache_mb)?;
    match action {
        CacheAction::Show => {
            let st = cache.stats_sync();
            println!(
                "{}: {}",
                i18n.t("Cache directory", "缓存目录"),
                paths.cache_dir.display()
            );
            println!(
                "{}: {}",
                i18n.t("Metadata entries", "元数据条目"),
                st.metadata_entries
            );
            println!(
                "{}: {}",
                i18n.t("HEAD probe entries", "文件大小缓存条目"),
                st.head_entries
            );
            println!(
                "{}: {} ({:.2} MiB / {} MiB max)",
                i18n.t("Downloaded files", "已缓存文件"),
                st.blob_count,
                st.blob_bytes as f64 / (1024.0 * 1024.0),
                cfg.max_disk_cache_mb
            );
        }
        CacheAction::Clear => {
            cache.clear_all()?;
            println!("{}", i18n.t("Cache cleared.", "缓存已清空。"));
        }
    }
    Ok(())
}

fn cmd_config(
    paths: &AppPaths,
    cfg: &mut Config,
    action: ConfigAction,
    i18n: I18n,
) -> anyhow::Result<()> {
    match action {
        ConfigAction::Show => {
            println!(
                "# {}\n{}",
                paths.config_file().display(),
                toml::to_string_pretty(cfg)?
            );
        }
        ConfigAction::SetLang { lang } => {
            cfg.lang = lang;
            cfg.save(paths)?;
            println!("{}", i18n.t("Updated language.", "已更新语言设置。"));
        }
        ConfigAction::SetAsciiPaths { enabled } => {
            cfg.ascii_paths = enabled;
            cfg.save(paths)?;
            println!(
                "{}",
                i18n.t("Updated ascii_paths.", "已更新 ascii_paths 设置。")
            );
        }
        ConfigAction::SetMountPoint { path } => {
            cfg.mount_point = Some(path);
            cfg.save(paths)?;
            println!(
                "{}",
                i18n.t("Updated default mount point.", "已更新默认挂载点。")
            );
        }
        ConfigAction::SetCurrentTtl { seconds } => {
            cfg.current_term_ttl_secs = seconds;
            cfg.save(paths)?;
            println!(
                "{}",
                i18n.t("Updated current_term_ttl_secs.", "已更新当前学期缓存时间。")
            );
        }
        ConfigAction::SetPastTtl { seconds } => {
            cfg.past_term_ttl_secs = seconds;
            cfg.save(paths)?;
            println!(
                "{}",
                i18n.t("Updated past_term_ttl_secs.", "已更新历史学期缓存时间。")
            );
        }
        ConfigAction::SetMaxCacheMb { mb } => {
            cfg.max_disk_cache_mb = mb;
            cfg.save(paths)?;
            println!(
                "{}",
                i18n.t("Updated max_disk_cache_mb.", "已更新最大磁盘缓存。")
            );
        }
    }
    Ok(())
}

async fn cmd_inspect(paths: &AppPaths, cfg: &Config, path: &str, i18n: I18n) -> anyhow::Result<()> {
    paths.ensure_dirs()?;
    let auth = Arc::new(AuthManager::new(paths, cfg.username.clone(), i18n)?);
    let bb = Arc::new(BlackboardClient::new(auth, cfg.max_concurrency));
    let cache = Arc::new(CacheStore::open(paths, cfg.max_disk_cache_mb)?);
    let source = Arc::new(LiveBlackboardRepo::new(bb, cache));
    let vfs = Arc::new(Vfs::new(source, cfg.clone(), i18n));

    let Some(ino) = vfs.resolve_path(path).await? else {
        anyhow::bail!("path not found: {path}");
    };
    let Some(node) = vfs.get_node(ino) else {
        anyhow::bail!("inode not found");
    };
    match node.file_type() {
        vfs::FsFileType::Symlink => {
            let target = vfs.readlink(ino).await.unwrap_or_default();
            println!("{path} -> {target}");
        }
        vfs::FsFileType::Directory => {
            let children = vfs.list_dir(ino).await?;
            for ch in children {
                let attr = vfs.getattr(ch.ino).await;
                let (tag, extra) = match attr.map(|a| a.kind) {
                    Some(vfs::FsFileType::Directory) => ("d", String::new()),
                    Some(vfs::FsFileType::Symlink) => {
                        let t = vfs.readlink(ch.ino).await.unwrap_or_default();
                        ("l", format!(" -> {t}"))
                    }
                    Some(vfs::FsFileType::RegularFile) => {
                        let sz = attr.map(|a| a.size).unwrap_or(0);
                        ("-", format!(" ({sz} B)"))
                    }
                    None => ("?", String::new()),
                };
                println!("{tag} {}{extra}", ch.name);
            }
        }
        vfs::FsFileType::RegularFile => {
            let backing = vfs.open_file(ino).await?;
            match backing {
                vfs::OpenFileBacking::Memory(bytes) => {
                    io::stdout().write_all(&bytes)?;
                }
                vfs::OpenFileBacking::DiskFile {
                    path: blob, size, ..
                } => {
                    println!("blob={} size={size}", blob.display());
                }
            }
        }
    }
    Ok(())
}
