//! Discord Rich Presence (`/settings discord on`): friends see that you use Atom, the model, how
//! much it has read and written, and a button to get Atom. Files, prompts and costs stay private.
//!
//! Discord listens on a local socket, a named pipe on Windows, and shows an activity for as long
//! as the connection that sent it is open.
use super::*;
use serde_json::json;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Atom's application on discord.com/developers. Not a secret.
const APP_ID: &str = "1587413376051449940";
const GET_ATOM: &str = concat!(env!("CARGO_PKG_REPOSITORY"), "#install");
const ICON: &str = "https://raw.githubusercontent.com/riz3y0/atom/v0.3.11/apps/atom-app/packaging/icon-1024.png";

/// Discord takes five updates in 20 seconds.
const PACE: Duration = Duration::from_secs(5);
/// How often to look for Discord, or to say the same again in case it was restarted.
const REPEAT: Duration = Duration::from_secs(20);
/// Longest wait for an answer. A Windows pipe has no such limit, and only this thread waits for it.
#[cfg(unix)]
const PATIENCE: Duration = Duration::from_secs(5);
/// Longest answer.
const LONGEST: usize = 1 << 20;

const HANDSHAKE: u32 = 0;
const FRAME: u32 = 1;
const CLOSE: u32 = 2;
const PING: u32 = 3;
const PONG: u32 = 4;

#[cfg(unix)]
type Pipe = std::os::unix::net::UnixStream;
#[cfg(windows)]
type Pipe = std::fs::File;

