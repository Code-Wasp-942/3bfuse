use crate::config::AppPaths;
use crate::i18n::{I18n, LangSetting};
use anyhow::Context as _;
use directories::UserDirs;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const AGENT_LABEL: &str = "com.3bfuse.mount";

pub fn plist_path() -> anyhow::Result<PathBuf> {
    let user_dirs = UserDirs::new().context("resolve home directory")?;
    Ok(user_dirs
        .home_dir()
        .join("Library/LaunchAgents")
        .join(format!("{AGENT_LABEL}.plist")))
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

pub fn render_plist(
    exe: &Path,
    mount_point: &Path,
    lang: LangSetting,
    ascii_paths: bool,
    log_path: &Path,
) -> String {
    let mut args = vec![exe.display().to_string()];
    match lang {
        LangSetting::En => {
            args.push("--lang".to_string());
            args.push("en".to_string());
        }
        LangSetting::Zh => {
            args.push("--lang".to_string());
            args.push("zh".to_string());
        }
        LangSetting::Auto => {}
    }
    if ascii_paths {
        args.push("--ascii-paths".to_string());
    }
    args.push("mount".to_string());
    args.push(mount_point.display().to_string());

    let args_xml: String = args
        .iter()
        .map(|a| format!("        <string>{}</string>\n", xml_escape(a)))
        .collect();
    let log_xml = xml_escape(&log_path.display().to_string());
    let path_env = xml_escape(
        &std::env::var("PATH")
            .unwrap_or_else(|_| "/usr/local/bin:/opt/homebrew/bin:/usr/bin:/bin:/sbin".to_string()),
    );

    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{AGENT_LABEL}</string>
    <key>ProgramArguments</key>
    <array>
{args_xml}    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <false/>
    <key>EnvironmentVariables</key>
    <dict>
        <key>PATH</key>
        <string>{path_env}</string>
    </dict>
    <key>StandardOutPath</key>
    <string>{log_xml}</string>
    <key>StandardErrorPath</key>
    <string>{log_xml}</string>
</dict>
</plist>
"#
    )
}

pub fn install(
    paths: &AppPaths,
    mount_point: &Path,
    lang: LangSetting,
    ascii_paths: bool,
    i18n: I18n,
) -> anyhow::Result<()> {
    paths.ensure_dirs()?;
    let exe = std::env::current_exe().context("locate current 3bfuse executable")?;
    let plist = plist_path()?;
    if let Some(parent) = plist.parent() {
        fs::create_dir_all(parent)?;
    }

    let content = render_plist(&exe, mount_point, lang, ascii_paths, &paths.daemon_log());
    fs::write(&plist, content)
        .with_context(|| format!("write LaunchAgent plist {}", plist.display()))?;

    let uid = unsafe { libc::geteuid() };
    let domain = format!("gui/{uid}");
    let _ = Command::new("launchctl")
        .args(["bootout", &domain])
        .arg(&plist)
        .output();

    let status = Command::new("launchctl")
        .args(["bootstrap", &domain])
        .arg(&plist)
        .status()
        .context("run launchctl bootstrap")?;

    if !status.success() {
        anyhow::bail!(
            "{} (exit {})",
            i18n.t(
                "launchctl bootstrap failed; plist was written at",
                "launchctl 加载失败，plist 已写入："
            ),
            status
        );
    }

    println!(
        "{}: {}",
        i18n.t("Installed LaunchAgent", "已安装 LaunchAgent"),
        plist.display()
    );
    Ok(())
}

pub fn uninstall(i18n: I18n) -> anyhow::Result<()> {
    let plist = plist_path()?;
    let uid = unsafe { libc::geteuid() };
    let domain = format!("gui/{uid}");
    let _ = Command::new("launchctl")
        .args(["bootout", &domain])
        .arg(&plist)
        .output();

    if plist.exists() {
        fs::remove_file(&plist)
            .with_context(|| format!("remove LaunchAgent plist {}", plist.display()))?;
        println!(
            "{}: {}",
            i18n.t("Removed LaunchAgent", "已移除 LaunchAgent"),
            plist.display()
        );
    } else {
        println!(
            "{}",
            i18n.t("LaunchAgent is not installed.", "LaunchAgent 尚未安装。")
        );
    }
    Ok(())
}

pub fn status(i18n: I18n) -> anyhow::Result<()> {
    let plist = plist_path()?;
    if !plist.exists() {
        println!(
            "{}",
            i18n.t("LaunchAgent: not installed", "LaunchAgent：未安装")
        );
        return Ok(());
    }
    let uid = unsafe { libc::geteuid() };
    let target = format!("gui/{uid}/{AGENT_LABEL}");
    let out = Command::new("launchctl").args(["print", &target]).output()?;
    if out.status.success() {
        println!(
            "{} ({})",
            i18n.t("LaunchAgent: installed & loaded", "LaunchAgent：已安装并加载"),
            plist.display()
        );
    } else {
        println!(
            "{} ({})",
            i18n.t("LaunchAgent: installed (not loaded)", "LaunchAgent：已安装（未加载）"),
            plist.display()
        );
    }
    Ok(())
}
