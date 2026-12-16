use serde::Serialize;
use serde_json::Value;
use std::cmp::Ordering;
use std::time::Duration;

const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
const LATEST_RELEASE: &str = "https://api.github.com/repos/Chell64/HomeLook/releases/latest";
const RELEASE_PREFIX: &str = "https://github.com/Chell64/HomeLook/releases/tag/";

#[derive(Debug, Clone, Serialize)]
pub struct UpdateInfo {
    pub current_version: String,
    pub latest_version: String,
    pub has_update: bool,
    pub release_url: String,
    pub notes: String,
}

fn compare_semver(a: &str, b: &str) -> Option<Ordering> {
    // SemVer orders numeric prerelease identifiers before text and a final release last.
    #[derive(PartialEq, Eq, PartialOrd, Ord)]
    enum Identifier<'a> {
        Number(u64),
        Text(&'a str),
    }

    fn number(s: &str) -> Option<u64> {
        if (s.len() > 1 && s.starts_with('0')) || !s.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        s.parse().ok()
    }

    fn valid_id(id: &str) -> bool {
        !id.is_empty() && id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
    }

    fn parse(version: &str) -> Option<(u64, u64, u64, bool, Vec<Identifier<'_>>)> {
        let version = version.strip_prefix(['v', 'V']).unwrap_or(version);
        let version = match version.split_once('+') {
            Some((version, build)) if build.split('.').all(valid_id) => version,
            Some(_) => return None,
            None => version,
        };
        let mut version = version.splitn(2, '-');
        let mut parts = version.next()?.split('.');
        let (major, minor, patch) = (
            number(parts.next()?)?,
            number(parts.next()?)?,
            number(parts.next()?)?,
        );
        if parts.next().is_some() {
            return None;
        }
        let mut ids = Vec::new();
        if let Some(prerelease) = version.next() {
            for id in prerelease.split('.') {
                if !valid_id(id) {
                    return None;
                }
                ids.push(if id.bytes().all(|c| c.is_ascii_digit()) {
                    Identifier::Number(number(id)?)
                } else {
                    Identifier::Text(id)
                });
            }
        }
        Some((major, minor, patch, ids.is_empty(), ids))
    }

    Some(parse(a)?.cmp(&parse(b)?))
}

fn release_tag(url: &str) -> Result<&str, String> {
    let (prefix, tag) = url
        .split_at_checked(RELEASE_PREFIX.len())
        .ok_or("发布链接无效")?;
    if !prefix.eq_ignore_ascii_case(RELEASE_PREFIX) {
        return Err("发布链接无效".into());
    }
    Ok(tag)
}

fn release_info(release: &Value) -> Result<UpdateInfo, String> {
    let tag = release["tag_name"]
        .as_str()
        .ok_or("发布信息缺少版本号")?
        .trim();
    let ordering = compare_semver(tag, CURRENT_VERSION).ok_or("发布版本号无效")?;
    let release_url = release["html_url"].as_str().ok_or("发布信息缺少链接")?;
    if release_tag(release_url)? != tag {
        return Err("发布链接无效".into());
    }
    Ok(UpdateInfo {
        current_version: CURRENT_VERSION.to_owned(),
        latest_version: tag.strip_prefix(['v', 'V']).unwrap_or(tag).to_owned(),
        has_update: ordering == Ordering::Greater,
        release_url: release_url.to_owned(),
        notes: release["body"].as_str().unwrap_or_default().to_owned(),
    })
}

pub async fn check_latest_release() -> Result<UpdateInfo, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(8))
        .user_agent(format!("HomeLook/{CURRENT_VERSION}"))
        .build()
        .map_err(|error| error.to_string())?;
    let release = client
        .get(LATEST_RELEASE)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|error| format!("检查更新失败: {error}"))?
        .json::<Value>()
        .await
        .map_err(|error| format!("读取发布信息失败: {error}"))?;
    release_info(&release)
}

// The app has no opener plugin. Only accept HomeLook release links from the webview.
pub async fn open_release_page(release_url: &str) -> Result<(), String> {
    let tag = release_tag(release_url)?;
    compare_semver(tag, CURRENT_VERSION).ok_or("发布链接无效")?;

    #[cfg(windows)]
    let mut command = {
        let mut command = tokio::process::Command::new("rundll32.exe");
        command
            .arg("url.dll,FileProtocolHandler")
            .creation_flags(0x08000000);
        command
    };
    #[cfg(target_os = "macos")]
    let mut command = tokio::process::Command::new("open");
    #[cfg(not(any(windows, target_os = "macos")))]
    let mut command = tokio::process::Command::new("xdg-open");

    let mut child = command
        .arg(release_url)
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| e.to_string())?;
    let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
        .await
        .map_err(|_| "打开发布页面超时")?
        .map_err(|e| e.to_string())?;
    if status.success() {
        Ok(())
    } else {
        Err("无法打开发布页面".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn semver_compares_numbers_and_ignores_build_metadata() {
        assert_eq!(compare_semver("v0.2.10", "0.2.9"), Some(Ordering::Greater));
        assert_eq!(compare_semver("1.10.0", "1.9.99"), Some(Ordering::Greater));
        assert_eq!(compare_semver("1.20.0", "2.0.0"), Some(Ordering::Less));
        assert_eq!(
            compare_semver("1.2.3+one", "v1.2.3+two"),
            Some(Ordering::Equal)
        );
    }

    #[test]
    fn semver_orders_prereleases_and_rejects_invalid_tags() {
        for (a, b) in [
            ("1.0.0-rc.2", "1.0.0-rc.10"),
            ("1.0.0-rc.1", "1.0.0"),
            ("1.0.0-1", "1.0.0-a"),
        ] {
            assert_eq!(compare_semver(a, b), Some(Ordering::Less));
        }
        for invalid in [
            "latest",
            "v1.2",
            "1.02.0",
            "1.0.0.1",
            "1.0.0-",
            "1.0.0-rc.01",
            "1.2.3+",
        ] {
            assert_eq!(compare_semver(invalid, "1.2.3"), None);
        }
    }

    #[test]
    fn release_info_uses_the_tag_and_handles_missing_notes() {
        let url = format!("{RELEASE_PREFIX}v{CURRENT_VERSION}");
        let info =
            release_info(&json!({"tag_name": format!("v{CURRENT_VERSION}"), "html_url": url}))
                .unwrap();
        assert_eq!(info.latest_version, CURRENT_VERSION);
        assert!(!info.has_update);
        assert_eq!(info.release_url, url);
        assert!(info.notes.is_empty());
    }

    #[test]
    fn newer_release_preserves_its_notes_and_link() {
        let url = format!("{RELEASE_PREFIX}v99.0.0");
        let info =
            release_info(&json!({"tag_name": "v99.0.0", "html_url": url, "body": "更新日志"}))
                .unwrap();
        assert!(info.has_update);
        assert_eq!(info.latest_version, "99.0.0");
        assert_eq!(info.notes, "更新日志");
        assert_eq!(info.release_url, url);
        assert!(release_tag("https://example.org/releases/tag/v99.0.0").is_err());
    }
}
