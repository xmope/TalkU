use std::{io::Write, path::Path, path::PathBuf, time::Duration};

use tauri::ipc::Channel;
use tauri_plugin_opener::OpenerExt;

/// Where TalkU releases are published. Users download new versions from here.
const RELEASES_URL: &str = "https://github.com/xmope/TalkU/releases";

/// Fallback installer asset name used by older/manual releases (e.g. v3.0).
const LEGACY_INSTALLER_ASSET: &str = "TalkU.exe";

/// Cached update-check state for the current app session so reopening the
/// window from the tray does not re-query GitHub or re-open a dismissed prompt.
#[derive(Clone, Default)]
pub struct UpdateState {
    pub checked: bool,
    pub available_version: Option<String>,
    pub dismissed: bool,
}

pub type SharedUpdateState = std::sync::Arc<std::sync::Mutex<UpdateState>>;

/// Download progress sent to the frontend after every chunk. The frontend
/// works out the percentage and speed from this.
#[derive(serde::Serialize)]
pub struct DownloadProgress {
    received: u64,
    total: u64,
}

/// Tells the frontend whether a newer TalkU is out. Returns its version
/// (e.g. `"3.1"`), or `None` if we're already up to date (or on non-Windows
/// platforms, where updates are handled by package managers / AUR).
#[tauri::command]
pub async fn check_for_update(
    app: tauri::AppHandle,
    state: tauri::State<'_, SharedUpdateState>,
) -> Result<Option<String>, String> {
    if !cfg!(target_os = "windows") {
        return Ok(None);
    }

    if let Ok(s) = state.lock() {
        if s.checked {
            return Ok(s.available_version.clone());
        }
    }

    let version = newer_release_tag(&app)
        .await?
        .map(|tag| tag.trim_start_matches(['v', 'V']).to_string());

    if let Ok(mut s) = state.lock() {
        s.checked = true;
        s.available_version = version.clone();
    }

    Ok(version)
}

/// Remembers that the user dismissed the update dialog for this session so
/// tray restores keep the top-bar pill without re-opening the modal.
#[tauri::command]
pub fn dismiss_update_prompt(state: tauri::State<'_, SharedUpdateState>) -> Result<(), String> {
    if let Ok(mut s) = state.lock() {
        s.dismissed = true;
    }
    Ok(())
}

/// Downloads the newest installer, starts it and closes TalkU, reporting
/// download progress through `on_progress`.
///
/// The frontend doesn't get to pick what we download: we look up the latest
/// release again here, so this can only ever fetch an official TalkU
/// installer from GitHub.
#[tauri::command]
pub async fn install_update(
    app: tauri::AppHandle,
    on_progress: Channel<DownloadProgress>,
) -> Result<(), String> {
    if !cfg!(target_os = "windows") {
        return Err("In-app updates are only supported on Windows".to_string());
    }

    static INSTALLING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _guard = INSTALLING
        .try_lock()
        .map_err(|_| "An update is already in progress".to_string())?;

    let tag = newer_release_tag(&app)
        .await?
        .ok_or("TalkU is already up to date")?;
    let installer = download_installer(&tag, &on_progress).await?;

    // Going through the shell (instead of spawning the process directly) lets
    // Windows show the UAC prompt if the installer asks for admin rights. If
    // this fails (e.g. the user says "No" to UAC) we bail out while the VPN is
    // still connected, so a failed update never leaves anyone offline.
    app.opener()
        .open_path(installer.to_string_lossy(), None::<&str>)
        .map_err(|e| format!("Failed to start the installer: {e}"))?;

    // Same clean disconnect as the tray's "Exit". The installer stops the
    // service anyway, but this tears the tunnel down properly first.
    let _ = crate::disconnect_before_exit().await;
    app.exit(0);
    Ok(())
}

