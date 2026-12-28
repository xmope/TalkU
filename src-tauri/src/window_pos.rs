//! Save and restore TalkU's window position across close-to-tray -> reopen.
//!
//! - On Windows, macOS, and Linux/X11, Tauri's `outer_position` / `Moved` events
//!   and `WebviewWindowBuilder::position` work directly.
//! - On Linux/Wayland, `xdg-shell` hides global coordinates from clients. When
//!   running under Niri (`$NIRI_SOCKET`), we query and restore our own PID's
//!   floating window position via Niri's JSON IPC socket.

/// Minimum valid coordinate; Windows reports `-32000` for minimized windows,
/// which must never be persisted as a real window position, while still
/// allowing valid negative coordinates on secondary monitors left/above primary.
const MIN_VALID_COORD: f64 = -16_000.0;
const MIN_VALID_PHYSICAL_COORD: i32 = -16_000;

/// Saved window position. Non-Wayland platforms (Windows, macOS, X11) keep the
/// exact physical pixel coordinates alongside logical coordinates so mixed-DPI
/// multi-monitor restores never drift.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SavedPosition {
    Physical {
        x: i32,
        y: i32,
        logical_x: f64,
        logical_y: f64,
    },
    Logical(f64, f64),
}

pub fn is_wayland() -> bool {
    #[cfg(target_os = "linux")]
    {
        std::env::var_os("WAYLAND_DISPLAY").is_some()
            && std::env::var_os("GDK_BACKEND").as_deref() != Some(std::ffi::OsStr::new("x11"))
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

fn safe_scale_factor(window: &tauri::Window) -> f64 {
    window
        .scale_factor()
        .ok()
        .filter(|s| s.is_finite() && *s > 0.0)
        .unwrap_or(1.0)
}

fn to_saved_physical(window: &tauri::Window, pos: tauri::PhysicalPosition<i32>) -> Option<SavedPosition> {
    let (x, y) = validate_physical_position((pos.x, pos.y))?;
    let logical = pos.to_logical::<f64>(safe_scale_factor(window));
    let (logical_x, logical_y) = validate_position((logical.x, logical.y))?;
    Some(SavedPosition::Physical {
        x,
        y,
        logical_x,
        logical_y,
    })
}

pub fn capture_position(window: &tauri::Window) -> Option<SavedPosition> {
    if is_wayland() {
        #[cfg(target_os = "linux")]
        {
            return niri::query_own_floating_position().map(|(_, (x, y))| SavedPosition::Logical(x, y));
        }
        #[cfg(not(target_os = "linux"))]
        {
            return None;
        }
    }

    if window.is_minimized().unwrap_or(false) {
        return None;
    }

    let pos = window.outer_position().ok()?;
    to_saved_physical(window, pos)
}

pub fn position_from_moved(
    window: &tauri::Window,
    pos: &tauri::PhysicalPosition<i32>,
) -> Option<SavedPosition> {
    if is_wayland() || window.is_minimized().unwrap_or(false) {
        return None;
    }

    to_saved_physical(window, *pos)
}

fn validate_physical_position(pos: (i32, i32)) -> Option<(i32, i32)> {
    if pos.0 > MIN_VALID_PHYSICAL_COORD && pos.1 > MIN_VALID_PHYSICAL_COORD {
        Some(pos)
    } else {
        None
    }
}

fn validate_position(pos: (f64, f64)) -> Option<(f64, f64)> {
    if pos.0.is_finite()
        && pos.1.is_finite()
        && pos.0 > MIN_VALID_COORD
        && pos.1 > MIN_VALID_COORD
    {
        Some(pos)
    } else {
        None
    }
}

pub fn restore_wayland_position(pos: (f64, f64)) {
    #[cfg(target_os = "linux")]
    {
        if !is_wayland() || std::env::var_os("NIRI_SOCKET").is_none() {
            return;
        }

        tauri::async_runtime::spawn(async move {
            let own_pid = std::process::id();
            let mut floating_polls = 0u32;

            for _ in 0..75 {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                let Some(win) = niri::query_own_floating_window(own_pid) else {
                    continue;
                };
                floating_polls += 1;

                let expected_size = win.layout.window_size == [450, 400];
                if !expected_size && floating_polls < 5 {
                    continue;
                }

                if let Err(e) = niri::move_floating_window(win.id, pos) {
                    log::warn!("failed to restore Niri window position: {e}");
                }
                return;
            }
        });
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pos;
    }
}

#[cfg(target_os = "linux")]
mod niri {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;
    use std::path::Path;
    use std::time::Duration;

    const IPC_TIMEOUT: Duration = Duration::from_millis(150);

    #[derive(serde::Deserialize)]
    struct Reply {
        #[serde(rename = "Ok")]
        ok: Option<OkReply>,
    }

    #[derive(serde::Deserialize)]
    struct OkReply {
        #[serde(rename = "Windows")]
        windows: Option<Vec<NiriWindow>>,
    }

    #[derive(Clone, Debug, serde::Deserialize)]
    pub(super) struct NiriWindow {
        pub id: u64,
        pub pid: Option<u32>,
        pub is_floating: bool,
        pub layout: NiriLayout,
    }

    #[derive(Clone, Debug, serde::Deserialize)]
    pub(super) struct NiriLayout {
        pub tile_pos_in_workspace_view: Option<[f64; 2]>,
        pub window_size: [i32; 2],
    }

    fn send_request(socket_path: &Path, request: &serde_json::Value) -> Result<String, String> {
        let mut stream = UnixStream::connect(socket_path).map_err(|e| e.to_string())?;
        let _ = stream.set_read_timeout(Some(IPC_TIMEOUT));
        let _ = stream.set_write_timeout(Some(IPC_TIMEOUT));

        let mut line = serde_json::to_string(request).map_err(|e| e.to_string())?;
        line.push('\n');
        stream
            .write_all(line.as_bytes())
            .map_err(|e| e.to_string())?;
        stream.flush().map_err(|e| e.to_string())?;

        let mut reader = BufReader::new(stream);
        let mut response = String::new();
        reader
            .read_line(&mut response)
            .map_err(|e| e.to_string())?;
        Ok(response)
    }

    pub(super) fn select_own_floating_window(
        windows: &[NiriWindow],
        own_pid: u32,
    ) -> Option<NiriWindow> {
        windows
            .iter()
            .find(|w| w.pid == Some(own_pid) && w.is_floating)
            .cloned()
    }

    pub(super) fn query_own_floating_window_at(
        socket_path: &Path,
        own_pid: u32,
    ) -> Option<NiriWindow> {
        let raw = send_request(socket_path, &serde_json::json!("Windows")).ok()?;
        let reply: Reply = serde_json::from_str(&raw).ok()?;
        let windows = reply.ok?.windows?;
        select_own_floating_window(&windows, own_pid)
    }

    pub(super) fn query_own_floating_window(own_pid: u32) -> Option<NiriWindow> {
        let socket_path = std::env::var_os("NIRI_SOCKET")?;
        query_own_floating_window_at(Path::new(&socket_path), own_pid)
    }

    pub(super) fn query_own_floating_position() -> Option<(u64, (f64, f64))> {
        let win = query_own_floating_window(std::process::id())?;
        let [x, y] = win.layout.tile_pos_in_workspace_view?;
        super::validate_position((x, y)).map(|pos| (win.id, pos))
    }

    #[derive(serde::Deserialize)]
    struct ActionReply {
        #[serde(rename = "Err")]
        err: Option<serde_json::Value>,
    }

    pub(super) fn move_floating_window_at(
        socket_path: &Path,
        window_id: u64,
        pos: (f64, f64),
    ) -> Result<(), String> {
        let req = serde_json::json!({
            "Action": {
                "MoveFloatingWindow": {
                    "id": window_id,
                    "x": { "SetFixed": pos.0 },
                    "y": { "SetFixed": pos.1 },
                }
            }
        });
        let raw = send_request(socket_path, &req)?;
        let reply: ActionReply = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
        if let Some(err) = reply.err {
            return Err(err.to_string());
        }
        Ok(())
    }

    pub(super) fn move_floating_window(window_id: u64, pos: (f64, f64)) -> Result<(), String> {
        let socket_path =
            std::env::var_os("NIRI_SOCKET").ok_or_else(|| "NIRI_SOCKET is not set".to_string())?;
        move_floating_window_at(Path::new(&socket_path), window_id, pos)
    }
}

#[cfg(test)]
mod common_tests {
    use super::*;

    #[test]
    fn validate_physical_position_accepts_normal_and_secondary_monitors() {
        assert_eq!(validate_physical_position((0, 0)), Some((0, 0)));
        assert_eq!(validate_physical_position((500, 300)), Some((500, 300)));
        // Secondary monitor positioned left of the primary display.
        assert_eq!(validate_physical_position((-1200, 100)), Some((-1200, 100)));
    }

    #[test]
    fn validate_physical_position_rejects_windows_minimized_sentinel() {
        assert_eq!(validate_physical_position((-32000, -32000)), None);
        assert_eq!(validate_physical_position((-32000, 100)), None);
        assert_eq!(validate_physical_position((100, -32000)), None);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::niri;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;

    #[test]
    fn niri_selects_own_floating_window_by_pid() {
        let windows = vec![
            // Same title/size in practice, wrong PID.
            niri::NiriWindow {
                id: 1,
                pid: Some(999),
                is_floating: true,
                layout: niri::NiriLayout {
                    tile_pos_in_workspace_view: Some([10.0, 20.0]),
                    window_size: [450, 400],
                },
            },
            // Own PID, but not floating.
            niri::NiriWindow {
                id: 2,
                pid: Some(42),
                is_floating: false,
                layout: niri::NiriLayout {
                    tile_pos_in_workspace_view: None,
                    window_size: [1272, 1430],
                },
            },
            // Own PID and floating.
            niri::NiriWindow {
                id: 3,
                pid: Some(42),
                is_floating: true,
                layout: niri::NiriLayout {
                    tile_pos_in_workspace_view: Some([300.0, 250.0]),
                    window_size: [450, 400],
                },
            },
        ];

        let selected = niri::select_own_floating_window(&windows, 42).unwrap();
        assert_eq!(selected.id, 3);
        assert_eq!(selected.layout.tile_pos_in_workspace_view, Some([300.0, 250.0]));
    }

    #[test]
    fn niri_ipc_query_and_move_roundtrip() {
        let socket_path = std::env::temp_dir().join(format!(
            "talku-niri-mock-{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&socket_path);
        let listener = UnixListener::bind(&socket_path).unwrap();

        let server = std::thread::spawn(move || {
            let mut captured = Vec::new();
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let parsed: serde_json::Value = serde_json::from_str(&line).unwrap();
                captured.push(parsed.clone());

                let reply = if parsed == serde_json::json!("Windows") {
                    serde_json::json!({
                        "Ok": {
                            "Windows": [{
                                "id": 77,
                                "pid": 4242,
                                "is_floating": true,
                                "layout": {
                                    "tile_pos_in_workspace_view": [310.0, 220.0],
                                    "window_size": [450, 400]
                                }
                            }]
                        }
                    })
                } else {
                    serde_json::json!({ "Ok": "Handled" })
                };
                writeln!(stream, "{reply}").unwrap();
            }
            captured
        });

        let win = niri::query_own_floating_window_at(&socket_path, 4242).unwrap();
        assert_eq!(win.id, 77);
        assert_eq!(win.layout.tile_pos_in_workspace_view, Some([310.0, 220.0]));

        niri::move_floating_window_at(&socket_path, win.id, (310.0, 220.0)).unwrap();

        let requests = server.join().unwrap();
        let _ = std::fs::remove_file(&socket_path);

        assert_eq!(requests[0], serde_json::json!("Windows"));
        assert_eq!(
            requests[1],
            serde_json::json!({
                "Action": {
                    "MoveFloatingWindow": {
                        "id": 77,
                        "x": { "SetFixed": 310.0 },
                        "y": { "SetFixed": 220.0 }
                    }
                }
            })
        );
    }
}
