//! Talking to `atom serve`: pairing (X25519 + a shared code, as `atom pair`
//! does) and signed, encrypted requests (HMAC-SHA256 over peer, path, time, nonce, body;
//! ChaCha20-Poly1305). src/cluster.rs has the same code for the other side.
use ring::rand::{SecureRandom, SystemRandom};
use ring::{aead, agreement, hmac};
use serde_json::{Value, json};
use std::time::Duration;

pub type Res<T> = Result<T, String>;

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn unhex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect()
}

fn mac(key: &[u8], parts: &[&[u8]]) -> Vec<u8> {
    let k = hmac::Key::new(hmac::HMAC_SHA256, key);
    let mut c = hmac::Context::with_key(&k);
    for p in parts {
        c.update(p);
        c.update(b"\n");
    }
    c.sign().as_ref().to_vec()
}

/// ChaCha20-Poly1305 with a key used for one message only, so the nonce can be zero.
fn cipher(key: &[u8]) -> Option<(aead::LessSafeKey, aead::Nonce)> {
    let k = aead::UnboundKey::new(&aead::CHACHA20_POLY1305, key).ok()?;
    Some((aead::LessSafeKey::new(k), aead::Nonce::assume_unique_for_key([0; 12])))
}

/// `about` isn't secret, but `open` fails when it differs.
fn seal(key: &[u8], about: &str, mut data: Vec<u8>) -> Option<Vec<u8>> {
    let (k, n) = cipher(key)?;
    k.seal_in_place_append_tag(n, aead::Aad::from(about.as_bytes()), &mut data).ok()?;
    Some(data)
}

fn open(key: &[u8], about: &str, mut data: Vec<u8>) -> Option<Vec<u8>> {
    let (k, n) = cipher(key)?;
    let len = k.open_in_place(n, aead::Aad::from(about.as_bytes()), &mut data).ok()?.len();
    data.truncate(len);
    Some(data)
}

/// The key of one request's body: `nonce` is random and never accepted twice.
fn request_key(secret: &[u8], time: &str, nonce: &str) -> Vec<u8> {
    mac(secret, &[b"atom request", time.as_bytes(), nonce.as_bytes()])
}

/// The key of the answer to the request signed `sig`, so an answer fits no other request.
fn reply_key(secret: &[u8], sig: &str) -> Vec<u8> {
    mac(secret, &[b"atom reply", sig.as_bytes()])
}

fn agent(read: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_connect(Some(Duration::from_secs(8)))
        .timeout_per_read(Some(read))
        .build()
        .into()
}

fn http() -> &'static ureq::Agent {
    static A: std::sync::OnceLock<ureq::Agent> = std::sync::OnceLock::new();
    // Long polls wait up to 25 s on the server.
    A.get_or_init(|| agent(Duration::from_secs(40)))
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// A computer this device may use.
#[derive(Clone, Debug, PartialEq)]
pub struct Conn {
    pub url: String,
    pub peer: String,
    pub secret: Vec<u8>,
}

impl Conn {
    pub fn call(&self, path: &str, body: &Value) -> Res<Value> {
        let body = body.to_string();
        let time = now_ms().to_string();
        let mut n = [0u8; 16];
        let _ = SystemRandom::new().fill(&mut n);
        let nonce = hex(&n);
        // The atom on this computer may be an older one, and loopback has no listeners.
        let clear = self.peer == "local-app" && self.url.starts_with("http://127.0.0.1:");
        let body = if clear {
            body.into_bytes()
        } else {
            seal(&request_key(&self.secret, &time, &nonce), path, body.into_bytes()).ok_or("encryption failed")?
        };
        let sig = hex(&mac(&self.secret, &[self.peer.as_bytes(), path.as_bytes(), time.as_bytes(), nonce.as_bytes(), &body]));
        let mut r = http()
            .post(&format!("{}{path}", self.url))
            .header("x-atom-peer", &self.peer)
            .header("x-atom-time", &time)
            .header("x-atom-nonce", &nonce)
            .header("x-atom-enc", if clear { "0" } else { "1" })
            .header("x-atom-sig", &sig)
            .header("content-type", "application/json")
            .send(&body[..])
            .map_err(|e| friendly(&e.to_string()))?;
        let code = r.status().as_u16();
        let data = r.body_mut().with_config().limit(64 << 20).read_to_vec().map_err(|e| e.to_string())?;
        let sealed = if clear { None } else { open(&reply_key(&self.secret, &sig), &code.to_string(), data.clone()) };
        // In the clear come only refusals from before the computer knew who asked, and
        // whatever someone in between makes up.
        let trusted = clear || sealed.is_some();
        let v: Value = serde_json::from_slice(&sealed.unwrap_or(data)).unwrap_or_default();
        if code == 200 && trusted {
            Ok(v)
        } else if code == 200 {
            Err("that computer's answer isn't encrypted: update atom there with `atom update`".into())
        } else {
            let e = v["error"].as_str().unwrap_or("request failed").to_string();
            Err(match (code, e.as_str()) {
                (401, "unknown peer; pair first") => "this device isn't paired with that computer any more: remove it and pair again".into(),
                (401, x) if x.contains("too old") => "the clocks of this device and the computer differ by more than a minute".into(),
                (404, _) => "that computer runs an older atom: update it with `atom update`".into(),
                _ => e,
            })
        }
    }
}

