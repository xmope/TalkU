use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use defguard_wireguard_rs::key::Key;
use serde::{Deserialize, Serialize};

const API_URL: &str = "https://talku.ddns.net:8000/";

#[derive(Serialize)]
struct ClientKey<'a> {
    #[serde(rename = "clientPubKey")]
    client_pub_key: &'a str,
    #[serde(rename = "apiKey")]
    api_key: &'a str,
    #[serde(rename = "clientVersion")]
    client_version: f32,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct ServerConfig {
    #[serde(rename = "serverKey")]
    pub server_key: String,
    pub address: String,
    #[serde(rename = "allowedIps")]
    pub allowed_ips: Vec<String>,
    #[serde(rename = "remoteIp")]
    pub remote_ip: String,
    pub endpoint: String,
    #[serde(rename = "presKeepAlive")]
    pub pres_keep_alive: u16,
    pub dns: String,
    #[serde(rename = "wstunnelRemotePort")]
    pub wstunnel_remote_port: String,
    #[serde(rename = "configVersion", default)]
    pub config_version: u64,
}

pub struct Keypair {
    pub public_key: String,
    pub private_key: String,
}

impl Keypair {
    pub fn generate() -> Self {
        let private = Key::generate();
        let public = private.public_key();
        Self {
            public_key: public.to_string(),
            private_key: private.to_string(),
        }
    }
}

#[derive(Debug)]
pub struct ConfigError(pub String);

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Failed to get config from server: {}", self.0)
    }
}

impl std::error::Error for ConfigError {}

impl From<ConfigError> for String {
    fn from(e: ConfigError) -> Self {
        e.to_string()
    }
}

/// Read a regular file into a UTF-8 string, refusing symlinks on Unix so a
/// privileged daemon never follows an attacker-planted link.
pub(crate) fn read_regular_file(path: &Path) -> io::Result<String> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }

    let mut file = opts.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("refusing to read non-regular file '{}'", path.display()),
        ));
    }

    let mut contents = String::new();
    file.read_to_string(&mut contents)?;
    Ok(contents)
}

fn ensure_parent_dir(path: &Path) -> Result<(), ConfigError> {
    let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Ok(());
    };
    if parent.exists() {
        return Ok(());
    }

    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(parent)
        .map_err(|e| ConfigError(format!("failed to create '{}': {e}", parent.display())))
}

fn temp_sibling_path(path: &Path) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "talkuwg.conf".to_string());
    let tmp_name = format!("{file_name}.tmp.{pid}.{nanos}");
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(tmp_name),
        _ => PathBuf::from(tmp_name),
    }
}

/// Build a human-readable error for a non-success HTTP response.
///
/// FastAPI/Starlette wrap HTTPException payloads in `{"detail": "..."}`, so
/// when that field is a plain string we show it directly instead of dumping
/// raw JSON into the UI (e.g. the old-client-version rejection on
/// `exchange_keys/`). Rate limits (HTTP 429) get their own clear message since
/// the server's rate-limit body isn't JSON.
fn http_error_message(endpoint: &str, status: reqwest::StatusCode, body: &str) -> String {
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return format!(
            "Rate limited by the server on `{endpoint}` (HTTP 429). Please wait a moment and try again."
        );
    }
    if !body.is_empty() {
        #[derive(serde::Deserialize)]
        struct ApiError {
            detail: serde_json::Value,
        }
        if let Ok(parsed) = serde_json::from_str::<ApiError>(body) {
            if let Some(text) = parsed.detail.as_str() {
                return text.to_string();
            }
        }
        return format!("Server returned HTTP {status} on `{endpoint}`: {body}");
    }
    format!("Server returned HTTP {status} on `{endpoint}`")
}

