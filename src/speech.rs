//! Speech to text: records the microphone with a program the system has, and has a
//! transcription service turn it into words. Audio stays in memory and is dropped afterwards.
use crate::Res;
use crate::config::{Auth, chatgpt_token, url_host};
use crate::providers::Provider;
use serde_json::Value;
use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Mono samples of 16 bits, which is what speech models work with.
const RATE: u32 = 16_000;
const BYTES_PER_SECOND: usize = RATE as usize * 2;
/// The longest recording. Services take files of up to 25 MB; this is under 10.
const LONGEST: usize = 300 * BYTES_PER_SECOND;
/// Less than this is a slip of the finger.
const SHORTEST: usize = BYTES_PER_SECOND / 3;
/// The loudest sample of a microphone that is muted or not there.
const SILENCE: u32 = 60;

/// Programs that record, each writing raw samples to its output.
const RECORDERS: &[(&str, &[&str])] = if cfg!(target_os = "macos") {
    &[
        ("rec", &["-q", "-t", "raw", "-b", "16", "-e", "signed-integer", "-r", "16000", "-c", "1", "-"]),
        ("ffmpeg", &["-loglevel", "error", "-f", "avfoundation", "-i", ":default", "-f", "s16le", "-ar", "16000", "-ac", "1", "-"]),
    ]
} else {
    &[
        ("parecord", &["--raw", "--format=s16le", "--rate=16000", "--channels=1", "--latency-msec=50"]),
        ("arecord", &["-q", "-t", "raw", "-f", "S16_LE", "-r", "16000", "-c", "1"]),
        ("pw-record", &["--raw", "--format=s16", "--rate=16000", "--channels=1", "-"]),
        ("ffmpeg", &["-loglevel", "error", "-f", "alsa", "-i", "default", "-f", "s16le", "-ar", "16000", "-ac", "1", "-"]),
    ]
};

/// A recording in progress. Dropping it turns the microphone off.
pub struct Recording {
    child: Child,
    samples: Arc<Mutex<Vec<u8>>>,
    /// The loudest sample of the last moment, and of the whole recording.
    level: Arc<AtomicU32>,
    peak: Arc<AtomicU32>,
    ended: Arc<AtomicBool>,
    pub started: Instant,
}

impl Recording {
    pub fn start() -> Res<Self> {
        if cfg!(any(windows, target_os = "android")) {
            return Err("speech to text doesn't work on this system yet".into());
        }
        let Some((program, args)) = RECORDERS.iter().find(|(p, _)| crate::tools::on_path(p)) else {
            let what = if cfg!(target_os = "macos") { "sox or ffmpeg" } else { "pulseaudio-utils or alsa-utils" };
            return Err(format!("no program to record with; install {what}"));
        };
        let mut cmd = Command::new(program);
        cmd.args(*args);
        Self::from(cmd).map_err(|e| format!("{program}: {e}"))
    }

    fn from(mut cmd: Command) -> Res<Self> {
        cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = cmd.spawn().map_err(|e| e.to_string())?;
        let mut out = child.stdout.take().ok_or("no output")?;
        let (samples, level, peak, ended) = (Arc::<Mutex<Vec<u8>>>::default(), Arc::<AtomicU32>::default(), Arc::<AtomicU32>::default(), Arc::<AtomicBool>::default());
        let (s, l, p, e) = (samples.clone(), level.clone(), peak.clone(), ended.clone());
        thread::spawn(move || {
            let mut buf = [0; BYTES_PER_SECOND / 20];
            while let Ok(n @ 1..) = out.read(&mut buf) {
                let mut all = s.lock().unwrap_or_else(|e| e.into_inner());
                // Reads can end between the two bytes of a sample.
                let from = all.len() & !1;
                all.extend_from_slice(&buf[..n]);
                let loudest = all[from..].chunks_exact(2).map(|b| u32::from(i16::from_le_bytes([b[0], b[1]]).unsigned_abs())).max().unwrap_or(0);
                l.store(loudest, Relaxed);
                p.fetch_max(loudest, Relaxed);
                if all.len() >= LONGEST {
                    break;
                }
            }
            e.store(true, Relaxed);
        });
        Ok(Self { child, samples, level, peak, ended, started: Instant::now() })
    }

    /// How loud it is now, from 0 to 1, on the ear's scale.
    pub fn level(&self) -> f64 {
        let db = 20.0 * (f64::from(self.level.load(Relaxed).max(1)) / 32768.0).log10();
        ((db + 50.0) / 45.0).clamp(0.0, 1.0)
    }

    /// The recorder stopped by itself: it failed, or the recording is as long as it may get.
    pub fn ended(&self) -> bool {
        self.ended.load(Relaxed)
    }