#[cfg(unix)]
fn open(path: &Path) -> io::Result<Pipe> {
    let pipe = Pipe::connect(path)?;
    // Anyone on this computer can listen in /tmp and wait to be told.
    // SAFETY: geteuid has no preconditions.
    if peer(&pipe)? != unsafe { libc::geteuid() } {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    pipe.set_read_timeout(Some(PATIENCE))?;
    pipe.set_write_timeout(Some(PATIENCE))?;
    Ok(pipe)
}

/// The user at the other end.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn peer(pipe: &Pipe) -> io::Result<libc::uid_t> {
    use std::os::fd::AsRawFd;
    let mut who = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut len = size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `who` is a ucred and `len` its size, which is what SO_PEERCRED fills in.
    let r = unsafe { libc::getsockopt(pipe.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, (&raw mut who).cast(), &mut len) };
    if r == 0 { Ok(who.uid) } else { Err(io::Error::last_os_error()) }
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
fn peer(pipe: &Pipe) -> io::Result<libc::uid_t> {
    use std::os::fd::AsRawFd;
    let (mut uid, mut gid) = (0, 0);
    // SAFETY: both pointers are to live values of the types it fills in.
    let r = unsafe { libc::getpeereid(pipe.as_raw_fd(), &mut uid, &mut gid) };
    if r == 0 { Ok(uid) } else { Err(io::Error::last_os_error()) }
}

#[cfg(windows)]
fn open(path: &Path) -> io::Result<Pipe> {
    use std::os::windows::fs::OpenOptionsExt;
    // Any program can own a pipe of this name. By default it could act as this user.
    const SECURITY_IDENTIFICATION: u32 = 1 << 16;
    std::fs::OpenOptions::new().read(true).write(true).security_qos_flags(SECURITY_IDENTIFICATION).open(path)
}

/// Where Discord may listen, also when it is a Flatpak or a Snap.
#[cfg(unix)]
fn sockets() -> Vec<PathBuf> {
    let set = ["XDG_RUNTIME_DIR", "TMPDIR", "TMP", "TEMP"].iter().filter_map(std::env::var_os).filter(|d| !d.is_empty());
    let mut dirs: Vec<PathBuf> = set.map(PathBuf::from).chain(["/tmp".into()]).collect();
    dirs.dedup();
    let homes = dirs.iter().flat_map(|d| ["", "app/com.discordapp.Discord", "snap.discord"].map(|sub| d.join(sub)));
    homes.flat_map(|d| (0..10).map(move |n| d.join(format!("discord-ipc-{n}")))).collect()
}

#[cfg(windows)]
fn sockets() -> Vec<PathBuf> {
    (0..10).map(|n| format!(r"\\.\pipe\discord-ipc-{n}").into()).collect()
}

enum Fault {
    /// Discord isn't there (any more); it may come back.
    Gone,
    /// It doesn't want this, and won't the next time.
    Refused(String),
}

impl From<io::Error> for Fault {
    fn from(_: io::Error) -> Self {
        Fault::Gone
    }
}

/// A connection Discord has accepted.
struct Link(Pipe);

impl Link {
    /// Connects to the first Discord that answers.
    fn new(sockets: &[PathBuf]) -> Result<Self, Fault> {
        for path in sockets {
            let Ok(pipe) = open(path) else { continue };
            let mut link = Link(pipe);
            match link.ask(HANDSHAKE, &json!({"v": 1, "client_id": APP_ID})) {
                Ok(()) => return Ok(link),
                Err(Fault::Gone) => {}
                Err(refused) => return Err(refused),
            }
        }
        Err(Fault::Gone)
    }

    fn show(&mut self, activity: &Value) -> Result<(), Fault> {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos().to_string();
        self.ask(FRAME, &json!({"cmd": "SET_ACTIVITY", "nonce": nonce, "args": {"pid": std::process::id(), "activity": activity}}))
    }

    fn send(&mut self, op: u32, body: &Value) -> io::Result<()> {
        let body = body.to_string();
        let mut frame = [op.to_le_bytes(), (body.len() as u32).to_le_bytes()].concat();
        frame.extend_from_slice(body.as_bytes());
        self.0.write_all(&frame)
    }

    /// Sends a message and waits for Discord to take it.
    fn ask(&mut self, op: u32, body: &Value) -> Result<(), Fault> {
        self.send(op, body)?;
        loop {
            let (mut op, mut len) = ([0; 4], [0; 4]);
            self.0.read_exact(&mut op)?;
            self.0.read_exact(&mut len)?;
            let len = u32::from_le_bytes(len) as usize;
            if len > LONGEST {
                return Err(Fault::Gone);
            }
            let mut body = vec![0; len];
            self.0.read_exact(&mut body)?;
            let body: Value = serde_json::from_slice(&body).unwrap_or_default();
            let refused = |why: &Value| Err(Fault::Refused(why.as_str().unwrap_or("refused without a reason").into()));
            match u32::from_le_bytes(op) {
                FRAME if body["evt"] == "ERROR" => return refused(&body["data"]["message"]),
                FRAME => return Ok(()),
                // 4002 is "too many connections"; the other codes from 4000 on are about what was sent.
                CLOSE if body["code"].as_u64().is_some_and(|c| c >= 4000 && c != 4002) => return refused(&body["message"]),
                CLOSE => return Err(Fault::Gone),
                PING => self.send(PONG, &body)?,
                _ => {}
            }
        }
    }
}

/// What Discord shows of a session.
#[derive(Clone, Debug, PartialEq)]
struct Activity {
    details: String,
    state: String,
}

impl Activity {
    fn of(model: &str, running: bool, s: &Stats) -> Self {
        // Discord takes 128 characters a line. The provider's name could be a private one.
        let model = trunc(crate::api::strip_provider(model), 80);
        let read = s.fresh + s.cache_write + s.cached;
        let mut state = match read + s.out {
            0 => "New session".into(),
            _ => format!("{} tokens in · {} out", k(read), k(s.out)),
        };
        if s.limit > 0 && s.ctx > 0 {
            state += &format!(" · {}% context", (s.ctx * 100 / s.limit).min(100));
        }
        Activity { details: if running { format!("Coding with {model}") } else { format!("Idle · {model}") }, state }
    }

    /// `since` is when Atom was opened, in Unix milliseconds.
    fn json(&self, since: u64) -> Value {
        json!({
            "type": 0,
            "name": "Atom",
            "details": self.details,
            "state": self.state,
            "timestamps": {"start": since},
            "assets": {"large_image": ICON, "large_text": concat!("Atom ", env!("CARGO_PKG_VERSION"), " · coding agent for the terminal")},
            "buttons": [{"label": "Get Atom", "url": GET_ATOM}],
            "instance": false,
        })
    }
}

/// Waits for what to show after `now`: not before `PACE`, and the same again after `REPEAT`.
/// None when there is nothing to show any more.
fn next(news: &mpsc::Receiver<Activity>, now: Activity) -> Option<Activity> {
    let start = Instant::now();
    let mut next = None;
    loop {
        let wait = if next.is_some() { PACE } else { REPEAT };
        match news.recv_timeout(wait.saturating_sub(start.elapsed())) {
            Ok(a) => next = Some(a),
            Err(mpsc::RecvTimeoutError::Timeout) => return Some(next.unwrap_or(now)),
            Err(mpsc::RecvTimeoutError::Disconnected) => return None,
        }
    }
}

/// Shows the latest of `news` until its sender is gone, or until Discord refuses, and says why.
fn run(news: &mpsc::Receiver<Activity>, sockets: &[PathBuf], since: u64) -> Res<()> {
    let mut now = news.recv().ok();
    let mut link = None;
    while let Some(activity) = now {
        let shown = match link.take() {
            Some(l) => Ok(l),
            None => Link::new(sockets),
        }
        .and_then(|mut l: Link| l.show(&activity.json(since)).map(|()| l));
        match shown {
            Ok(l) => link = Some(l),
            Err(Fault::Gone) => {}
            Err(Fault::Refused(why)) => return Err(why),
        }
        now = next(news, activity);
    }
    Ok(())
}

/// Keeps Discord up to date from a thread of its own; dropping it takes the activity away.
pub(super) struct Presence {
    news: mpsc::Sender<Activity>,
    last: Option<Activity>,
}

impl Ui {
    /// Starts or stops showing this session on Discord.
    pub(super) fn share_on_discord(&mut self, on: bool) {
        self.discord = self.tx.clone().filter(|_| on).map(|tx| {
            let (news, rx) = mpsc::channel();
            let open = self.boot_at.elapsed();
            let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().saturating_sub(open).as_millis() as u64;
            thread::spawn(move || {
                if let Err(why) = run(&rx, &sockets(), since) {
                    let _ = tx.send(Msg::ModSays(format!("Discord refused the activity: {why}"), true));
                }
            });
            Presence { news, last: None }
        });
        self.tell_discord();
    }

    /// Passes on what changed about the session.
    pub(super) fn tell_discord(&mut self) {
        let Some(presence) = &mut self.discord else { return };
        let now = Activity::of(&self.o.model, self.running, &self.stats);
        if presence.last.as_ref() != Some(&now) {
            // Nobody listens any more once Discord has refused.
            let _ = presence.news.send(now.clone());
            presence.last = Some(now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_activity_has_the_stats_and_nothing_private() {
        let stats = Stats { ctx: 68_000, limit: 200_000, fresh: 100_000, cached: 1_100_000, out: 48_200, cost: 3.5, ..Default::default() };
        let busy = Activity::of("work-gateway:anthropic/claude-opus-5-6", true, &stats);
        assert_eq!(busy.details, "Coding with claude-opus-5-6");
        assert_eq!(busy.state, "1.2M tokens in · 48k out · 34% context");
        let idle = Activity::of("/home/me/secret/qwen.gguf", false, &Stats { limit: 200_000, ..Default::default() });
        assert_eq!((idle.details.as_str(), idle.state.as_str()), ("Idle · qwen.gguf", "New session"));
        assert!(Activity::of(&"m".repeat(500), true, &stats).details.chars().count() <= 128);
        let button = &busy.json(7)["buttons"][0];
        assert_eq!(button, &json!({"label": "Get Atom", "url": "https://github.com/riz3y0/atom#install"}));
    }

    #[cfg(unix)]
    mod wire {
        use super::*;
        use std::os::unix::net::{UnixListener, UnixStream};

        fn listen(name: &str) -> (UnixListener, PathBuf) {
            let path = std::env::temp_dir().join(format!("atom-discord-{name}-{}", std::process::id()));
            let _ = std::fs::remove_file(&path);
            (UnixListener::bind(&path).unwrap(), path)
        }

        fn read(s: &mut UnixStream) -> (u32, Value) {
            let mut head = [0; 8];
            s.read_exact(&mut head).unwrap();
            let mut body = vec![0; u32::from_le_bytes(head[4..].try_into().unwrap()) as usize];
            s.read_exact(&mut body).unwrap();
            (u32::from_le_bytes(head[..4].try_into().unwrap()), serde_json::from_slice(&body).unwrap())
        }

        fn write(s: &mut UnixStream, op: u32, body: Value) {
            let body = body.to_string();
            s.write_all(&[&op.to_le_bytes()[..], &(body.len() as u32).to_le_bytes(), body.as_bytes()].concat()).unwrap();
        }

        #[test]
        fn discord_gets_the_activity_until_it_is_turned_off() {
            let (discord, path) = listen("on");
            let (news, rx) = mpsc::channel();
            news.send(Activity::of("some-model", true, &Stats::default())).unwrap();
            // The first path has nobody listening, like a socket left behind by a crash.
            let sockets = [path.with_extension("stale"), path.clone()];
            let atom = thread::spawn(move || run(&rx, &sockets, 1234));

            let (mut s, _) = discord.accept().unwrap();
            assert_eq!(read(&mut s), (HANDSHAKE, json!({"v": 1, "client_id": APP_ID})));
            write(&mut s, FRAME, json!({"cmd": "DISPATCH", "evt": "READY"}));
            let (op, sent) = read(&mut s);
            assert_eq!((op, &sent["cmd"], &sent["args"]["pid"]), (FRAME, &json!("SET_ACTIVITY"), &json!(std::process::id())));
            let activity = &sent["args"]["activity"];
            assert_eq!((&activity["details"], &activity["timestamps"]["start"]), (&json!("Coding with some-model"), &json!(1234)));
            write(&mut s, PING, json!({"n": 1}));
            assert_eq!(read(&mut s), (PONG, json!({"n": 1})));
            write(&mut s, FRAME, json!({"cmd": "SET_ACTIVITY", "evt": null, "nonce": sent["nonce"]}));

            drop(news);
            assert_eq!(s.read(&mut [0; 1]).unwrap(), 0, "the connection closes");
            assert_eq!(atom.join().unwrap(), Ok(()));
            std::fs::remove_file(path).unwrap();
        }

        #[test]
        fn the_listeners_user_is_known() {
            let (_discord, path) = listen("who");
            let uid = peer(&UnixStream::connect(&path).unwrap()).unwrap();
            std::fs::remove_file(path).unwrap();
            assert_eq!(uid, unsafe { libc::geteuid() });
        }

        #[test]
        fn a_refusal_ends_it_with_the_reason() {
            let (discord, path) = listen("no");
            let (news, rx) = mpsc::channel();
            news.send(Activity::of("some-model", true, &Stats::default())).unwrap();
            let sockets = [path.clone()];
            let atom = thread::spawn(move || run(&rx, &sockets, 0));
            let (mut s, _) = discord.accept().unwrap();
            read(&mut s);
            write(&mut s, CLOSE, json!({"code": 4000, "message": "Invalid Client ID"}));
            assert_eq!(atom.join().unwrap(), Err("Invalid Client ID".into()));
            std::fs::remove_file(path).unwrap();
        }
    }
}
