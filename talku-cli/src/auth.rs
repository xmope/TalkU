use std::collections::HashMap;
use std::sync::OnceLock;

use interprocess::local_socket::PeerCreds;
use tokio::sync::Mutex;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

const POLKIT_ACTION_ID: &str = "com.p0wer.talku.manage";
const POLKIT_FLAG_ALLOW_USER_INTERACTION: u32 = 1;

static SYSTEM_BUS: OnceLock<Mutex<Option<zbus::Connection>>> = OnceLock::new();

/// Authorize a connecting Unix-socket peer using kernel-enforced `SO_PEERCRED`.
///
/// Order of checks:
/// 1. `root` is always allowed.
/// 2. When the daemon itself runs unprivileged (development `TALKU_SOCKET`),
///    allow the same effective UID.
/// 3. Ask Polkit (`com.p0wer.talku.manage`). An explicit Polkit denial **fails
///    closed** — we never bypass a configured policy.
/// 4. Only if `polkitd` itself is unavailable (`ServiceUnknown` /
///    `NameHasNoOwner`), fall back to checking `systemd-logind` for an active
///    local user session belonging to the peer UID.
pub async fn authorize_peer(creds: Option<PeerCreds>) -> Result<(), String> {
    let creds = creds.ok_or_else(|| "permission denied: could not read peer credentials".to_string())?;
    let uid = creds
        .euid()
        .ok_or_else(|| "permission denied: could not read peer uid".to_string())?;
    let pid = creds
        .pid()
        .ok_or_else(|| "permission denied: could not read peer pid".to_string())?;

    if uid == 0 {
        return Ok(());
    }

    let daemon_euid = unsafe { libc::geteuid() };
    if daemon_euid != 0 && uid == daemon_euid {
        return Ok(());
    }

    let conn = system_bus_connection().await?;
    let start_time = read_proc_start_time(pid as u32).unwrap_or(0);

    match check_polkit(&conn, pid as u32, start_time, uid).await {
        Ok(true) => Ok(()),
        Ok(false) => Err(format!(
            "permission denied by Polkit ({POLKIT_ACTION_ID}): TalkU requires an active local \
             desktop session and /usr/share/polkit-1/actions/{POLKIT_ACTION_ID}.policy"
        )),
        Err(e) if is_polkit_unavailable(&e) => {
            crate::log(&format!(
                "auth: Polkit unavailable ({e}); falling back to systemd-logind session check"
            ));
            check_logind_active_session(&conn, uid).await
        }
        Err(e) => {
            clear_cached_system_bus().await;
            Err(format!("authorization check failed: {e}"))
        }
    }
}

async fn system_bus_connection() -> Result<zbus::Connection, String> {
    let slot = SYSTEM_BUS.get_or_init(|| Mutex::new(None));
    let mut guard = slot.lock().await;
    if let Some(conn) = guard.as_ref() {
        return Ok(conn.clone());
    }
    let conn = zbus::Connection::system()
        .await
        .map_err(|e| format!("failed to connect to system D-Bus for authorization: {e}"))?;
    *guard = Some(conn.clone());
    Ok(conn)
}

async fn clear_cached_system_bus() {
    if let Some(slot) = SYSTEM_BUS.get() {
        let mut guard = slot.lock().await;
        *guard = None;
    }
}

async fn check_polkit(
    conn: &zbus::Connection,
    pid: u32,
    start_time: u64,
    uid: u32,
) -> zbus::Result<bool> {
    let mut subject_details: HashMap<&str, Value<'_>> = HashMap::new();
    subject_details.insert("pid", Value::U32(pid));
    subject_details.insert("start-time", Value::U64(start_time));
    subject_details.insert("uid", Value::I32(uid as i32));

    let subject = ("unix-process", subject_details);
    let details: HashMap<&str, &str> = HashMap::new();

    let reply = conn
        .call_method(
            Some("org.freedesktop.PolicyKit1"),
            "/org/freedesktop/PolicyKit1/Authority",
            Some("org.freedesktop.PolicyKit1.Authority"),
            "CheckAuthorization",
            &(
                subject,
                POLKIT_ACTION_ID,
                details,
                POLKIT_FLAG_ALLOW_USER_INTERACTION,
                "",
            ),
        )
        .await?;

    let (is_authorized, _is_challenge, _details): (bool, bool, HashMap<String, String>) =
        reply.body().deserialize()?;
    Ok(is_authorized)
}