    /// Turns the microphone off and returns the recording as a WAV file.
    pub fn finish(mut self) -> Res<Vec<u8>> {
        let failed = self.ended();
        let _ = self.child.kill();
        let _ = self.child.wait();
        let samples = std::mem::take(&mut *self.samples.lock().unwrap_or_else(|e| e.into_inner()));
        if samples.len() < SHORTEST {
            let mut why = String::new();
            if let Some(err) = self.child.stderr.take().filter(|_| failed) {
                let _ = err.take(2000).read_to_string(&mut why);
            }
            return Err(match why.trim().lines().last() {
                Some(line) => format!("the microphone didn't work: {line}"),
                None if failed => "the microphone didn't work".into(),
                None => "too short; speak, then press ctrl+t again".into(),
            });
        }
        if self.peak.load(Relaxed) < SILENCE {
            return Err("heard only silence; is the microphone muted, or another one selected?".into());
        }
        Ok(wav(&samples))
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn wav(samples: &[u8]) -> Vec<u8> {
    let samples = &samples[..samples.len() & !1];
    let size = samples.len() as u32;
    let mut out = Vec::with_capacity(44 + samples.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + size).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
    out.extend_from_slice(&RATE.to_le_bytes());
    out.extend_from_slice(&(BYTES_PER_SECOND as u32).to_le_bytes());
    out.extend_from_slice(b"\x02\0\x10\0data");
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(samples);
    out
}

/// Who turns speech into text.
#[derive(Debug, PartialEq)]
pub struct Service {
    url: String,
    /// None on ChatGPT, which picks its own.
    model: Option<String>,
    /// Empty for a server without one.
    key: String,
}

/// Providers with a transcription service, by host, and the model to use there.
const SERVICES: [(&str, &str); 3] =
    [("api.groq.com", "whisper-large-v3-turbo"), ("api.openai.com", "gpt-4o-mini-transcribe"), ("api.mistral.ai", "voxtral-mini-latest")];

/// The service set with `stt_url`, else the first provider the user has that offers one.
pub fn service(raw: &Value, providers: &[Provider]) -> Res<Service> {
    let text = |key: &str| raw[key].as_str().map(str::trim).filter(|s| !s.is_empty()).map(String::from);
    let model = text("stt_model");
    if let Some(url) = text("stt_url") {
        let key = text("stt_key").unwrap_or_default();
        let key = match key.strip_prefix('$') {
            Some(var) => std::env::var(var).map_err(|_| format!("stt_key: ${var} isn't set"))?,
            None => key,
        };
        return Ok(Service { url: endpoint(&url), model: Some(model.unwrap_or_else(|| "whisper-1".into())), key });
    }
    for (host, default) in SERVICES {
        if let Some(p) = providers.iter().find(|p| p.auth == Auth::OpenAI && !p.api_key.is_empty() && url_host(&p.base_url).eq_ignore_ascii_case(host)) {
            return Ok(Service { url: endpoint(&p.base_url), model: Some(model.unwrap_or_else(|| default.into())), key: p.api_key.clone() });
        }
    }
    if providers.iter().any(|p| p.auth == Auth::ChatGpt) {
        return Ok(Service { url: "https://chatgpt.com/backend-api/transcribe".into(), model: None, key: String::new() });
    }
    Err("speech to text needs a ChatGPT login, a Groq, OpenAI or Mistral key, or your own server: /settings stt_url URL".into())
}

/// The full address, from a base URL such as `http://localhost:8000/v1`.
fn endpoint(url: &str) -> String {
    let url = url.trim_end_matches('/');
    // whisper.cpp's server has its own path.
    if url.ends_with("/transcriptions") || url.ends_with("/inference") { url.into() } else { format!("{url}/audio/transcriptions") }
}

impl Service {
    pub fn transcribe(&self, wav: &[u8]) -> Res<String> {
        let boundary = format!("atom-{:x}-{:x}", crate::config::now_ms(), std::process::id());
        let mut body = vec![];
        for (name, value) in [("model", self.model.as_deref()), ("response_format", self.model.as_ref().map(|_| "json"))] {
            if let Some(value) = value {
                body.extend_from_slice(format!("--{boundary}\r\ncontent-disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n").as_bytes());
            }
        }
        body.extend_from_slice(format!("--{boundary}\r\ncontent-disposition: form-data; name=\"file\"; filename=\"speech.wav\"\r\ncontent-type: audio/wav\r\n\r\n").as_bytes());
        body.extend_from_slice(wav);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

        let mut req = crate::api::shared_http()
            .post(&self.url)
            .set("content-type", &format!("multipart/form-data; boundary={boundary}"))
            .timeout(Duration::from_secs(120));
        if self.model.is_none() {
            let (token, account) = chatgpt_token()?;
            req = req.set("authorization", &format!("Bearer {token}")).set("chatgpt-account-id", &account).set("originator", "codex_cli_rs");
        } else if !self.key.is_empty() {
            req = req.set("authorization", &format!("Bearer {}", self.key));
        }
        let host = url_host(&self.url);
        let reply = match req.send_bytes(&body) {
            Ok(r) => r.into_string().map_err(|e| format!("{host}: {e}"))?,
            Err(crate::http::Error::Status(code, r)) => {
                let said = r.into_string().unwrap_or_default();
                let json: Value = serde_json::from_str(&said).unwrap_or_default();
                let why = [&json["error"]["message"], &json["error"], &json["detail"], &json["message"]].into_iter().find_map(Value::as_str).unwrap_or_default();
                return Err(format!("{host}: HTTP {code} {why}").trim_end().into());
            }
            Err(e) => return Err(format!("{host}: {e}")),
        };
        let json: Value = serde_json::from_str(&reply).map_err(|_| format!("{host} sent something other than a transcription"))?;
        match json["text"].as_str().map(str::trim) {
            None => Err(format!("{host} sent something other than a transcription")),
            Some("") => Err("didn't catch any words".into()),
            Some(text) => Ok(text.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn provider(auth: Auth, base_url: &str, key: &str) -> Provider {
        Provider { name: "p".into(), auth, base_url: base_url.into(), api_key: key.into(), source: String::new(), env_var: None }
    }

    #[test]
    fn the_service_is_the_users_own_then_a_key_then_chatgpt() {
        let chatgpt = provider(Auth::ChatGpt, "https://chatgpt.com/backend-api/codex", "");
        let openai = provider(Auth::OpenAI, "https://api.openai.com/v1", "k");
        let other = provider(Auth::OpenAI, "https://api.deepseek.com/v1", "k");
        assert!(service(&json!({}), &[other]).unwrap_err().contains("stt_url"));
        assert_eq!(service(&json!({}), std::slice::from_ref(&chatgpt)).unwrap().model, None);
        let s = service(&json!({}), &[chatgpt, openai]).unwrap();
        assert_eq!((s.url.as_str(), s.model.as_deref(), s.key.as_str()), ("https://api.openai.com/v1/audio/transcriptions", Some("gpt-4o-mini-transcribe"), "k"));
        let own = service(&json!({"stt_url": "http://localhost:9000/v1/", "stt_model": "m"}), &[]).unwrap();
        assert_eq!((own.url.as_str(), own.model.as_deref()), ("http://localhost:9000/v1/audio/transcriptions", Some("m")));
        assert_eq!(endpoint("http://localhost:8080/inference"), "http://localhost:8080/inference");
    }

    #[test]
    fn a_wav_says_how_long_it_is() {
        let w = wav(&[1, 0, 2, 0, 3]);
        assert_eq!(w.len(), 48);
        assert_eq!((&w[..4], &w[8..16], &w[36..40]), (&b"RIFF"[..], &b"WAVEfmt "[..], &b"data"[..]));
        assert_eq!((w[4], w[40]), (40, 4));
    }

    #[cfg(unix)]
    #[test]
    fn recordings_are_checked_before_they_are_sent() {
        let run = |script: &str| {
            let mut cmd = Command::new("sh");
            cmd.args(["-c", script]);
            let r = Recording::from(cmd).unwrap();
            let end = Instant::now() + Duration::from_secs(10);
            while !r.ended() && Instant::now() < end {
                thread::sleep(Duration::from_millis(5));
            }
            r
        };
        assert!(run("echo no such device >&2; exit 1").finish().unwrap_err().contains("no such device"));
        assert!(run("head -c 32000 /dev/zero").finish().unwrap_err().contains("silence"));
        let loud = run("yes | head -c 32000");
        assert!(loud.level() > 0.5);
        assert_eq!(loud.finish().unwrap().len(), 32044);
    }

    #[test]
    fn a_server_gets_the_audio_and_its_words_come_back() {
        use std::io::Write;
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", l.local_addr().unwrap());
        let server = thread::spawn(move || {
            let mut bodies = vec![];
            for (status, reply) in [("200 OK", r#"{"text":" fix the tests "}"#), ("401 Unauthorized", r#"{"error":{"message":"bad key"}}"#)] {
                let (mut s, _) = l.accept().unwrap();
                let (mut got, mut buf) = (vec![], [0; 4096]);
                while !got.ends_with(b"--\r\n") {
                    let n = s.read(&mut buf).unwrap();
                    assert!(n > 0);
                    got.extend_from_slice(&buf[..n]);
                }
                write!(s, "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}", reply.len()).unwrap();
                bodies.push(String::from_utf8_lossy(&got).into_owned());
            }
            bodies
        });
        let own = service(&json!({"stt_url": url, "stt_key": "secret"}), &[]).unwrap();
        assert_eq!(own.transcribe(&wav(&[1; 100])).unwrap(), "fix the tests");
        assert!(own.transcribe(&wav(&[1; 100])).unwrap_err().ends_with("HTTP 401 bad key"));
        let sent = &server.join().unwrap()[0];
        assert!(sent.starts_with("POST /v1/audio/transcriptions") && sent.contains("Bearer secret") && sent.contains("name=\"model\"\r\n\r\nwhisper-1\r\n") && sent.contains("WAVEfmt"), "{sent}");
    }
}