/// Asks GitHub for the newest release tag and returns it only if it's newer
/// than the version we're running.
///
/// Visiting `releases/latest` makes GitHub redirect to the newest release's
/// tag page, so we follow safe `github.com` HTTPS redirects (handling future
/// repo renames) and stop as soon as we reach `/releases/tag/`.
async fn newer_release_tag(app: &tauri::AppHandle) -> Result<Option<String>, String> {
    let policy = reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 5 {
            return attempt.error("Too many redirects while checking for updates");
        }
        if attempt.url().scheme() != "https" || attempt.url().host_str() != Some("github.com") {
            return attempt.error("Unexpected redirect host while checking for updates");
        }
        if attempt.url().path().contains("/releases/tag/") {
            return attempt.stop();
        }
        attempt.follow()
    });

    let client = reqwest::Client::builder()
        .https_only(true)
        .redirect(policy)
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| e.to_string())?;
    let response = client
        .head(format!("{RELEASES_URL}/latest"))
        .send()
        .await
        .map_err(|e| format!("Failed to reach GitHub: {e}"))?;

    let tag = if response.status().is_redirection() {
        let location = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .ok_or("GitHub did not return the latest release location")?;
        extract_tag_from_url(location)
            .ok_or_else(|| format!("Unexpected latest release location: {location}"))?
    } else if response.status().is_success() {
        match extract_tag_from_url(response.url().as_str()) {
            Some(tag) => tag,
            None => return Ok(None),
        }
    } else {
        return Err(format!("GitHub returned status {}", response.status()));
    };

    // `is_newer` only passes plain version tags like `v3.1`, so the tag is
    // safe to put in URLs and file names.
    let current = app.package_info().version.to_string();
    Ok(is_newer(tag, &current).then(|| tag.to_string()))
}

/// Pulls the release tag out of a GitHub `/releases/tag/<tag>` URL, stripping
/// any query string, fragment, or trailing path segments.
fn extract_tag_from_url(url: &str) -> Option<&str> {
    let (_, rest) = url.rsplit_once("/releases/tag/")?;
    let tag = rest.split(['?', '#', '/']).next()?;
    (!tag.is_empty()).then_some(tag)
}

/// Returns candidate Windows installer filenames for `tag`, ordered from the
/// current CI NSIS output (`TalkU_<ver>_x64-setup.exe`) down to the legacy
/// manual release name (`TalkU.exe`).
fn installer_asset_candidates(tag: &str) -> Vec<String> {
    let ver = tag.trim_start_matches(['v', 'V']);
    let mut candidates = vec![format!("TalkU_{ver}_x64-setup.exe")];
    if ver.split('.').count() == 2 {
        candidates.push(format!("TalkU_{ver}.0_x64-setup.exe"));
    }
    candidates.push(LEGACY_INSTALLER_ASSET.to_string());
    candidates
}

/// Best-effort removal of previously downloaded TalkU installers from `dir`.
fn cleanup_stale_installers(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("TalkU-") && name.ends_with("-setup.exe") {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Downloads the installer of `tag` into the temp folder and returns its path.
///
/// Security comes from where we download: a fixed GitHub URL over HTTPS, with
/// plain HTTP refused even on redirects. That's the same trust as a user
/// downloading the release in their browser. We also make sure every byte
/// arrived, so a dropped connection never leaves a half-written installer.
async fn download_installer(
    tag: &str,
    on_progress: &Channel<DownloadProgress>,
) -> Result<PathBuf, String> {
    let client = reqwest::Client::builder()
        .https_only(true)
        .connect_timeout(Duration::from_secs(10))
        // No total timeout, slow connections can take a while. We only give
        // up if the download stalls.
        .read_timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| e.to_string())?;

    let mut found = None;
    for asset in installer_asset_candidates(tag) {
        let response = client
            .get(format!("{RELEASES_URL}/download/{tag}/{asset}"))
            .send()
            .await
            .map_err(|e| format!("Failed to download the update: {e}"))?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            continue;
        }
        let response = response
            .error_for_status()
            .map_err(|e| format!("Failed to download the update: {e}"))?;
        found = Some(response);
        break;
    }

    let mut response =
        found.ok_or_else(|| format!("No Windows installer found for release {tag}"))?;
    let total = response.content_length().unwrap_or(0);

    let temp_dir = std::env::temp_dir();
    cleanup_stale_installers(&temp_dir);
    let path = temp_dir.join(format!(
        "TalkU-{tag}-{}-{}-setup.exe",
        std::process::id(),
        crate::now_epoch_ms()
    ));

    let mut file = std::fs::File::create(&path)
        .map_err(|e| format!("Failed to save the update: {e}"))?;
    let mut received: u64 = 0;
    let result = async {
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| format!("The download was interrupted: {e}"))?
        {
            file.write_all(&chunk)
                .map_err(|e| format!("Failed to save the update: {e}"))?;
            received += chunk.len() as u64;
            let _ = on_progress.send(DownloadProgress { received, total });
        }
        if received == 0 || (total > 0 && received != total) {
            return Err("The download was incomplete, please try again".to_string());
        }
        file.flush()
            .map_err(|e| format!("Failed to save the update: {e}"))
    }
    .await;

    // Close the handle before returning the path or deleting a partial file.
    drop(file);
    if result.is_err() {
        let _ = std::fs::remove_file(&path);
    }
    result.map(|()| path)
}

