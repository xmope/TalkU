mod audio;
mod settings;
mod update;
mod window_pos;

use audio::{play_audio, stop_audio, AudioPlayer};

use settings::SharedSettings;

use tauri::{
    menu::{Menu, MenuItem},
    tray::TrayIconBuilder,
    Emitter, Manager, RunEvent, WebviewUrl, WebviewWindowBuilder,
};

/// Connection status shown by the UI. Kept in managed state so a window
/// recreated from the tray can restore the same status on mount.
#[derive(Clone, Copy, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
enum UiStatus {
    Disconnected,
    Connecting,
    Connected,
}

impl Default for UiStatus {
    fn default() -> Self {
        Self::Disconnected
    }
}

#[derive(Clone, Copy, Default)]
struct UiState {
    status: UiStatus,
    connected_since_ms: Option<u64>,
    connected_users: Option<i32>,
    window_position: Option<window_pos::SavedPosition>,
    tray_icon_connected: Option<bool>,
}

impl UiState {
    fn set_status(&mut self, status: UiStatus, now_ms: u64) {
        if status == UiStatus::Connected {
            if self.status != UiStatus::Connected {
                self.connected_since_ms = Some(now_ms);
            }
        } else {
            self.connected_since_ms = None;
        }
        self.status = status;
    }
}

type SharedUiState = std::sync::Arc<std::sync::Mutex<UiState>>;
type SettingsNotify = std::sync::Arc<tokio::sync::Notify>;

struct TrayToggleItem(MenuItem<tauri::Wry>);

#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct VpnStatusEvent {
    status: UiStatus,
    connected_since_ms: Option<u64>,
}

static VPN_ACTION_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn http_client() -> &'static reqwest::Client {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .expect("failed to build HTTP client")
    })
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct WindowBootstrap {
    restored: bool,
    status: UiStatus,
    connected_since_ms: Option<u64>,
    connected_users: Option<i32>,
    app_version: String,
    available_update: Option<String>,
    update_dismissed: bool,
}

fn now_epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Path of a file that ships next to the installed app binaries (Windows
/// install layout). Only meaningful on Windows, where helper binaries live
/// beside the app executable.
#[cfg(windows)]
fn helper_path(file_name: &str) -> Result<std::path::PathBuf, String> {
    let current_exe =
        std::env::current_exe().map_err(|e| format!("Failed to get current exe path: {e}"))?;
    let path = current_exe
        .parent()
        .ok_or_else(|| "Current exe has no parent directory".to_string())?
        .join(file_name);
    Ok(path)
}

#[cfg(windows)]
fn elevate_in_background(command: &str) {
    let helper = match helper_path("talku-cli.exe") {
        Ok(p) => p,
        Err(e) => {
            eprintln!("helper_path error: {e}");
            return;
        }
    };
    let cmd = command.to_string();
    println!("elevating talku-cli in background, command = '{cmd}'");
    std::thread::spawn(move || {
        let mut process = std::process::Command::new(&helper);
        process.arg(&cmd);
        let elevated = elevated_command::Command::new(process);
        match elevated.output() {
            Ok(out) => println!("elevated '{cmd}' returned status: {:?}", out.status),
            Err(e) => eprintln!("elevated '{cmd}' failed: {e}"),
        }
    });
}

/// Start the pre-enrolled "TalkUCLI" Windows service (see
/// `src-tauri/windows/hooks.nsh`) which runs `talku-cli` as SYSTEM with highest
/// privileges. STARTING a service requires admin, so this runs an ELEVATED
/// `talku-cli service-start` (which uses the `windows-service` crate to tell
/// the SCM to start the service). The elevation shows a UAC prompt; there is no
/// way to start a service without it unless the process is already elevated.
/// Returns true once the elevated start has been launched (the caller then
/// polls the named pipe until the service is reachable).
#[cfg(windows)]
fn start_service() -> bool {
    elevate_in_background("service-start");
    true
}

/// Is the TalkUCLI service registered with the SCM? Uses the `windows-service`
/// crate directly (no `sc` subprocess). Querying/open is permitted for the
/// interactive (non-elevated) user, so no elevation is needed.
#[cfg(windows)]
fn is_service_registered() -> bool {
    use windows_service::service::ServiceAccess;
    use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};

    let manager = match ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
    {
        Ok(m) => m,
        Err(_) => return false,
    };
    manager
        .open_service(SERVICE_NAME, ServiceAccess::QUERY_STATUS)
        .is_ok()
}

/// Is the TalkUCLI service registered AND currently running? Used to avoid
/// needlessly re-starting an already-running service.
#[cfg(windows)]
fn is_service_running() -> bool {
    use windows_service::service::ServiceAccess;
    use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};

    if !is_service_registered() {
        return false;
    }
    let manager = match ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
    {
        Ok(m) => m,
        Err(_) => return false,
    };
    let service = match manager.open_service(SERVICE_NAME, ServiceAccess::QUERY_STATUS) {
        Ok(s) => s,
        Err(_) => return false,
    };
    match service.query_status() {
        Ok(status) => {
            matches!(
                status.current_state,
                windows_service::service::ServiceState::Running
            )
        }
        Err(_) => false,
    }
}

/// Windows service name for the elevated daemon (see talku-cli/src/main.rs and
/// src-tauri/windows/hooks.nsh).
#[cfg(windows)]
const SERVICE_NAME: &str = "TalkUCLI";

#[cfg(unix)]
const DEFAULT_SOCKET_PATH: &str = "/run/talku/talku-cli.sock";

/// Filesystem path of the Unix-domain socket. Must match the resolver in
/// talku-cli/src/main.rs; `TALKU_SOCKET` overrides it for development.
#[cfg(unix)]
fn socket_path() -> std::path::PathBuf {
    std::env::var_os("TALKU_SOCKET")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(DEFAULT_SOCKET_PATH))
}

/// Open a connection to the TalkUCLI daemon for reading and writing.
///
/// On Windows this is the named pipe created by the SYSTEM service with a DACL
/// that allows the interactive user to connect, so it works from the normal
/// (non-elevated) app. On Unix it is the daemon's Unix-domain socket.
#[cfg(unix)]
async fn open_pipe() -> Result<interprocess::local_socket::tokio::Stream, String> {
    use interprocess::local_socket::{
        tokio::{prelude::*, Stream},
        GenericFilePath, ToFsName,
    };

    let path = socket_path();
    let display = path.display().to_string();
    let is_packaged_socket = path.as_path() == std::path::Path::new(DEFAULT_SOCKET_PATH);
    let name = path
        .to_fs_name::<GenericFilePath>()
        .map_err(|e| format!("Invalid socket path {display}: {e}"))?;
    Stream::connect(name).await.map_err(|e| {
        use std::io::ErrorKind;

        match (is_packaged_socket, e.kind()) {
            (true, ErrorKind::NotFound) => format!(
                "TalkU's background service is not running (no socket at {display}).\n\n\
                 Start it with:\n  sudo systemctl enable --now talku-cli\n\n\
                 If it is already running, check:\n  systemctl status talku-cli\n  journalctl -u talku-cli -e"
            ),
            (true, ErrorKind::ConnectionRefused) => format!(
                "TalkU's background service is not accepting connections at {display}.\n\n\
                 Restart it with:\n  sudo systemctl restart talku-cli\n\n\
                 If that fails, check:\n  systemctl status talku-cli\n  journalctl -u talku-cli -e"
            ),
            (true, ErrorKind::PermissionDenied) => format!(
                "Permission denied connecting to {display}.\n\n\
                 TalkU's background service may need to be restarted after an upgrade:\n  \
                 sudo systemctl restart talku-cli\n\n\
                 If that fails, check:\n  systemctl status talku-cli\n  journalctl -u talku-cli -e"
            ),
            _ => format!("Failed to connect to {display}: {e}"),
        }
    })
}