pub async fn get_config_from_server(
    client_version: f32,
) -> Result<(ServerConfig, String), ConfigError> {
    let keypair = Keypair::generate();
    let public_key = keypair.public_key;
    let private_key = keypair.private_key;

    let client_key = ClientKey {
        client_pub_key: &public_key,
        api_key: "z~WXkukTav2^dodr5#9",
        client_version,
    };

    let client = reqwest::Client::new();
    let response = client
        .post(format!("{API_URL}exchange_keys/"))
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .json(&client_key)
        .send()
        .await
        .map_err(|e| ConfigError(e.to_string()))?;

    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        return Err(ConfigError(http_error_message(
            "exchange_keys",
            status,
            &body,
        )));
    }

    let server_config: ServerConfig = response.json().await.map_err(|e| {
        ConfigError(format!(
            "Failed to decode config from server (HTTP {status}): {e}"
        ))
    })?;

    Ok((server_config, private_key))
}

/// Query the server for the current client-config version number.
pub async fn fetch_config_version() -> Result<u64, ConfigError> {
    let client = reqwest::Client::new();
    let response = client
        .get(format!("{API_URL}config_version/"))
        .send()
        .await
        .map_err(|e| ConfigError(e.to_string()))?;

    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        return Err(ConfigError(http_error_message(
            "config_version",
            status,
            &body,
        )));
    }

    #[derive(serde::Deserialize)]
    struct VersionResponse {
        config_version: u64,
    }

    let body: VersionResponse = response
        .json()
        .await
        .map_err(|e| ConfigError(e.to_string()))?;

    Ok(body.config_version)
}

/// A complete client configuration: the server-provided settings plus the
/// generated client private key.
#[derive(Serialize, Deserialize, Debug)]
pub struct Config {
    pub server: ServerConfig,
    pub private_key: String,
}

fn format_config(config: &Config) -> String {
    let mut s = String::new();
    s.push_str("[Interface]\n");
    s.push_str(&format!("PrivateKey = {}\n", config.private_key));
    s.push_str(&format!("Address = {}\n", config.server.address));
    s.push_str(&format!("DNS = {}\n", config.server.dns));
    s.push_str("\n[Peer]\n");
    s.push_str(&format!("PublicKey = {}\n", config.server.server_key));
    s.push_str(&format!("Endpoint = {}\n", config.server.endpoint));
    s.push_str(&format!(
        "AllowedIPs = {}\n",
        config.server.allowed_ips.join(",")
    ));
    s.push_str(&format!(
        "PersistentKeepalive = {}\n",
        config.server.pres_keep_alive
    ));
    s.push_str("\n[Extra]\n");
    s.push_str(&format!("RemoteIp = {}\n", config.server.remote_ip));
    s.push_str(&format!(
        "WstunnelRemotePort = {}\n",
        config.server.wstunnel_remote_port
    ));
    s.push_str(&format!(
        "ConfigVersion = {}\n",
        config.server.config_version
    ));
    s
}

/// Atomically write the config file with mode `0600` on Unix and `O_NOFOLLOW`
/// on the temp file so an existing file is never truncated in place or followed
/// through a symlink.
fn write_config(path: &Path, config: &Config) -> Result<(), ConfigError> {
    ensure_parent_dir(path)?;
    let contents = format_config(config);
    let tmp_path = temp_sibling_path(path);

    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }

    let write_result = (|| -> io::Result<()> {
        let mut file = opts.open(&tmp_path)?;
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        drop(file);
        std::fs::rename(&tmp_path, path)?;
        Ok(())
    })();

    if let Err(e) = write_result {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(ConfigError(e.to_string()));
    }

    Ok(())
}

pub fn load_config(path: &Path) -> Result<Config, ConfigError> {
    let content = read_regular_file(path).map_err(|e| ConfigError(e.to_string()))?;
    let mut section = String::new();
    let mut kv: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for raw in content.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = line[1..line.len() - 1].to_string();
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            kv.insert(
                format!("{section}.{}", k.trim()).to_lowercase(),
                v.trim().to_string(),
            );
        }
    }

    fn need<'a>(
        kv: &'a std::collections::HashMap<String, String>,
        key: &str,
    ) -> Result<&'a str, ConfigError> {
        kv.get(key)
            .map(|s| s.as_str())
            .ok_or_else(|| ConfigError(format!("missing {key}")))
    }

    let server = ServerConfig {
        server_key: need(&kv, "peer.publickey")?.to_string(),
        address: need(&kv, "interface.address")?.to_string(),
        allowed_ips: need(&kv, "peer.allowedips")?
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        remote_ip: need(&kv, "extra.remoteip")?.to_string(),
        endpoint: need(&kv, "peer.endpoint")?.to_string(),
        pres_keep_alive: need(&kv, "peer.persistentkeepalive")?
            .parse()
            .map_err(|e| ConfigError(format!("invalid keepalive: {e}")))?,
        dns: need(&kv, "interface.dns")?.to_string(),
        wstunnel_remote_port: need(&kv, "extra.wstunnelremoteport")?.to_string(),
        config_version: kv
            .get("extra.configversion")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0),
    };
    let private_key = need(&kv, "interface.privatekey")?.to_string();

    Ok(Config {
        server,
        private_key,
    })
}

