//! Paired computers, kept in the app's data folder.
use crate::client::{Conn, unhex};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Mutex;

static DIR: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Android hands us its internal data path at start; elsewhere it's derived.
pub fn set_dir(p: PathBuf) {
    *DIR.lock().unwrap() = Some(p);
}

pub fn dir() -> PathBuf {
    if let Some(d) = DIR.lock().unwrap().clone() {
        return d;
    }
    let env = |v: &str| std::env::var_os(v).filter(|x| !x.is_empty()).map(PathBuf::from);
    let base = if cfg!(windows) {
        env("APPDATA").unwrap_or_else(|| PathBuf::from("."))
    } else if cfg!(any(target_os = "macos", target_os = "ios")) {
        env("HOME").map(|h| h.join("Library/Application Support")).unwrap_or_else(|| PathBuf::from("."))
    } else {
        env("XDG_CONFIG_HOME").or_else(|| env("HOME").map(|h| h.join(".config"))).unwrap_or_else(|| PathBuf::from("."))
    };
    base.join("atom-app")
}

#[derive(Clone, Debug)]
pub struct Computer {
    pub name: String,
    pub conn: Conn,
}

fn file() -> PathBuf {
    dir().join("computers.json")
}

pub fn load() -> Vec<Computer> {
    let v: Value = std::fs::read_to_string(file()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    v["computers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| {
            Some(Computer {
                name: c["name"].as_str()?.into(),
                conn: Conn { url: c["url"].as_str()?.into(), peer: c["peer"].as_str()?.into(), secret: unhex(c["secret"].as_str()?)? },
            })
        })
        .collect()
}

pub fn save(list: &[Computer]) -> Result<(), String> {
    let v = json!({"computers": list.iter().map(|c| json!({
        "name": c.name, "url": c.conn.url, "peer": c.conn.peer,
        "secret": c.conn.secret.iter().map(|b| format!("{b:02x}")).collect::<String>(),
    })).collect::<Vec<_>>()});
    let d = dir();
    std::fs::create_dir_all(&d).map_err(|e| e.to_string())?;
    let tmp = d.join("computers.json.tmp");
    write_private(&tmp, v.to_string().as_bytes()).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, file()).map_err(|e| e.to_string())
}

/// Writes a new file only the user can read, from its first byte on.
fn write_private(path: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
    // One left by a crash may have other permissions.
    let _ = std::fs::remove_file(path);
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    std::io::Write::write_all(&mut o.open(path)?, data)
}

fn settings_file() -> PathBuf {
    dir().join("settings.json")
}

/// App settings (text size, defaults); an empty object when there are none yet.
pub fn settings() -> Value {
    std::fs::read_to_string(settings_file()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_else(|| json!({}))
}

pub fn save_settings(v: &Value) {
    let d = dir();
    let _ = std::fs::create_dir_all(&d);
    let tmp = d.join("settings.json.tmp");
    if std::fs::write(&tmp, v.to_string()).is_ok() {
        let _ = std::fs::rename(&tmp, settings_file());
    }
}

/// A stable name this device pairs under, e.g. "pixel-3f2a".
pub fn device_name() -> String {
    let f = dir().join("device");
    if let Ok(n) = std::fs::read_to_string(&f) {
        if !n.trim().is_empty() {
            return n.trim().into();
        }
    }
    let base = if cfg!(target_os = "android") {
        "android".to_string()
    } else if cfg!(target_os = "ios") {
        "iphone".to_string()
    } else {
        std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME")).unwrap_or_else(|_| "desktop".into()).to_lowercase()
    };
    let mut b = [0u8; 2];
    let _ = ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut b);
    let n = format!("{base}-app-{:02x}{:02x}", b[0], b[1]);
    let _ = std::fs::create_dir_all(dir());
    let _ = std::fs::write(&f, &n);
    n
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn secrets_are_private_even_over_a_stale_file() {
        let f = std::env::temp_dir().join(format!("atom-app-private-{}", std::process::id()));
        std::fs::write(&f, "old").unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_private(&f, b"new").unwrap();
        assert_eq!(std::fs::metadata(&f).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::read(&f).unwrap(), b"new");
        let _ = std::fs::remove_file(&f);
    }
}
