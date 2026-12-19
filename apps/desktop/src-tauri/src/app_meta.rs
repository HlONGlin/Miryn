use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::time::Duration;

const REPO_OWNER: &str = "HlONGlin";
const REPO_NAME: &str = "Miryn";
const REPO_URL: &str = "https://github.com/HlONGlin/Miryn";
const RELEASES_URL: &str = "https://github.com/HlONGlin/Miryn/releases";
#[cfg(target_os = "windows")]
const WINDOWS_RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
#[cfg(target_os = "windows")]
const WINDOWS_RUN_VALUE: &str = "Miryn";
#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AutostartStatus {
    pub supported: bool,
    pub enabled: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppVersionInfo {
    pub version: String,
    pub platform: String,
    pub arch: String,
    pub repo_url: String,
    pub releases_url: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateCheckResult {
    pub current_version: String,
    pub latest_version: Option<String>,
    pub has_update: bool,
    pub status: String,
    pub message: String,
    pub release_name: Option<String>,
    pub release_notes: Option<String>,
    pub release_url: String,
    pub download_url: Option<String>,
    pub published_at: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GitHubRelease {
    tag_name: String,
    name: Option<String>,
    body: Option<String>,
    html_url: Option<String>,
    published_at: Option<String>,
    #[serde(default)]
    assets: Vec<GitHubAsset>,
}

#[derive(Debug, Deserialize)]
struct GitHubAsset {
    name: String,
    browser_download_url: String,
}

#[derive(Debug, Deserialize)]
struct GitHubTag {
    name: String,
}

pub fn app_version_info() -> AppVersionInfo {
    let platform = if cfg!(target_os = "windows") {
        "Windows"
    } else if cfg!(target_os = "android") {
        "Android"
    } else if cfg!(target_os = "linux") {
        "Linux"
    } else if cfg!(target_os = "macos") {
        "macOS"
    } else {
        std::env::consts::OS
    };
    AppVersionInfo {
        version: env!("CARGO_PKG_VERSION").to_owned(),
        platform: platform.to_owned(),
        arch: std::env::consts::ARCH.to_owned(),
        repo_url: REPO_URL.to_owned(),
        releases_url: RELEASES_URL.to_owned(),
    }
}

#[tauri::command]
pub fn get_app_version_info() -> AppVersionInfo {
    app_version_info()
}

#[tauri::command]
pub async fn get_autostart_status() -> Result<AutostartStatus, String> {
    tokio::task::spawn_blocking(read_autostart_status)
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
pub async fn set_autostart_enabled(enabled: bool) -> Result<AutostartStatus, String> {
    tokio::task::spawn_blocking(move || apply_autostart_enabled(enabled))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
pub async fn check_app_update() -> Result<UpdateCheckResult, String> {
    check_for_update().await.map_err(|e| format!("{e:#}"))
}

#[tauri::command]
pub async fn open_external_url(url: String) -> Result<(), String> {
    let trimmed = url.trim().to_owned();
    if !(trimmed.starts_with("https://") || trimmed.starts_with("http://")) {
        return Err("仅支持打开 http/https 链接".to_owned());
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        std::process::Command::new("rundll32.exe")
            .args(["url.dll,FileProtocolHandler", &trimmed])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| format!("无法打开浏览器: {e}"))?;
        Ok(())
    }
    #[cfg(target_os = "linux")]
    {
        std::process::Command::new("xdg-open")
            .arg(&trimmed)
            .spawn()
            .map_err(|e| format!("无法打开浏览器: {e}"))?;
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(&trimmed)
            .spawn()
            .map_err(|e| format!("无法打开浏览器: {e}"))?;
        Ok(())
    }
    #[cfg(target_os = "android")]
    {
        crate::android::write_clipboard(trimmed)
            .await
            .map_err(|e| format!("{e:#}"))?;
        Ok(())
    }
}

#[cfg(any(target_os = "windows", target_os = "linux", test))]
fn normalize_exe_path(raw: &str) -> String {
    raw.strip_prefix(r"\\?\").unwrap_or(raw).to_owned()
}

#[cfg(target_os = "windows")]
fn read_autostart_status() -> Result<AutostartStatus> {
    use std::os::windows::process::CommandExt;
    let output = std::process::Command::new("reg.exe")
        .args(["query", WINDOWS_RUN_KEY, "/v", WINDOWS_RUN_VALUE])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .context("查询 Windows 开机自启注册表失败")?;
    let enabled = output.status.success();
    let startup = if enabled {
        "登录后自动启动托盘界面"
    } else {
        "登录后需手动启动托盘界面"
    };
    let detail = format!("{}。{}。", crate::service_status::description(), startup);
    Ok(AutostartStatus {
        supported: true,
        enabled,
        detail,
    })
}

#[cfg(target_os = "windows")]
fn apply_autostart_enabled(enabled: bool) -> Result<AutostartStatus> {
    use std::os::windows::process::CommandExt;
    if enabled {
        let exe = std::env::current_exe().context("无法获取当前程序路径")?;
        let exe_path = normalize_exe_path(&exe.to_string_lossy());
        let command_value = format!("\"{exe_path}\" --autostart");
        let output = std::process::Command::new("reg.exe")
            .args([
                "add",
                WINDOWS_RUN_KEY,
                "/v",
                WINDOWS_RUN_VALUE,
                "/t",
                "REG_SZ",
                "/d",
                &command_value,
                "/f",
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .context("写入 Windows 开机自启注册表失败")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!("写入开机自启失败: {}", stderr.trim());
        }
    } else {
        let output = std::process::Command::new("reg.exe")
            .args(["delete", WINDOWS_RUN_KEY, "/v", WINDOWS_RUN_VALUE, "/f"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .context("移除 Windows 开机自启注册表失败")?;
        if !output.status.success() {
            // If the entry was already absent, treat disable as succeeded.
            let check = std::process::Command::new("reg.exe")
                .args(["query", WINDOWS_RUN_KEY, "/v", WINDOWS_RUN_VALUE])
                .creation_flags(CREATE_NO_WINDOW)
                .output();
            if check.map(|o| o.status.success()).unwrap_or(false) {
                let stderr = String::from_utf8_lossy(&output.stderr);
                anyhow::bail!("关闭开机自启失败: {}", stderr.trim());
            }
        }
    }
    read_autostart_status()
}

#[cfg(target_os = "linux")]
fn linux_autostart_file() -> Result<std::path::PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".config"))
        })
        .context("无法定位用户配置目录")?;
    Ok(base.join("autostart").join("miryn.desktop"))
}

#[cfg(target_os = "linux")]
fn read_autostart_status() -> Result<AutostartStatus> {
    let path = linux_autostart_file()?;
    let enabled = path.exists();
    let detail = if enabled {
        format!("已启用桌面自启动项（{}）", path.display())
    } else {
        "开启后登录桌面自动静默启动到系统托盘".to_owned()
    };
    Ok(AutostartStatus {
        supported: true,
        enabled,
        detail,
    })
}

#[cfg(target_os = "linux")]
fn apply_autostart_enabled(enabled: bool) -> Result<AutostartStatus> {
    let path = linux_autostart_file()?;
    if enabled {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).context("创建 autostart 目录失败")?;
        }
        let exe = std::env::current_exe().context("无法获取当前程序路径")?;
        let exe_path = normalize_exe_path(&exe.to_string_lossy());
        let entry = format!(
            "[Desktop Entry]\nType=Application\nName=Miryn\nComment=Miryn Remote Desktop\nExec=\"{exe_path}\" --autostart\nX-GNOME-Autostart-enabled=true\nTerminal=false\n"
        );
        std::fs::write(&path, entry).context("写入 miryn.desktop 失败")?;
    } else if path.exists() {
        std::fs::remove_file(&path).context("移除 miryn.desktop 失败")?;
    }
    read_autostart_status()
}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
fn read_autostart_status() -> Result<AutostartStatus> {
    Ok(AutostartStatus {
        supported: false,
        enabled: false,
        detail: "当前平台请在系统应用设置中管理自启动与后台保活".to_owned(),
    })
}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
fn apply_autostart_enabled(_enabled: bool) -> Result<AutostartStatus> {
    read_autostart_status()
}