/// Load the cached config version from disk (0 when the file is missing or does
/// not carry a version).
fn cached_config_version(path: &Path) -> u64 {
    match load_config(path) {
        Ok(config) => config.server.config_version,
        Err(_) => 0,
    }
}

/// Delete the cached config file. Used when several successive connection
/// attempts failed so the next connect fetches a fresh config from the server.
pub fn delete_config_file(path: &Path) -> Result<(), ConfigError> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(ConfigError(e.to_string())),
    }
}

/// Check the server's config version against the locally cached one and, if the
/// server reports a newer version (or there is no cached config at all), re-run
/// `exchange_keys/` to fetch a fresh config and atomically overwrite the cache.
pub async fn ensure_config_up_to_date(
    path: &Path,
    client_version: f32,
) -> Result<(), ConfigError> {
    if load_config(path).is_err() {
        let remote_version = match fetch_config_version().await {
            Ok(v) => v,
            Err(_) => 0,
        };
        let (mut server, private_key) = get_config_from_server(client_version).await?;
        server.config_version = remote_version;
        let config = Config {
            server,
            private_key,
        };
        write_config(path, &config)?;
        return Ok(());
    }

    // Only refetch when the server is reachable AND reports a newer version; a
    // transient network failure leaves the cache untouched.
    let remote_version = match fetch_config_version().await {
        Ok(v) => v,
        Err(_) => return Ok(()),
    };

    if remote_version > cached_config_version(path) {
        let (mut server, private_key) = get_config_from_server(client_version).await?;
        server.config_version = remote_version;
        let config = Config {
            server,
            private_key,
        };
        write_config(path, &config)?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_config() -> Config {
        Config {
            server: ServerConfig {
                server_key: "server-pub-key".to_string(),
                address: "10.0.0.2/32".to_string(),
                allowed_ips: vec!["10.0.0.0/24".to_string(), "192.0.2.0/24".to_string()],
                remote_ip: "57.131.34.226".to_string(),
                endpoint: "127.0.0.1:51820".to_string(),
                pres_keep_alive: 25,
                dns: "1.1.1.1".to_string(),
                wstunnel_remote_port: "443".to_string(),
                config_version: 10,
            },
            private_key: "client-priv-key".to_string(),
        }
    }

    #[test]
    fn write_and_load_roundtrip() {
        let dir = std::env::temp_dir().join(format!(
            "talku-config-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("talkuwg.conf");

        write_config(&path, &sample_config()).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let loaded = load_config(&path).unwrap();
        assert_eq!(loaded.private_key, "client-priv-key");
        assert_eq!(loaded.server.server_key, "server-pub-key");
        assert_eq!(loaded.server.allowed_ips, vec!["10.0.0.0/24", "192.0.2.0/24"]);
        assert_eq!(loaded.server.config_version, 10);

        delete_config_file(&path).unwrap();
        // Deleting a missing file is idempotent.
        delete_config_file(&path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn load_rejects_symlink() {
        let dir = std::env::temp_dir().join(format!(
            "talku-config-symlink-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let real_path = dir.join("real.conf");
        let link_path = dir.join("talkuwg.conf");

        write_config(&real_path, &sample_config()).unwrap();
        std::os::unix::fs::symlink(&real_path, &link_path).unwrap();

        assert!(load_config(&link_path).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