/// Splits a version like `v3.1` or `3.1.0` into its numbers. Anything else
/// (`v3.1-beta`, `Release`, ...) gives `None`, so odd tags never show an
/// update to users.
fn version_parts(version: &str) -> Option<Vec<u64>> {
    version
        .trim_start_matches(['v', 'V'])
        .split('.')
        .map(|part| {
            // Check the digits ourselves: Rust's number parsing would also
            // accept something like `+3`.
            if !part.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            part.parse().ok()
        })
        .collect()
}

/// Our tags look like `v3.0` while the app version looks like `3.0.0`, so
/// missing numbers count as zero (`3.0` == `3.0.0`).
fn is_newer(tag: &str, current: &str) -> bool {
    let (Some(mut latest), Some(mut current)) = (version_parts(tag), version_parts(current)) else {
        return false;
    };
    let len = latest.len().max(current.len());
    latest.resize(len, 0);
    current.resize(len, 0);
    latest > current
}

#[cfg(test)]
mod tests {
    use super::{extract_tag_from_url, installer_asset_candidates, is_newer};

    #[test]
    fn compares_release_tags_with_app_version() {
        assert!(!is_newer("v3.0", "3.0.0"));
        assert!(!is_newer("v3.1.0", "3.1.0"));
        assert!(is_newer("v3.1", "3.0.0"));
        assert!(is_newer("v3.0.1", "3.0.0"));
        assert!(is_newer("v3.1.1", "3.1.0"));
        assert!(is_newer("v10.0", "9.9.9"));
        assert!(!is_newer("v2.3", "3.0.0"));
        assert!(!is_newer("Release", "3.0.0"));
        assert!(!is_newer("v3.1/../../evil", "3.0.0"));
        assert!(!is_newer("v+3.1", "3.0.0"));
        assert!(!is_newer("v3.1-beta", "3.0.0"));
        assert!(!is_newer("", "3.0.0"));
        assert!(!is_newer("v", "3.0.0"));
    }

    #[test]
    fn extracts_tag_from_release_urls() {
        assert_eq!(
            extract_tag_from_url("https://github.com/xmope/TalkU/releases/tag/v3.1.0"),
            Some("v3.1.0")
        );
        assert_eq!(
            extract_tag_from_url("https://github.com/xmope/TalkU/releases/tag/v3.1?foo=1#bar"),
            Some("v3.1")
        );
        assert_eq!(
            extract_tag_from_url("https://github.com/xmope/TalkU/releases/tag/v3.1/"),
            Some("v3.1")
        );
        assert_eq!(
            extract_tag_from_url("https://github.com/xmope/TalkU/releases/latest"),
            None
        );
        assert_eq!(
            extract_tag_from_url("https://github.com/xmope/TalkU/releases"),
            None
        );
        assert_eq!(
            extract_tag_from_url("https://github.com/xmope/TalkU/releases/tag/"),
            None
        );
    }

    #[test]
    fn builds_installer_asset_candidates() {
        assert_eq!(
            installer_asset_candidates("v3.1.0"),
            vec!["TalkU_3.1.0_x64-setup.exe", "TalkU.exe"]
        );
        assert_eq!(
            installer_asset_candidates("v3.2"),
            vec![
                "TalkU_3.2_x64-setup.exe",
                "TalkU_3.2.0_x64-setup.exe",
                "TalkU.exe"
            ]
        );
    }
}
