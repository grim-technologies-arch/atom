//! Talking to `atom serve`: pairing (X25519 + a shared code, as `atom pair`
//! does) and encrypted requests (ChaCha20-Poly1305, with a key made from the
//! secret, peer, path, time and nonce of each one). `src/cluster.rs` in the
//! repository root is the other end.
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

/// The key of one request or answer: `id` holds the peer, path, time and nonce.
fn message_key(secret: &[u8], label: &[u8], id: &[&[u8]; 4]) -> Res<aead::LessSafeKey> {
    let key = mac(secret, &[label, id[0], id[1], id[2], id[3]]);
    aead::UnboundKey::new(&aead::CHACHA20_POLY1305, &key).map(aead::LessSafeKey::new).map_err(|_| "bad key".into())
}

/// A random nonce, then the encrypted data and its tag. `aad` is checked, not sent.
fn seal(secret: &[u8], label: &[u8], id: &[&[u8]; 4], aad: &str, data: &[u8]) -> Res<Vec<u8>> {
    let nonce: [u8; aead::NONCE_LEN] = random()?;
    let mut body = data.to_vec();
    let key = message_key(secret, label, id)?;
    key.seal_in_place_append_tag(aead::Nonce::assume_unique_for_key(nonce), aead::Aad::from(aad), &mut body).map_err(|_| "encryption failed")?;
    Ok([&nonce[..], &body].concat())
}

/// None: not from someone who has the secret, or not the answer to this request.
fn open(secret: &[u8], label: &[u8], id: &[&[u8]; 4], aad: &str, sealed: &[u8]) -> Option<Vec<u8>> {
    let (nonce, body) = sealed.split_at_checked(aead::NONCE_LEN)?;
    let mut body = body.to_vec();
    let key = message_key(secret, label, id).ok()?;
    let n = key.open_in_place(aead::Nonce::try_assume_unique_for_key(nonce).ok()?, aead::Aad::from(aad), &mut body).ok()?.len();
    body.truncate(n);
    Some(body)
}

fn random<const N: usize>() -> Res<[u8; N]> {
    let mut b = [0u8; N];
    SystemRandom::new().fill(&mut b).map_err(|_| "no randomness")?;
    Ok(b)
}

const REQUEST: &[u8] = b"atom request";
const ANSWER: &[u8] = b"atom answer";
/// Characters in a pairing code.
const CODE_LEN: usize = 16;