fn friendly(e: &str) -> String {
    if e.contains("Connection refused") || e.contains("os error 111") || e.contains("10061") {
        "can't reach atom there: is `atom serve` running?".into()
    } else if e.contains("timed out") || e.contains("Timeout") {
        "the computer didn't answer (offline, or not on the same network/Tailscale?)".into()
    } else {
        e.to_string()
    }
}

/// `http://host:7477` from what a person types: an IP, a name, host:port, or a URL.
pub fn normalize(addr: &str) -> String {
    let a = addr.trim().trim_end_matches('/');
    if a.starts_with("http://") || a.starts_with("https://") {
        a.into()
    } else if a.contains(':') && !a.starts_with('[') && a.matches(':').count() == 1 {
        format!("http://{a}")
    } else {
        format!("http://{a}:7477")
    }
}

/// Pair with a computer running `atom serve`, using the code it printed.
/// Returns the computer's name and the connection.
pub fn pair(addr: &str, code: &str, me: &str) -> Res<(String, Conn)> {
    let url = normalize(addr);
    // Codes are lowercase; phone keyboards like to capitalise and space them.
    let code = &code.trim().to_lowercase().replace([' ', '-'], "");
    let rng = SystemRandom::new();
    let k = agreement::EphemeralPrivateKey::generate(&agreement::X25519, &rng).map_err(|_| "key generation failed")?;
    let ours = k.compute_public_key().map_err(|_| "key generation failed")?.as_ref().to_vec();
    let body = json!({"name": me, "key": hex(&ours), "proof": hex(&mac(code.as_bytes(), &[b"client", me.as_bytes(), &ours]))});
    let r = agent(Duration::from_secs(15))
        .post(&format!("{url}/pair"))
        .header("content-type", "application/json")
        .send(&body.to_string())
        .map_err(|e| friendly(&e.to_string()))?;
    let ok = r.status().as_u16() == 200;
    let v: Value = serde_json::from_str(&r.into_body().read_to_string().map_err(|e| e.to_string())?).unwrap_or_default();
    if !ok {
        return Err(v["error"].as_str().unwrap_or("pairing refused").to_string());
    }
    let name = v["name"].as_str().unwrap_or("computer").to_string();
    let theirs = unhex(v["key"].as_str().unwrap_or("")).ok_or("bad answer from the computer")?;
    let proof = unhex(v["proof"].as_str().unwrap_or("")).ok_or("bad answer from the computer")?;
    let want = mac(code.as_bytes(), &[b"server", name.as_bytes(), &theirs]);
    if want.len() != proof.len() || want.iter().zip(&proof).fold(0u8, |d, (a, b)| d | (a ^ b)) != 0 {
        return Err("the computer couldn't prove it has the code; not pairing".into());
    }
    let secret = agreement::agree_ephemeral(k, &agreement::UnparsedPublicKey::new(&agreement::X25519, &theirs), |shared| {
        mac(code.as_bytes(), &[b"atom pair", shared, &ours, &theirs])
    })
    .map_err(|_| "key exchange failed")?;
    Ok((name, Conn { url, peer: me.to_string(), secret }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The app and atom each have this code; both must make the same bytes.
    #[test]
    fn sealed_as_on_the_other_side() {
        let secret = [7u8; 32];
        let sealed = seal(&request_key(&secret, "1", "ab"), "/info", b"{}".to_vec()).unwrap();
        assert_eq!(hex(&sealed), "fd38172c0b94e11451cd3bb8763afe714155");
        let sealed = seal(&reply_key(&secret, "cd"), "200", b"{}".to_vec()).unwrap();
        assert_eq!(hex(&sealed), "3866d59622c7faf56948f73674cd6b2bc502");
        assert_eq!(open(&reply_key(&secret, "cd"), "200", sealed.clone()).unwrap(), b"{}");
        assert!(open(&reply_key(&secret, "cd"), "400", sealed.clone()).is_none());
        assert!(open(&reply_key(&secret, "ce"), "200", sealed).is_none());
    }

    #[test]
    fn addresses() {
        assert_eq!(normalize("100.1.2.3"), "http://100.1.2.3:7477");
        assert_eq!(normalize("box:9000"), "http://box:9000");
        assert_eq!(normalize("http://x:1/"), "http://x:1");
    }
}