fn is_polkit_unavailable(err: &zbus::Error) -> bool {
    match err {
        zbus::Error::MethodError(name, _, _) => {
            is_polkit_unavailable_error_name(name.as_str())
        }
        _ => false,
    }
}

fn is_polkit_unavailable_error_name(name: &str) -> bool {
    matches!(
        name,
        "org.freedesktop.DBus.Error.ServiceUnknown" | "org.freedesktop.DBus.Error.NameHasNoOwner"
    )
}

async fn check_logind_active_session(conn: &zbus::Connection, uid: u32) -> Result<(), String> {
    let reply = conn
        .call_method(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1",
            Some("org.freedesktop.login1.Manager"),
            "ListSessions",
            &(),
        )
        .await
        .map_err(|e| format!("failed to query systemd-logind sessions: {e}"))?;

    let sessions: Vec<(String, u32, String, String, OwnedObjectPath)> = reply
        .body()
        .deserialize()
        .map_err(|e| format!("failed to decode systemd-logind sessions: {e}"))?;

    for (_id, session_uid, _user, _seat, path) in sessions {
        if session_uid != uid {
            continue;
        }
        let Ok(props_reply) = conn
            .call_method(
                Some("org.freedesktop.login1"),
                path.as_ref(),
                Some("org.freedesktop.DBus.Properties"),
                "GetAll",
                &("org.freedesktop.login1.Session",),
            )
            .await
        else {
            continue;
        };

        let Ok(props): Result<HashMap<String, OwnedValue>, _> = props_reply.body().deserialize()
        else {
            continue;
        };

        let active = props
            .get("Active")
            .and_then(|v| bool::try_from(v).ok())
            .unwrap_or(false);
        let remote = props
            .get("Remote")
            .and_then(|v| bool::try_from(v).ok())
            .unwrap_or(true);
        let class = props
            .get("Class")
            .and_then(|v| <&str>::try_from(v).ok())
            .unwrap_or("");

        if is_allowed_logind_session(active, remote, class) {
            return Ok(());
        }
    }

    Err("permission denied: TalkU requires an active local desktop session".to_string())
}

fn is_allowed_logind_session(active: bool, remote: bool, class: &str) -> bool {
    active && !remote && matches!(class, "user" | "user-early" | "user-incomplete")
}

fn read_proc_start_time(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parse_proc_stat_start_time(&stat)
}

fn parse_proc_stat_start_time(stat: &str) -> Option<u64> {
    let after_comm = stat.rsplit_once(')')?.1;
    // Field 22 (1-indexed) in /proc/<pid>/stat is starttime; after `comm)`
    // fields start at field 3 (state), so index 19 is field 22.
    after_comm.split_whitespace().nth(19)?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proc_stat_start_time_with_spaces_and_parens() {
        let stat = "1234 (my (weird) proc) S 1 1234 1234 0 -1 4194304 100 0 0 0 10 20 0 0 20 0 4 0 7200007 18382848 1000";
        assert_eq!(parse_proc_stat_start_time(stat), Some(7200007));
        assert_eq!(parse_proc_stat_start_time("invalid"), None);
    }

    #[test]
    fn classifies_polkit_unavailable_error_names() {
        assert!(is_polkit_unavailable_error_name(
            "org.freedesktop.DBus.Error.ServiceUnknown"
        ));
        assert!(is_polkit_unavailable_error_name(
            "org.freedesktop.DBus.Error.NameHasNoOwner"
        ));
        assert!(!is_polkit_unavailable_error_name(
            "org.freedesktop.DBus.Error.AccessDenied"
        ));
        assert!(!is_polkit_unavailable_error_name(
            "org.freedesktop.PolicyKit1.Error.NotAuthorized"
        ));
    }

    #[test]
    fn logind_session_policy_requires_active_local_user() {
        assert!(is_allowed_logind_session(true, false, "user"));
        assert!(is_allowed_logind_session(true, false, "user-early"));
        assert!(is_allowed_logind_session(true, false, "user-incomplete"));

        // Inactive, remote (SSH), or non-user sessions (greeter/manager) must be denied.
        assert!(!is_allowed_logind_session(false, false, "user"));
        assert!(!is_allowed_logind_session(true, true, "user"));
        assert!(!is_allowed_logind_session(true, false, "greeter"));
        assert!(!is_allowed_logind_session(true, false, "manager"));
    }
}