/// What an unencrypted answer means. Anyone on the network could have written it,
/// so its own words are never shown.
fn refusal(status: u16, body: &[u8]) -> String {
    let v: Value = serde_json::from_slice(body).unwrap_or_default();
    match v["error"].as_str().unwrap_or("") {
        "unsigned request" => "that computer runs an older atom without encryption: update it with `atom update`".into(),
        "unknown peer; pair first" | "wrong key; pair again" => "this device isn't paired with that computer any more: remove it and pair again".into(),
        e if e.contains("too old") => "the clocks of this device and the computer differ by more than a minute".into(),
        "replayed request" => "the computer got the same request twice; try again".into(),
        _ => format!("no valid answer from the computer (HTTP {status})"),
    }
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
        let time = now_ms().to_string();
        let nonce = hex(&random::<16>()?);
        let id = [self.peer.as_bytes(), path.as_bytes(), time.as_bytes(), nonce.as_bytes()];
        let body = seal(&self.secret, REQUEST, &id, "", body.to_string().as_bytes())?;
        let r = http()
            .post(&format!("{}{path}", self.url))
            .header("x-atom-peer", &self.peer)
            .header("x-atom-time", &time)
            .header("x-atom-nonce", &nonce)
            .header("content-type", "application/octet-stream")
            .send(&body[..])
            .map_err(|e| friendly(&e.to_string()))?;
        let code = r.status().as_u16();
        let answer = r.into_body().into_with_config().limit(16 << 20).read_to_vec().map_err(|e| e.to_string())?;
        let Some(plain) = open(&self.secret, ANSWER, &id, &code.to_string(), &answer) else {
            return Err(refusal(code, &answer));
        };
        let v: Value = serde_json::from_slice(&plain).map_err(|e| format!("bad answer from the computer: {e}"))?;
        match code {
            200 => Ok(v),
            404 => Err("that computer runs an older atom: update it with `atom update`".into()),
            _ => Err(v["error"].as_str().unwrap_or("request failed").to_string()),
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
    if code.len() == 8 {
        return Err("that code comes from an older atom: run `atom update` on the computer, then `atom serve` again".into());
    }
    if code.len() != CODE_LEN {
        return Err(format!("a pairing code has {CODE_LEN} characters; copy the one `atom serve` shows"));
    }
    let rng = SystemRandom::new();
    let k = agreement::EphemeralPrivateKey::generate(&agreement::X25519, &rng).map_err(|_| "key generation failed")?;
    let ours = k.compute_public_key().map_err(|_| "key generation failed")?.as_ref().to_vec();
    let body = json!({"v": 2, "name": me, "key": hex(&ours), "proof": hex(&mac(code.as_bytes(), &[b"client 2", me.as_bytes(), &ours]))});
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
    let want = mac(code.as_bytes(), &[b"server 2", name.as_bytes(), &ours, &theirs]);
    if want.len() != proof.len() || want.iter().zip(&proof).fold(0u8, |d, (a, b)| d | (a ^ b)) != 0 {
        return Err("the computer couldn't prove it has the code; not pairing".into());
    }
    let secret = agreement::agree_ephemeral(k, &agreement::UnparsedPublicKey::new(&agreement::X25519, &theirs), |shared| {
        mac(code.as_bytes(), &[b"atom pair 2", shared, &ours, &theirs])
    })
    .map_err(|_| "key exchange failed")?;
    Ok((name, Conn { url, peer: me.to_string(), secret }))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn addresses() {
        assert_eq!(normalize("100.1.2.3"), "http://100.1.2.3:7477");
        assert_eq!(normalize("box:9000"), "http://box:9000");
        assert_eq!(normalize("http://x:1/"), "http://x:1");
    }

    #[test]
    fn sealed_messages_open_only_as_sent() {
        let id: [&[u8]; 4] = [b"me", b"/app/info", b"1", b"n"];
        let m = seal(b"secret", ANSWER, &id, "200", b"hello").unwrap();
        assert_eq!(open(b"secret", ANSWER, &id, "200", &m).unwrap(), b"hello");
        assert!(open(b"secret", ANSWER, &id, "400", &m).is_none() && open(b"guess", ANSWER, &id, "200", &m).is_none() && open(b"secret", REQUEST, &id, "200", &m).is_none());
        assert!(open(b"secret", ANSWER, &id, "200", b"{}").is_none());
    }

    #[test]
    fn unencrypted_answers_are_never_shown_or_used() {
        assert!(!refusal(200, br#"{"error":"visit evil.example"}"#).contains("evil"));
        assert!(refusal(401, br#"{"error":"unsigned request"}"#).contains("atom update"));
        assert!(pair("127.0.0.1:1", "k7mq2xhp", "me").unwrap_err().contains("older atom"));
        assert!(pair("127.0.0.1:1", "abc", "me").unwrap_err().contains("16 characters"));
    }

    /// Against a real server: `ATOM_BIN=<path to atom> cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn talks_to_atom_serve() {
        use std::io::{BufRead, BufReader};
        let mut c = std::process::Command::new(std::env::var("ATOM_BIN").unwrap())
            .args(["serve", "--local"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(c.stdout.take().unwrap()).read_line(&mut line).unwrap();
        let v: Value = serde_json::from_str(&line).unwrap();
        let conn = Conn { url: v["url"].as_str().unwrap().into(), peer: v["peer"].as_str().unwrap().into(), secret: unhex(v["secret"].as_str().unwrap()).unwrap() };
        let info = conn.call("/app/info", &json!({}));
        let wrong = Conn { secret: vec![1; 32], ..conn.clone() }.call("/app/info", &json!({}));
        let nowhere = conn.call("/nowhere", &json!({}));
        let _ = c.kill();
        assert_eq!(info.unwrap()["name"], v["name"]);
        assert!(wrong.unwrap_err().contains("isn't paired"));
        assert!(nowhere.unwrap_err().contains("older atom"));
    }
}
