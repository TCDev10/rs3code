use serde::Deserialize;
use std::io::{BufRead, BufReader, Read};

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Bootstrap {
    #[serde(default = "default_mode")]
    pub mode: String,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default = "default_host")]
    pub host: String,
    #[serde(default = "default_home")]
    pub t3_home: String,
    #[serde(default)]
    pub desktop_bootstrap_token: Option<String>,
    #[serde(default)]
    pub desktop_readiness_secret: Option<String>,
}

fn default_mode() -> String {
    "web".into()
}
fn default_port() -> u16 {
    3773
}
fn default_host() -> String {
    "127.0.0.1".into()
}
fn default_home() -> String {
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| ".".into());
    format!("{home}/.t3")
}

impl Bootstrap {
    pub fn from_env() -> Self {
        let port = std::env::var("RS3_PORT")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or_else(default_port);
        let t3_home = std::env::var("T3CODE_HOME")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(default_home);
        Self {
            mode: default_mode(),
            port,
            host: default_host(),
            t3_home,
            desktop_bootstrap_token: std::env::var("RS3_BOOTSTRAP_TOKEN").ok(),
            desktop_readiness_secret: std::env::var("RS3_DESKTOP_READINESS_SECRET")
                .ok()
                .filter(|v| !v.trim().is_empty()),
        }
    }
}

/// Reads one JSON line from the bootstrap file descriptor (stdin for fd 0).
/// The desktop shell closes its end after writing, so EOF afterwards is normal.
pub fn read_bootstrap(fd: i32) -> Result<Bootstrap, String> {
    if fd != 0 {
        return Err(format!(
            "unsupported bootstrap fd {fd}; only fd 0 is supported"
        ));
    }
    let mut reader = BufReader::new(std::io::stdin());
    let mut line = String::new();
    loop {
        let mut chunk = String::new();
        let n = reader
            .read_line(&mut chunk)
            .map_err(|e| format!("read error: {e}"))?;
        line.push_str(&chunk);
        if n == 0 || chunk.ends_with('\n') {
            break;
        }
    }
    // Drain remaining stdin in the background so a closed pipe never blocks.
    std::thread::spawn(move || {
        let mut sink = Vec::new();
        let _ = reader.read_to_end(&mut sink);
    });
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Err("empty bootstrap envelope".into());
    }
    serde_json::from_str::<Bootstrap>(trimmed).map_err(|e| format!("invalid bootstrap JSON: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_desktop_envelope() {
        let json = r#"{"mode":"desktop","noBrowser":true,"port":51234,"t3Home":"C:\\data","host":"127.0.0.1","desktopBootstrapToken":"abc","shellEnvironmentPrepared":false,"tailscaleServeEnabled":false,"tailscaleServePort":443}"#;
        let b: Bootstrap = serde_json::from_str(json).unwrap();
        assert_eq!(b.port, 51234);
        assert_eq!(b.desktop_bootstrap_token.as_deref(), Some("abc"));
        assert_eq!(b.mode, "desktop");
    }
}