async fn check_for_update() -> Result<UpdateCheckResult> {
    let current = env!("CARGO_PKG_VERSION").to_owned();
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .user_agent(format!("Miryn/{current}"))
        .build()
        .context("初始化更新检查客户端失败")?;

    let latest_url = std::env::var("MIRYN_UPDATE_URL").unwrap_or_else(|_| {
        format!("https://api.github.com/repos/{REPO_OWNER}/{REPO_NAME}/releases/latest")
    });

    let resp = match client
        .get(&latest_url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
    {
        Ok(r) => r,
        Err(err) => {
            return Ok(UpdateCheckResult {
                current_version: current,
                latest_version: None,
                has_update: false,
                status: "unavailable".to_owned(),
                message: format!("无法连接更新服务器，请检查网络后重试（{err}）"),
                release_name: None,
                release_notes: None,
                release_url: RELEASES_URL.to_owned(),
                download_url: None,
                published_at: None,
            });
        }
    };

    if resp.status().is_success() {
        let release: GitHubRelease = resp.json().await.context("解析发行版信息失败")?;
        let latest_clean = normalize_version(&release.tag_name);
        let has_update = compare_semver(&current, &latest_clean) == Ordering::Less;
        let release_url = release
            .html_url
            .filter(|u| !u.trim().is_empty())
            .unwrap_or_else(|| RELEASES_URL.to_owned());
        let download_url = pick_platform_asset(&release.assets)
            .map(|a| a.browser_download_url.clone())
            .or_else(|| Some(release_url.clone()));
        let notes = release
            .body
            .map(|b| truncate_notes(b.trim(), 240))
            .filter(|b| !b.is_empty());
        let message = if has_update {
            format!("发现新版本 v{latest_clean}（当前 v{current}）")
        } else {
            format!("当前已是最新版本（v{current}）")
        };
        return Ok(UpdateCheckResult {
            current_version: current,
            latest_version: Some(latest_clean),
            has_update,
            status: if has_update {
                "update_available".to_owned()
            } else {
                "up_to_date".to_owned()
            },
            message,
            release_name: release.name,
            release_notes: notes,
            release_url,
            download_url,
            published_at: release.published_at,
        });
    }

    // If /releases/latest returned 404 (no published release yet, or private repo),
    // try reading public tags before reporting unavailable.
    if resp.status().as_u16() == 404 {
        let tags_url = format!(
            "https://api.github.com/repos/{REPO_OWNER}/{REPO_NAME}/tags?per_page=10"
        );
        if let Ok(tag_resp) = client
            .get(&tags_url)
            .header("Accept", "application/vnd.github+json")
            .send()
            .await
        {
            if tag_resp.status().is_success() {
                if let Ok(tags) = tag_resp.json::<Vec<GitHubTag>>().await {
                    if let Some(best) = tags
                        .into_iter()
                        .map(|t| normalize_version(&t.name))
                        .filter(|v| parse_semver(v).is_some())
                        .max_by(|a, b| compare_semver(a, b))
                    {
                        let has_update = compare_semver(&current, &best) == Ordering::Less;
                        return Ok(UpdateCheckResult {
                            current_version: current.clone(),
                            latest_version: Some(best.clone()),
                            has_update,
                            status: if has_update {
                                "update_available".to_owned()
                            } else {
                                "up_to_date".to_owned()
                            },
                            message: if has_update {
                                format!("发现新标签 v{best}（当前 v{current}）")
                            } else {
                                format!("当前已是最新版本（v{current}）")
                            },
                            release_name: Some(format!("v{best}")),
                            release_notes: None,
                            release_url: format!("{REPO_URL}/releases/tag/v{best}"),
                            download_url: Some(format!("{REPO_URL}/releases/tag/v{best}")),
                            published_at: None,
                        });
                    }
                }
            }
        }
        return Ok(UpdateCheckResult {
            current_version: current,
            latest_version: None,
            has_update: false,
            status: "unavailable".to_owned(),
            message: "暂未检测到公开发行版（仓库当前为私有或尚未发布 Release）".to_owned(),
            release_name: None,
            release_notes: None,
            release_url: RELEASES_URL.to_owned(),
            download_url: None,
            published_at: None,
        });
    }

    let status_code = resp.status();
    Ok(UpdateCheckResult {
        current_version: current,
        latest_version: None,
        has_update: false,
        status: "unavailable".to_owned(),
        message: format!("更新服务器返回状态 {status_code}，请稍后再试"),
        release_name: None,
        release_notes: None,
        release_url: RELEASES_URL.to_owned(),
        download_url: None,
        published_at: None,
    })
}

fn normalize_version(raw: &str) -> String {
    raw.trim()
        .trim_start_matches('v')
        .trim_start_matches('V')
        .to_owned()
}

fn parse_semver(raw: &str) -> Option<(u64, u64, u64, bool)> {
    let cleaned = normalize_version(raw);
    let (core, is_prerelease) = match cleaned.split_once('-') {
        Some((c, _)) => (c, true),
        None => (cleaned.as_str(), false),
    };
    let core = core.split('+').next().unwrap_or(core);
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    let patch = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    Some((major, minor, patch, is_prerelease))
}

fn compare_semver(a: &str, b: &str) -> Ordering {
    match (parse_semver(a), parse_semver(b)) {
        (Some((ma, mia, pa, pre_a)), Some((mb, mib, pb, pre_b))) => (ma, mia, pa)
            .cmp(&(mb, mib, pb))
            .then_with(|| (!pre_a).cmp(&(!pre_b))),
        _ => normalize_version(a).cmp(&normalize_version(b)),
    }
}

fn pick_platform_asset(assets: &[GitHubAsset]) -> Option<&GitHubAsset> {
    let preferred: &[&str] = if cfg!(target_os = "windows") {
        &[".exe", ".msi", ".zip"]
    } else if cfg!(target_os = "android") {
        &[".apk"]
    } else if cfg!(target_os = "linux") {
        &[".appimage", ".deb", ".rpm", ".tar.gz"]
    } else {
        &[".dmg", ".zip"]
    };
    for ext in preferred {
        if let Some(asset) = assets
            .iter()
            .find(|a| a.name.to_ascii_lowercase().ends_with(ext))
        {
            return Some(asset);
        }
    }
    None
}

fn truncate_notes(notes: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in notes.chars().enumerate() {
        if idx >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_semver_numerically() {
        assert_eq!(compare_semver("1.0.0", "1.1.0"), Ordering::Less);
        assert_eq!(compare_semver("1.2.0", "1.10.0"), Ordering::Less);
        assert_eq!(compare_semver("v1.1.0", "1.1.0"), Ordering::Equal);
        assert_eq!(compare_semver("1.1.0-beta.1", "1.1.0"), Ordering::Less);
        assert_eq!(compare_semver("1.2.0", "1.1.9"), Ordering::Greater);
    }

    #[test]
    fn strips_windows_verbatim_prefix() {
        assert_eq!(
            normalize_exe_path(r"\\?\E:\Miryn\Miryn-portable.exe"),
            r"E:\Miryn\Miryn-portable.exe"
        );
        assert_eq!(
            normalize_exe_path(r"E:\Miryn\Miryn-portable.exe"),
            r"E:\Miryn\Miryn-portable.exe"
        );
    }
}