#[cfg(windows)]
async fn open_pipe() -> Result<interprocess::local_socket::tokio::Stream, String> {
    use interprocess::local_socket::{
        tokio::{prelude::*, Stream},
        GenericNamespaced, ToNsName,
    };

    let name = "TalkUCLI"
        .to_ns_name::<GenericNamespaced>()
        .map_err(|e| format!("Invalid pipe name: {e}"))?;
    Stream::connect(name)
        .await
        .map_err(|e| format!("Failed to connect to \\\\.\\pipe\\TalkUCLI: {e}"))
}

/// Persistent connection, opened lazily on first use and reused for every real
/// command (websocket-style). Guarded by a tokio mutex so only one request is in
/// flight at a time; the guard is Send-safe across awaits.
static PIPE_CONN: std::sync::OnceLock<
    tokio::sync::Mutex<Option<interprocess::local_socket::tokio::Stream>>,
> = std::sync::OnceLock::new();

/// Read a single newline-terminated line directly from the daemon connection,
/// chunk-by-chunk, stopping at the first `\n`. Mirrors `read_command` on the
/// daemon side and can be interleaved with writes on the same persistent
/// connection.
async fn read_pipe_line(
    stream: &mut interprocess::local_socket::tokio::Stream,
    timeout_ms: u64,
) -> Result<String, String> {
    use tokio::io::AsyncReadExt;
    use tokio::time::{timeout, Duration};

    let mut line = Vec::with_capacity(64);
    let mut chunk = [0u8; 256];
    loop {
        let n = timeout(Duration::from_millis(timeout_ms), stream.read(&mut chunk))
            .await
            .map_err(|_| "Timed out waiting for response".to_string())?
            .map_err(|e| format!("Failed to read response: {e}"))?;
        if n == 0 {
            if line.is_empty() {
                return Err("Connection closed by daemon".to_string());
            }
            break;
        }
        if let Some(pos) = chunk[..n].iter().position(|&b| b == b'\n') {
            line.extend_from_slice(&chunk[..pos]);
            break;
        }
        line.extend_from_slice(&chunk[..n]);
        if line.len() > 4096 {
            break;
        }
    }
    String::from_utf8(line)
        .map(|s| s.trim().to_string())
        .map_err(|e| format!("Invalid response encoding: {e}"))
}

/// Send one request over a fresh connection and return the single-line reply.
/// Used only for the lightweight liveness `ping` probe.
async fn pipe_transact(cmd: &str, timeout_ms: u64) -> Result<String, String> {
    println!("  pipe_transact: {cmd}");
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::time::{timeout, Duration};

    let stream = open_pipe().await?;
    println!("pipe opened");

    let mut req = cmd.to_string();
    req.push('\n');

    let mut reader = BufReader::new(stream);
    reader
        .get_mut()
        .write_all(req.as_bytes())
        .await
        .map_err(|e| format!("Failed to send command: {e}"))?;

    let mut line = String::new();
    timeout(
        Duration::from_millis(timeout_ms),
        reader.read_line(&mut line),
    )
    .await
    .map_err(|_| format!("Timed out waiting for response to {cmd}"))?
    .map_err(|e| format!("Failed to read response: {e}"))?;

    println!("  pipe_transact: {cmd} -> {}", line.trim().to_string());
    Ok(line.trim().to_string())
}

/// Whether the TalkUCLI daemon is reachable. Opens the endpoint and expects a
/// `pong` reply to a `ping` probe. Never starts the service or elevates.
async fn is_daemon_alive() -> Result<(), String> {
    pipe_transact("ping", 2000).await?;
    Ok(())
}

/// Make sure the elevated daemon (TalkUCLI service) is running. If the service
/// is registered but not running, start it via an ELEVATED `talku-cli
/// service-start` (starting a service requires admin, so a UAC prompt appears).
/// If no service is registered (dev shell), fall back to a one-time direct
/// elevation. Either way we then poll the named pipe until the daemon answers
/// `pong`.
#[cfg(windows)]
async fn ensure_daemon() -> Result<(), String> {
    if is_daemon_alive().await.is_ok() {
        return Ok(());
    }

    // Single-flight: concurrent connect/disconnect must not both start the
    // service (or elevate) at once. Only the first caller acts; the rest wait.
    // tokio Mutex so its guard can be held across `.await` (Send-safe).
    static STARTING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _gate = STARTING.lock().await;

    // Re-check under the gate in case someone else already started it.
    if is_daemon_alive().await.is_ok() {
        return Ok(());
    }

    if is_service_registered() {
        if !is_service_running() {
            // Registered but stopped -> start it. Starting a service needs
            // admin, so this goes through an elevated helper (UAC prompt).
            start_service();
        }
        // If it is already running, the pipe server should come up on its own;
        // either way we fall through to the liveness poll below.
    } else {
        // No preinstalled service (dev shell): fall back to a one-time direct
        // elevation, which shows a UAC prompt. The installer registers the
        // service so that installed builds never reach this path.
        elevate_in_background("daemon");
    }

    for _ in 0..50 {
        if is_daemon_alive().await.is_ok() {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }

    Err("Failed to start the TalkUCLI service".to_string())
}

/// On Unix there is no service-manager integration yet: systemd owns the
/// daemon lifecycle, so a missing daemon is a configuration error rather than
/// something the non-elevated app can fix by elevating.
#[cfg(unix)]
async fn ensure_daemon() -> Result<(), String> {
    is_daemon_alive().await
}

async fn send_command(cmd: &str) -> Result<String, String> {
    ensure_daemon().await?;
    send_command_impl(cmd).await
}

async fn send_command_timeout(cmd: &str, timeout_ms: u64) -> Result<String, String> {
    ensure_daemon().await?;
    send_command_impl_timeout(cmd, timeout_ms).await
}

/// Send a command over the persistent connection, waiting up to `timeout_ms`
/// for the reply.
async fn send_command_impl_timeout(cmd: &str, timeout_ms: u64) -> Result<String, String> {
    use tokio::io::AsyncWriteExt;
    use tokio::time::{timeout, Duration};

    let conn = PIPE_CONN.get_or_init(|| tokio::sync::Mutex::new(None));
    let mut guard = conn.lock().await;

    // Open the persistent connection lazily on first use.
    if guard.is_none() {
        *guard = Some(open_pipe().await?);
    }

    let stream = guard.as_mut().expect("connection just ensured");
    let req = format!("{cmd}\n");

    if let Err(e) = timeout(
        Duration::from_millis(timeout_ms),
        stream.write_all(req.as_bytes()),
    )
    .await
    .map_err(|_| format!("Timed out sending command {cmd}"))?
    {
        // Connection is bad; drop it so the next call reopens.
        *guard = None;
        return Err(format!("Failed to send command: {e}"));
    }

    match read_pipe_line(stream, timeout_ms).await {
        Ok(line) => Ok(line),
        Err(e) => {
            // A failed read usually means the daemon closed the connection.
            *guard = None;
            Err(format!("{e} (for {cmd})"))
        }
    }
}

/// Send a command over the persistent connection with a 10s default reply
/// timeout. Used for best-effort work (like disconnect-on-exit) where starting
/// the service would be undesirable.
async fn send_command_impl(cmd: &str) -> Result<String, String> {
    send_command_impl_timeout(cmd, 10000).await
}

/// Best-effort clean disconnect used right before the app exits. Only sends
/// `down` if a daemon is already alive (no service start), and never blocks the
/// exit on failures — the daemon cleans up stale state on its next `up`.
async fn disconnect_before_exit() -> Result<(), String> {
    if is_daemon_alive().await.is_err() {
        return Ok(()); // nothing to tear down
    }
    let resp = send_command_impl("down").await?;
    if resp.starts_with("error") {
        return Err(resp);
    }
    Ok(())
}

async fn read_status_line() -> Result<String, String> {
    // Status reads reuse the daemon's single connection (the "status" command
    // is served there), so there is no separate status broadcast port.
    let line = send_command_impl("status").await?;
    println!("{}", line);
    Ok(line)
}

fn daemon_error(response: &str) -> Option<String> {
    response.strip_prefix("error").map(|rest| {
        let trimmed = rest.trim();
        if trimmed.is_empty() {
            response.to_string()
        } else {
            trimmed.to_string()
        }
    })
}

#[tauri::command]
async fn get_vpn_status() -> Result<String, String> {
    read_status_line().await
}

/// Status last reported by the frontend. A recreated window reads this on mount
/// instead of assuming it is disconnected.
#[tauri::command]
fn get_ui_status(state: tauri::State<'_, SharedUiState>) -> Result<UiStatus, String> {
    state.lock().map(|s| s.status).map_err(|e| e.to_string())
}

#[tauri::command]
fn set_ui_status(
    app: tauri::AppHandle,
    status: UiStatus,
    state: tauri::State<'_, SharedUiState>,
) -> Result<(), String> {
    {
        let mut current = state.lock().map_err(|e| e.to_string())?;
        current.set_status(status, now_epoch_ms());
    }
    sync_tray_state(&app, status, state.inner());
    Ok(())
}

fn apply_backend_status(app: &tauri::AppHandle, status: UiStatus) {
    let state = app.state::<SharedUiState>();
    let connected_since_ms = {
        let mut current = state.lock().unwrap_or_else(|p| p.into_inner());
        current.set_status(status, now_epoch_ms());
        current.connected_since_ms
    };
    sync_tray_state(app, status, state.inner());
    let _ = app.emit(
        "vpn-status-changed",
        VpnStatusEvent {
            status,
            connected_since_ms,
        },
    );
}

fn play_cue_if_enabled(app: &tauri::AppHandle, cue: &str) {
    let enabled = app
        .state::<SharedSettings>()
        .lock()
        .map(|s| s.audio_cues.unwrap_or(true))
        .unwrap_or(true);
    if !enabled {
        return;
    }
    if let Err(e) = app.state::<AudioPlayer>().play(cue, app) {
        log::warn!("failed to play audio cue '{cue}': {e}");
    }
}

async fn poll_until_connected(timeout: std::time::Duration) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline {
        if let Ok(line) = read_status_line().await {
            if line.starts_with("connected") {
                return Ok(());
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    Err("Failed to connect.".to_string())
}

async fn connect_vpn_from_backend(app: &tauri::AppHandle, emit_error: bool) -> Result<(), String> {
    let _guard = VPN_ACTION_LOCK.lock().await;
    let current = app
        .state::<SharedUiState>()
        .lock()
        .map(|s| s.status)
        .unwrap_or(UiStatus::Disconnected);
    if current != UiStatus::Disconnected {
        return Ok(());
    }

    apply_backend_status(app, UiStatus::Connecting);
    let version = &app.package_info().version;
    let cmd = format!("up {}.{}", version.major, version.minor);
    let result = async {
        let response = send_command_timeout(&cmd, 30_000).await?;
        if let Some(err) = daemon_error(&response) {
            return Err(err);
        }
        poll_until_connected(std::time::Duration::from_secs(5)).await
    }
    .await;

    match result {
        Ok(()) => {
            apply_backend_status(app, UiStatus::Connected);
            play_cue_if_enabled(app, "connected");
            Ok(())
        }
        Err(err) => {
            if let Ok(line) = read_status_line().await {
                if line.starts_with("connected") {
                    apply_backend_status(app, UiStatus::Connected);
                    play_cue_if_enabled(app, "connected");
                    return Ok(());
                }
            }
            let _ = disconnect_before_exit().await;
            apply_backend_status(app, UiStatus::Disconnected);
            log::warn!("backend connect failed: {err}");
            if emit_error {
                let _ = app.emit("vpn-error", err.clone());
            }
            Err(err)
        }
    }
}

async fn disconnect_vpn_from_backend(
    app: &tauri::AppHandle,
    emit_error: bool,
) -> Result<(), String> {
    let _guard = VPN_ACTION_LOCK.lock().await;
    let current = app
        .state::<SharedUiState>()
        .lock()
        .map(|s| s.status)
        .unwrap_or(UiStatus::Disconnected);
    if current == UiStatus::Disconnected {
        return Ok(());
    }

    if let Err(err) = disconnect_vpn().await {
        log::warn!("backend disconnect failed: {err}");
        if emit_error {
            let _ = app.emit("vpn-error", err.clone());
        }
        return Err(err);
    }

    apply_backend_status(app, UiStatus::Disconnected);
    play_cue_if_enabled(app, "disconnected");
    Ok(())
}

/// Periodically checks whether an active tunnel is still healthy (e.g. after
/// laptop sleep/wake or a network switch). After a confirmed failure, attempts
/// one clean reconnect before transitioning the UI/tray to Disconnected.
async fn monitor_tunnel_health(app: tauri::AppHandle) {
    use std::time::Duration;

    loop {
        tokio::time::sleep(Duration::from_secs(15)).await;

        let is_connected = app
            .state::<SharedUiState>()
            .lock()
            .map(|s| s.status == UiStatus::Connected)
            .unwrap_or(false);
        if !is_connected {
            continue;
        }

        // Skip while a connect/disconnect is already in progress.
        let Ok(_probe_guard) = VPN_ACTION_LOCK.try_lock() else {
            continue;
        };
        if let Ok(line) = read_status_line().await {
            if line.starts_with("connected") {
                continue;
            }
        }
        drop(_probe_guard);

        // Recheck once after 5s to avoid reacting to a brief re-handshake.
        tokio::time::sleep(Duration::from_secs(5)).await;

        let guard = VPN_ACTION_LOCK.lock().await;
        let still_connected = app
            .state::<SharedUiState>()
            .lock()
            .map(|s| s.status == UiStatus::Connected)
            .unwrap_or(false);
        if !still_connected {
            continue;
        }
        if let Ok(line) = read_status_line().await {
            if line.starts_with("connected") {
                continue;
            }
        }

        log::warn!("tunnel health check detected dropped connection; attempting reconnect");
        apply_backend_status(&app, UiStatus::Connecting);
        let _ = disconnect_before_exit().await;

        let version = &app.package_info().version;
        let cmd = format!("up {}.{}", version.major, version.minor);
        let recovered = async {
            let response = send_command_timeout(&cmd, 30_000).await?;
            if let Some(err) = daemon_error(&response) {
                return Err(err);
            }
            poll_until_connected(Duration::from_secs(5)).await
        }
        .await;

        drop(guard);
        match recovered {
            Ok(()) => {
                log::info!("tunnel health check recovered connection");
                apply_backend_status(&app, UiStatus::Connected);
            }
            Err(e) => {
                log::warn!("tunnel reconnect failed: {e}");
                let _ = disconnect_before_exit().await;
                apply_backend_status(&app, UiStatus::Disconnected);
                play_cue_if_enabled(&app, "disconnected");
            }
        }
    }
}

#[tauri::command]
async fn disconnect_vpn() -> Result<(), String> {
    let response = send_command("down").await?;
    if let Some(err) = daemon_error(&response) {
        return Err(err);
    }
    Ok(())
}

#[tauri::command]
async fn check_config_and_connect(app: tauri::AppHandle) -> Result<(), String> {
    let version = &app.package_info().version;
    let cmd = format!("up {}.{}", version.major, version.minor);
    let response = send_command_timeout(&cmd, 30_000).await?;
    if let Some(err) = daemon_error(&response) {
        return Err(err);
    }
    Ok(())
}

/// Ask the daemon to delete its cached `talkuwg.conf` config file. Called by
/// the UI when successive connection attempts fail so the next `up` fetches a
/// fresh config from the server.
#[tauri::command]
async fn delete_config() -> Result<(), String> {
    let response = send_command("delete-config").await?;
    if let Some(err) = daemon_error(&response) {
        return Err(err);
    }
    Ok(())
}

#[derive(serde::Serialize)]
struct ProcessInfo {
    pid: u32,
    name: String,
    count: u32,
    cpu_percent: f32,
    memory_kb: u64,
}

/// Windows system/session-0 processes that must never show up in the Monitor
/// list, even the ones (like `csrss.exe`, `dwm.exe`) that also run in the
/// interactive session. Everything else running in session 0 is filtered out by
/// session id.
const SYSTEM_PROCESS_NAMES: &[&str] = &[
    "system",
    "system idle process",
    "registry",
    "smss.exe",
    "csrss.exe",
    "wininit.exe",
    "winlogon.exe",
    "services.exe",
    "lsass.exe",
    "svchost.exe",
    "lsm.exe",
    "fontdrvhost.exe",
    "dwm.exe",
    "conhost.exe",
    "sihost.exe",
    "dllhost.exe",
    "taskhostw.exe",
    "spoolsv.exe",
    "audiodg.exe",
];

/// List the processes currently visible to the app, for the Monitor menu.
///
/// System processes are filtered out (see `SYSTEM_PROCESS_NAMES`); everything
/// else is shown, one row per PID, including child processes. Sorted by name.
#[tauri::command]
fn list_processes() -> Result<Vec<ProcessInfo>, String> {
    use sysinfo::System;

    let mut system = System::new();
    system.refresh_processes_specifics(
        sysinfo::ProcessRefreshKind::new()
            .with_cpu()
            .with_memory(),
    );

    let mut list: Vec<ProcessInfo> = system
        .processes()
        .iter()
        .map(|(pid, p)| ProcessInfo {
            pid: pid.as_u32(),
            name: p.name().to_string(),
            count: 1,
            cpu_percent: p.cpu_usage(),
            memory_kb: p.memory() / 1024,
        })
        .filter(|p| {
            !SYSTEM_PROCESS_NAMES
                .iter()
                .any(|n| p.name.eq_ignore_ascii_case(n))
        })
        .collect();
    list.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    Ok(list)
}

/// Tell the daemon to run its `unreachable` scan on a process. The scan runs in
/// the background on the daemon side (it never blocks the pipe for other
/// commands), so this returns right away with `ok`, `busy` (a scan is already
/// running), or an `error`. Results are not returned to the client.
#[tauri::command]
async fn collect_unreachable(process_name: String, seconds: Option<u32>) -> Result<(), String> {
    if process_name.trim().is_empty() {
        return Err("missing process name".to_string());
    }
    let secs = seconds.unwrap_or(30).max(1);
    let cmd = format!("unreachable {} {}", process_name.trim(), secs);
    let response = send_command(&cmd).await?;
    let response = response.trim();
    if response == "ok" {
        Ok(())
    } else if response == "busy" {
        Err("A scan is already running for another process".to_string())
    } else if response.starts_with("error") {
        Err(response.to_string())
    } else {
        Err(format!("Unexpected daemon response: {response}"))
    }
}

const API_URL: &str = "https://talku.ddns.net:8000/";

/// TalkU logo in green (#23a446): shown in the system tray when the tunnel is
/// connected.
const TRAY_ICON_GREEN: &[u8] = include_bytes!("../icons/32x32.png");
/// Recolor of the same logo in red (#f44336): shown when disconnected.
const TRAY_ICON_RED: &[u8] = include_bytes!("../icons/32x32-red.png");

/// Serializes tray icon updates so rapid IPC calls can never swap the icon
/// out of order, and deduplicates redundant writes to the same icon.
static TRAY_ICON_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(target_os = "linux")]
static TRAY_TEMP_DIR: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// Prepare a unique per-launch directory for Linux `libappindicator` temp icon
/// PNGs. `tray-icon` resets its filename counter to 0 on every launch, and
/// StatusNotifier hosts (e.g. Quickshell/Noctalia) can cache stale pixmaps by
/// filename across runs, showing the wrong icon color after a relaunch.
#[cfg(target_os = "linux")]
fn prepare_tray_temp_dir() -> Option<std::path::PathBuf> {
    let base_dir = dirs::runtime_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("tray-icon");

    // Clean up stale TalkU temp dirs left by previous runs (safe because the
    // single-instance plugin already ensured we are the sole instance).
    if let Ok(entries) = std::fs::read_dir(&base_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name.to_string_lossy().starts_with("talku-") {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }

    let dir = base_dir.join(format!("talku-{}-{}", std::process::id(), now_epoch_ms()));
    if let Err(e) = std::fs::create_dir_all(&dir) {
        log::warn!("failed to create tray icon temp dir {}: {e}", dir.display());
        return None;
    }
    let _ = TRAY_TEMP_DIR.set(dir.clone());
    Some(dir)
}

fn sync_tray_icon(
    app: &tauri::AppHandle,
    connected: bool,
    state: &SharedUiState,
) -> Result<(), String> {
    let _tray_guard = TRAY_ICON_LOCK.lock().map_err(|e| e.to_string())?;
    if let Ok(current) = state.lock() {
        if current.tray_icon_connected == Some(connected) {
            return Ok(());
        }
    }

    let tray = app
        .tray_by_id("main")
        .ok_or_else(|| "tray icon not found".to_string())?;
    let bytes = if connected {
        TRAY_ICON_GREEN
    } else {
        TRAY_ICON_RED
    };
    let icon = tauri::image::Image::from_bytes(bytes)
        .map_err(|e| format!("failed to load tray icon: {e}"))?;
    tray.set_icon(Some(icon))
        .map_err(|e| format!("failed to set tray icon: {e}"))?;

    if let Ok(mut current) = state.lock() {
        current.tray_icon_connected = Some(connected);
    }
    Ok(())
}

/// Returns `(icon_connected, toggle_label, toggle_enabled, tooltip)` for the
/// tray icon, menu item, and tooltip corresponding to `status`.
fn tray_status_ui(status: UiStatus) -> (bool, &'static str, bool, &'static str) {
    match status {
        UiStatus::Connected => (true, "Disconnect", true, "TalkU — Connected"),
        UiStatus::Connecting => (false, "Connecting...", false, "TalkU — Connecting..."),
        UiStatus::Disconnected => (false, "Connect", true, "TalkU — Disconnected"),
    }
}

fn sync_tray_state(app: &tauri::AppHandle, status: UiStatus, state: &SharedUiState) {
    let (icon_connected, toggle_label, toggle_enabled, tooltip) = tray_status_ui(status);
    if let Err(e) = sync_tray_icon(app, icon_connected, state) {
        log::warn!("failed to sync tray icon: {e}");
    }
    if let Some(toggle) = app.try_state::<TrayToggleItem>() {
        let _ = toggle.0.set_text(toggle_label);
        let _ = toggle.0.set_enabled(toggle_enabled);
    }
    if let Some(tray) = app.tray_by_id("main") {
        let _ = tray.set_tooltip(Some(tooltip));
    }
}

/// Swap the tray icon to match the VPN state: `connected=true` shows the
/// original green logo, `false` shows the red variant.
#[tauri::command]
fn set_tray_icon(
    app: tauri::AppHandle,
    connected: bool,
    state: tauri::State<'_, SharedUiState>,
) -> Result<(), String> {
    sync_tray_icon(&app, connected, state.inner())
}
#[derive(serde::Deserialize)]
struct ConnectedUsersResponse {
    connected_users: i32,
}

#[tauri::command]
async fn get_connected_users_count(
    state: tauri::State<'_, SharedUiState>,
) -> Result<i32, String> {
    let url = format!("{}connected_users/", API_URL);
    let response = http_client()
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("Failed to reach server: {}", e))?;

    let body = response
        .json::<ConnectedUsersResponse>()
        .await
        .map_err(|e| format!("Failed to parse response: {}", e))?;

    if let Ok(mut s) = state.lock() {
        s.connected_users = Some(body.connected_users);
    }

    Ok(body.connected_users)
}

/// App name used for the autostart registration: the value name under
/// `HKCU\...\CurrentVersion\Run` on Windows, and the file name of the XDG
/// autostart entry (`~/.config/autostart/TalkU.desktop`) on Linux. Shared by
/// the autostart plugin registration and the icon patch below.
const AUTOSTART_APP_NAME: &str = "TalkU";

/// Icon name for the Linux XDG autostart entry. Matches the icon the Tauri
/// bundler installs into the hicolor theme (`talku.png`) and the one in its
/// own generated desktop file, so desktops show the TalkU logo in
/// startup-applications panels instead of a generic icon.
#[cfg(target_os = "linux")]
const AUTOSTART_ICON_NAME: &str = "talku";

/// Is the app currently set to launch on sign-in?
#[tauri::command]
fn get_launch_on_startup(app: tauri::AppHandle) -> Result<bool, String> {
    use tauri_plugin_autostart::ManagerExt;
    app.autolaunch().is_enabled().map_err(|e| e.to_string())
}

/// Enable or disable launching the app when the user signs in. Enabled writes
/// the full path to this executable (with `--autostart`, so a startup run
/// starts hidden/background); disabled removes the entry.
#[tauri::command]
fn set_launch_on_startup(enabled: bool, app: tauri::AppHandle) -> Result<(), String> {
    use tauri_plugin_autostart::ManagerExt;
    let autostart = app.autolaunch();
    if enabled {
        autostart.enable().map_err(|e| e.to_string())?;
        // The plugin's generated XDG entry carries no icon, so Linux desktops
        // would show a generic one in startup-applications panels; patch ours
        // into the entry the plugin just wrote.
        #[cfg(target_os = "linux")]
        add_icon_to_autostart_entry()?;
    } else {
        autostart.disable().map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Patch an `Icon=` key into the XDG autostart entry the plugin writes, at
/// `~/.config/autostart/TalkU.desktop`. A no-op when the entry already sets an
/// icon (e.g. a hand-edited entry), so user choices are never overwritten.
#[cfg(target_os = "linux")]
fn add_icon_to_autostart_entry() -> Result<(), String> {
    // Mirrors where `auto-launch` (the plugin's backend) puts the entry:
    // `dirs::home_dir()/.config/autostart/{app_name}.desktop`.
    let home = dirs::home_dir()
        .ok_or_else(|| "could not resolve home directory for autostart entry".to_string())?;
    let entry = home
        .join(".config")
        .join("autostart")
        .join(format!("{AUTOSTART_APP_NAME}.desktop"));
    add_icon_to_desktop_entry(&entry)
}

/// Add `Icon=` to the desktop entry at `entry`, if it has none yet.
#[cfg(target_os = "linux")]
fn add_icon_to_desktop_entry(entry: &std::path::Path) -> Result<(), String> {
    let contents = std::fs::read_to_string(entry)
        .map_err(|e| format!("failed to read autostart entry {}: {e}", entry.display()))?;
    let Some(patched) = desktop_entry_with_icon(&contents, AUTOSTART_ICON_NAME) else {
        return Ok(());
    };
    std::fs::write(entry, patched)
        .map_err(|e| format!("failed to write autostart entry {}: {e}", entry.display()))
}

/// Return `contents` with an `Icon=` key appended, or `None` when the entry
/// already sets one. The plugin's backend writes no trailing newline, so one
/// is added before the key when missing.
#[cfg(target_os = "linux")]
fn desktop_entry_with_icon(contents: &str, icon_name: &str) -> Option<String> {
    let has_icon = contents
        .lines()
        .any(|line| line.trim_start().to_ascii_lowercase().starts_with("icon="));
    if has_icon {
        return None;
    }
    let mut patched = contents.to_string();
    if !patched.ends_with('\n') {
        patched.push('\n');
    }
    patched.push_str("Icon=");
    patched.push_str(icon_name);
    patched.push('\n');
    Some(patched)
}

/// Absolute path to the JSON file that persists app settings (the monitored
/// games + the auto-connect flag), inside the OS app-config dir.
fn settings_path(app: &tauri::AppHandle) -> Result<std::path::PathBuf, String> {
    let dir = app
        .path()
        .app_config_dir()
        .map_err(|e| format!("could not resolve config dir: {e}"))?;
    Ok(dir.join("settings.json"))
}

#[tauri::command]
fn get_auto_connect(settings: tauri::State<'_, SharedSettings>) -> Result<bool, String> {
    Ok(settings
        .lock()
        .map(|s| s.auto_connect_on_game)
        .unwrap_or(false))
}

#[tauri::command]
fn set_auto_connect(
    enabled: bool,
    app: tauri::AppHandle,
    settings: tauri::State<'_, SharedSettings>,
    notify: tauri::State<'_, SettingsNotify>,
) -> Result<(), String> {
    if let Ok(mut s) = settings.lock() {
        s.auto_connect_on_game = enabled;
        let path = settings_path(&app)?;
        s.save(&path);
    }
    notify.notify_one();
    Ok(())
}

#[tauri::command]
fn get_monitored_games(settings: tauri::State<'_, SharedSettings>) -> Result<Vec<String>, String> {
    Ok(settings
        .lock()
        .map(|s| s.monitored_games.clone())
        .unwrap_or_default())
}

#[tauri::command]
fn get_audio_cues(settings: tauri::State<'_, SharedSettings>) -> Result<bool, String> {
    // Unset (None) means the user never touched the toggle -> cues are on.
    Ok(settings
        .lock()
        .map(|s| s.audio_cues.unwrap_or(true))
        .unwrap_or(true))
}

#[tauri::command]
fn set_audio_cues(
    enabled: bool,
    app: tauri::AppHandle,
    settings: tauri::State<'_, SharedSettings>,
) -> Result<(), String> {
    if let Ok(mut s) = settings.lock() {
        s.audio_cues = Some(enabled);
        let path = settings_path(&app)?;
        s.save(&path);
    }
    Ok(())
}

#[tauri::command]
fn add_monitored_game(
    name: String,
    app: tauri::AppHandle,
    settings: tauri::State<'_, SharedSettings>,
    notify: tauri::State<'_, SettingsNotify>,
) -> Result<(), String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("game name is required".to_string());
    }
    let normalized = settings::normalize_game(name);
    if let Ok(mut s) = settings.lock() {
        if !s
            .monitored_games
            .iter()
            .any(|g| settings::normalize_game(g) == normalized)
        {
            s.monitored_games.push(name.to_string());
        }
        let path = settings_path(&app)?;
        s.save(&path);
    }
    notify.notify_one();
    Ok(())
}

#[tauri::command]
fn remove_monitored_game(
    name: String,
    app: tauri::AppHandle,
    settings: tauri::State<'_, SharedSettings>,
    notify: tauri::State<'_, SettingsNotify>,
) -> Result<(), String> {
    let normalized = settings::normalize_game(&name);
    if let Ok(mut s) = settings.lock() {
        s.monitored_games
            .retain(|g| settings::normalize_game(g) != normalized);
        let path = settings_path(&app)?;
        s.save(&path);
    }
    notify.notify_one();
    Ok(())
}

/// Long-running background task that watches for monitored game processes and
/// connects or disconnects the VPN directly in Rust so auto-connect works even
/// when the window is closed to the tray (or launched with `--autostart`).
///
/// Sleeps on `notify` with zero CPU usage when auto-connect is disabled or no
/// games are configured. When active, refreshes only process names every 2s.
async fn watch_games(app: tauri::AppHandle, settings: SharedSettings, notify: SettingsNotify) {
    use std::time::Duration;
    use sysinfo::{ProcessRefreshKind, System};

    let mut system = System::new();
    let mut game_was_running = false;
    let poll_interval = Duration::from_secs(2);

    loop {
        let (enabled, games) = {
            let s = settings.lock().unwrap_or_else(|p| p.into_inner());
            (s.auto_connect_on_game, s.monitored_games.clone())
        };

        if !enabled || games.is_empty() {
            game_was_running = false;
            notify.notified().await;
            continue;
        }

        system.refresh_processes_specifics(ProcessRefreshKind::new());
        let game_names: Vec<String> =
            games.iter().map(|g| settings::normalize_game(g)).collect();
        let any_running = system.processes().values().any(|p| {
            let name = settings::normalize_game(&p.name().to_string());
            game_names.contains(&name)
        });

        if any_running && !game_was_running {
            game_was_running = true;
            let _ = connect_vpn_from_backend(&app, false).await;
        } else if !any_running && game_was_running {
            game_was_running = false;
            let _ = disconnect_vpn_from_backend(&app, false).await;
        }

        tokio::select! {
            _ = tokio::time::sleep(poll_interval) => {}
            _ = notify.notified() => {}
        }
    }
}

const WINDOW_WIDTH: f64 = 450.0;
const WINDOW_HEIGHT: f64 = 400.0;
// On Linux/GTK3/Wayland, tao defers `set_resizable(false)` until the first
// configure event; on tiling compositors (e.g. Niri), GTK3 then locks
// min/max size to the compositor's initial tiled dimensions. Leaving
// `resizable(true)` with `min == max` lets GTK3 emit the exact 450x400
// bounds while still preventing resizing.
const WINDOW_RESIZABLE: bool = cfg!(target_os = "linux");

/// Remove Windows 11's native DWM 1px glossy border and 8px corner rounding
/// on an undecorated transparent window so only the app's own CSS rounded
/// surface is visible.
#[cfg(windows)]
fn configure_windows_borderless(window: &tauri::WebviewWindow) {
    use std::ffi::c_void;

    #[link(name = "dwmapi")]
    extern "system" {
        fn DwmSetWindowAttribute(
            hwnd: *mut c_void,
            dw_attribute: u32,
            pv_attribute: *const c_void,
            cb_attribute: u32,
        ) -> i32;
    }

    const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
    const DWMWCP_DONOTROUND: u32 = 1;
    const DWMWA_BORDER_COLOR: u32 = 34;
    const DWMWA_COLOR_NONE: u32 = 0xFFFF_FFFE;

    let Ok(hwnd) = window.hwnd() else {
        return;
    };
    let raw_hwnd = hwnd.0 as *mut c_void;

    unsafe {
        let _ = DwmSetWindowAttribute(
            raw_hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&DWMWCP_DONOTROUND as *const u32).cast::<c_void>(),
            std::mem::size_of::<u32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            raw_hwnd,
            DWMWA_BORDER_COLOR,
            (&DWMWA_COLOR_NONE as *const u32).cast::<c_void>(),
            std::mem::size_of::<u32>() as u32,
        );
    }
}

/// Show the existing main window, or rebuild it after it was destroyed on
/// close. Closing (rather than hiding) lets the WebView process exit, so the
/// tray must be able to bring up a completely new window.
fn open_main_window(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
        return;
    }

    let snapshot = app
        .state::<SharedUiState>()
        .lock()
        .ok()
        .map(|s| *s)
        .unwrap_or_default();
    let update_snapshot = app
        .state::<update::SharedUpdateState>()
        .lock()
        .ok()
        .map(|s| s.clone())
        .unwrap_or_default();
    let bootstrap = WindowBootstrap {
        restored: true,
        status: snapshot.status,
        connected_since_ms: snapshot.connected_since_ms,
        connected_users: snapshot.connected_users,
        app_version: app.package_info().version.to_string(),
        available_update: update_snapshot.available_version,
        update_dismissed: update_snapshot.dismissed,
    };

    let mut builder =
        WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
            .title("TalkU")
            .decorations(false)
            .transparent(true)
            .shadow(false)
            .resizable(WINDOW_RESIZABLE)
            .inner_size(WINDOW_WIDTH, WINDOW_HEIGHT)
            .min_inner_size(WINDOW_WIDTH, WINDOW_HEIGHT)
            .max_inner_size(WINDOW_WIDTH, WINDOW_HEIGHT);

    if let Some(window_pos::SavedPosition::Physical {
        logical_x,
        logical_y,
        ..
    }) = snapshot.window_position
    {
        builder = builder.position(logical_x, logical_y);
    }

    if let Ok(payload) = serde_json::to_string(&bootstrap) {
        builder = builder.initialization_script(format!(
            "window.__TALKU_INITIAL_STATE__ = {payload};"
        ));
    }

    if let Ok(window) = builder.build() {
        #[cfg(windows)]
        configure_windows_borderless(&window);

        match snapshot.window_position {
            Some(window_pos::SavedPosition::Physical { x, y, .. }) => {
                let _ = window.set_position(tauri::Position::Physical(
                    tauri::PhysicalPosition::new(x, y),
                ));
            }
            Some(window_pos::SavedPosition::Logical(x, y)) => {
                window_pos::restore_wayland_position((x, y));
            }
            None => {}
        }
    }
}

/// WebKitGTK keeps a closed WebView's WebProcess in a cache for reuse, which
/// leaves ~140 MB resident while the tray keeps the main process alive. WebKit
/// has no public "clear process cache" API, so after destroying the window we
/// terminate only the WebKitWebProcess children that belong to this app.
#[cfg(target_os = "linux")]
fn terminate_cached_web_processes() {
    let own_pid = std::process::id();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return;
    };

    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<i32>().ok())
        else {
            continue;
        };

        let Ok(status) = std::fs::read_to_string(entry.path().join("status")) else {
            continue;
        };
        let is_our_child = status.lines().find_map(|line| {
            line.strip_prefix("PPid:")
                .and_then(|value| value.trim().parse::<u32>().ok())
        }) == Some(own_pid);
        if !is_our_child {
            continue;
        }

        let comm = std::fs::read_to_string(entry.path().join("comm")).unwrap_or_default();
        // /proc/<pid>/comm truncates names to 15 chars.
        if !comm.starts_with("WebKitWebProc") {
            continue;
        }

        unsafe {
            libc::kill(pid, libc::SIGTERM);
        }
        log::info!("terminated cached WebKitWebProcess {}", pid);
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // Fixes graphical errors
    std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1");

    let audio_player = AudioPlayer::new();

    tauri::Builder::default()
        .manage(audio_player)
        .manage(std::sync::Arc::new(std::sync::Mutex::new(UiState::default())) as SharedUiState)
        .manage(std::sync::Arc::new(tokio::sync::Notify::new()) as SettingsNotify)
        .manage(
            std::sync::Arc::new(std::sync::Mutex::new(update::UpdateState::default()))
                as update::SharedUpdateState,
        )
        .plugin(
            tauri_plugin_log::Builder::new()
                .level(tauri_plugin_log::log::LevelFilter::Info)
                .build(),
        )
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            open_main_window(app);
        }))
        .plugin(tauri_plugin_opener::init())
        // Launch-at-login. Uses the OS-native mechanism per platform: the
        // `TalkU` value under HKCU\...\CurrentVersion\Run on Windows and an
        // XDG autostart `.desktop` file in ~/.config/autostart on Linux.
        // `--autostart` is passed back on startup runs so the app starts
        // hidden in the tray instead of opening its window.
        .plugin(
            tauri_plugin_autostart::Builder::new()
                .app_name(AUTOSTART_APP_NAME)
                .args(["--autostart"])
                .build(),
        )
        .manage(
            std::sync::Arc::new(std::sync::Mutex::new(settings::AppSettings::default()))
                as SharedSettings,
        )
        .invoke_handler(tauri::generate_handler![
            play_audio,
            stop_audio,
            check_config_and_connect,
            disconnect_vpn,
            get_vpn_status,
            get_connected_users_count,
            list_processes,
            collect_unreachable,
            get_launch_on_startup,
            set_launch_on_startup,
            get_auto_connect,
            set_auto_connect,
            get_monitored_games,
            add_monitored_game,
            remove_monitored_game,
            get_audio_cues,
            set_audio_cues,
            delete_config,
            set_tray_icon,
            get_ui_status,
            set_ui_status,
            update::check_for_update,
            update::install_update,
            update::dismiss_update_prompt
        ])
        .setup(|app| {
            // Load persisted settings (monitored games + auto-connect flag) into
            // the managed state, then start the background game watcher.
            {
                use tauri::Manager;
                let shared: SharedSettings = app.state::<SharedSettings>().inner().clone();
                if let Ok(path) = settings_path(app.handle()) {
                    let loaded = settings::AppSettings::load(&path);
                    if let Ok(mut s) = shared.lock() {
                        *s = loaded;
                    }
                }
                let watcher_settings = shared.clone();
                let watcher_app = app.handle().clone();
                let watcher_notify = app.state::<SettingsNotify>().inner().clone();
                watcher_notify.notify_one();
                tauri::async_runtime::spawn(async move {
                    watch_games(watcher_app, watcher_settings, watcher_notify).await;
                });

                let health_app = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    monitor_tunnel_health(health_app).await;
                });
            }

            let toggle_i = MenuItem::with_id(app, "toggle_vpn", "Connect", true, None::<&str>)?;
            let show_i = MenuItem::with_id(app, "show", "Show", true, None::<&str>)?;
            let exit_i = MenuItem::with_id(app, "exit", "Exit", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&toggle_i, &show_i, &exit_i])?;
            app.manage(TrayToggleItem(toggle_i));

            let initial_icon = tauri::image::Image::from_bytes(TRAY_ICON_RED)
                .expect("failed to load initial red tray icon");
            let mut tray_builder = TrayIconBuilder::with_id("main")
                .icon(initial_icon)
                .tooltip("TalkU — Disconnected")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_tray_icon_event(|tray, event| {
                    println!("Tray event");
                    if let tauri::tray::TrayIconEvent::Click {
                        button: tauri::tray::MouseButton::Left,
                        ..
                    } = event
                    {
                        open_main_window(tray.app_handle());
                    }
                })
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "toggle_vpn" => {
                        let app_handle = app.clone();
                        tauri::async_runtime::spawn(async move {
                            let status = app_handle
                                .state::<SharedUiState>()
                                .lock()
                                .map(|s| s.status)
                                .unwrap_or(UiStatus::Disconnected);
                            match status {
                                UiStatus::Disconnected => {
                                    let _ = connect_vpn_from_backend(&app_handle, true).await;
                                }
                                UiStatus::Connected => {
                                    let _ = disconnect_vpn_from_backend(&app_handle, true).await;
                                }
                                UiStatus::Connecting => {}
                            }
                        });
                    }
                    "show" => open_main_window(app),
                    "exit" => {
                        // Disconnect cleanly (if connected) before exiting so the
                        // tunnel/adapter is torn down rather than left running.
                        let _ = tauri::async_runtime::block_on(disconnect_before_exit());

                        app.exit(0);
                    }
                    _ => {}
                });

            #[cfg(target_os = "linux")]
            if let Some(dir) = prepare_tray_temp_dir() {
                tray_builder = tray_builder.temp_dir_path(dir);
            }

            let _tray = tray_builder.build(app)?;
            if let Ok(mut state) = app.state::<SharedUiState>().lock() {
                state.tray_icon_connected = Some(false);
            }

            // When launched at sign-in (registry Run entry on Windows, XDG
            // autostart `.desktop` on Linux — both pass `--autostart`), close
            // the initial window so no WebView process is kept resident; the
            // tray recreates it on demand.
            if std::env::args().any(|a| a == "--autostart") {
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.close();
                }
            } else {
                #[cfg(windows)]
                if let Some(window) = app.get_webview_window("main") {
                    configure_windows_borderless(&window);
                }
            }

            Ok(())
        })
        .on_window_event(|window, event| {
            if window.label() != "main" {
                return;
            }

            match event {
                tauri::WindowEvent::Moved(pos) => {
                    if let Some(logical) = window_pos::position_from_moved(window, pos) {
                        if let Ok(mut state) = window.app_handle().state::<SharedUiState>().lock() {
                            state.window_position = Some(logical);
                        }
                    }
                }
                tauri::WindowEvent::CloseRequested { .. } => {
                    if let Some(logical) = window_pos::capture_position(window) {
                        if let Ok(mut state) = window.app_handle().state::<SharedUiState>().lock() {
                            state.window_position = Some(logical);
                        }
                    }
                }
                // Vue's onUnmounted never runs here: closing a Tauri window tears
                // down the WebView process, it does not unmount the Vue app. Log
                // and release native resources from the window lifecycle instead.
                tauri::WindowEvent::Destroyed => {
                    log::info!("main window destroyed; WebView resources released");
                    #[cfg(target_os = "linux")]
                    {
                        unsafe {
                            libc::malloc_trim(0);
                        }
                        // Give WebKit a moment to finish dropping the WebView,
                        // then release its cached WebProcess so the tray-only
                        // state does not keep ~140 MB resident. Guard against
                        // killing a newly reopened window's WebProcess.
                        let app_handle = window.app_handle().clone();
                        tauri::async_runtime::spawn(async move {
                            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                            if app_handle.get_webview_window("main").is_none() {
                                terminate_cached_web_processes();
                            }
                        });
                    }
                }
                _ => {}
            }
        })
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|_app_handle, event| {
            match event {
                // Closing the last window must not kill the tray app. Explicit
                // exits (tray "Quit" -> app.exit(0)) carry a code and still exit.
                RunEvent::ExitRequested { api, code, .. } if code.is_none() => {
                    api.prevent_exit();
                }
                RunEvent::Exit => {
                    #[cfg(target_os = "linux")]
                    if let Some(dir) = TRAY_TEMP_DIR.get() {
                        let _ = std::fs::remove_dir_all(dir);
                    }
                }
                _ => {}
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ui_state_tracks_connected_since_ms() {
        let mut state = UiState::default();
        assert!(state.status == UiStatus::Disconnected);
        assert_eq!(state.connected_since_ms, None);

        state.set_status(UiStatus::Connecting, 1_000);
        assert!(state.status == UiStatus::Connecting);
        assert_eq!(state.connected_since_ms, None);

        state.set_status(UiStatus::Connected, 2_500);
        assert!(state.status == UiStatus::Connected);
        assert_eq!(state.connected_since_ms, Some(2_500));

        // Repeated Connected updates preserve the original timestamp.
        state.set_status(UiStatus::Connected, 9_999);
        assert!(state.status == UiStatus::Connected);
        assert_eq!(state.connected_since_ms, Some(2_500));

        state.set_status(UiStatus::Disconnected, 10_000);
        assert!(state.status == UiStatus::Disconnected);
        assert_eq!(state.connected_since_ms, None);

        state.set_status(UiStatus::Connected, 12_000);
        assert_eq!(state.connected_since_ms, Some(12_000));

        state.set_status(UiStatus::Connecting, 13_000);
        assert_eq!(state.connected_since_ms, None);
    }

    #[test]
    fn ui_state_tracks_tray_icon_independently() {
        let mut state = UiState::default();
        assert_eq!(state.tray_icon_connected, None);

        state.tray_icon_connected = Some(false);
        state.set_status(UiStatus::Connected, 1_000);
        assert_eq!(state.tray_icon_connected, Some(false));

        state.tray_icon_connected = Some(true);
        state.set_status(UiStatus::Disconnected, 2_000);
        assert_eq!(state.tray_icon_connected, Some(true));
    }

    #[test]
    fn tray_status_ui_maps_all_states() {
        assert_eq!(
            tray_status_ui(UiStatus::Disconnected),
            (false, "Connect", true, "TalkU — Disconnected")
        );
        assert_eq!(
            tray_status_ui(UiStatus::Connecting),
            (false, "Connecting...", false, "TalkU — Connecting...")
        );
        assert_eq!(
            tray_status_ui(UiStatus::Connected),
            (true, "Disconnect", true, "TalkU — Connected")
        );
    }

    #[test]
    fn window_bootstrap_serializes_camel_case() {
        let bootstrap = WindowBootstrap {
            restored: true,
            status: UiStatus::Connected,
            connected_since_ms: Some(1_700_000_000_000),
            connected_users: Some(42),
            app_version: "3.1.0".to_string(),
            available_update: Some("3.2".to_string()),
            update_dismissed: true,
        };
        let value: serde_json::Value = serde_json::to_value(&bootstrap).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "restored": true,
                "status": "connected",
                "connectedSinceMs": 1_700_000_000_000u64,
                "connectedUsers": 42,
                "appVersion": "3.1.0",
                "availableUpdate": "3.2",
                "updateDismissed": true
            })
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn autostart_entry_gets_icon_key() {
        // Exact shape auto-launch 0.6.0 writes for the TalkU entry, including
        // the missing trailing newline.
        let generated = "[Desktop Entry]\nType=Application\nVersion=1.0\nName=TalkU\nComment=TalkU startup script\nExec=/usr/bin/talku --autostart\nStartupNotify=false\nTerminal=false";
        let entry = std::env::temp_dir().join("talku-autostart-test.desktop");
        std::fs::write(&entry, generated).unwrap();

        add_icon_to_desktop_entry(&entry).unwrap();
        assert_eq!(
            std::fs::read_to_string(&entry).unwrap(),
            format!("{generated}\nIcon=talku\n")
        );

        // Idempotent: a second pass leaves the already-patched entry alone.
        add_icon_to_desktop_entry(&entry).unwrap();
        assert_eq!(
            std::fs::read_to_string(&entry).unwrap(),
            format!("{generated}\nIcon=talku\n")
        );

        // An icon the user set themselves is never overwritten.
        let hand_edited = "[Desktop Entry]\nName=TalkU\nIcon=custom-icon\n";
        std::fs::write(&entry, hand_edited).unwrap();
        add_icon_to_desktop_entry(&entry).unwrap();
        assert_eq!(std::fs::read_to_string(&entry).unwrap(), hand_edited);

        std::fs::remove_file(&entry).unwrap();
    }
}
