//! Dictation: the microphone in the composer, and what is said landing in the draft.
use super::*;
use crate::speech::{self, Context, Recording};
use std::collections::HashSet;

/// The columns the microphone takes at the right end of the composer.
pub(super) const MIC_W: usize = 4;

#[derive(Default)]
pub(super) enum Voice {
    #[default]
    Off,
    Listening(Recording),
    /// Waiting for the words of the recording with this number.
    Writing(u64),
}

/// Whether a word looks like a name from code: `parse_args`, `ContextPlan`, `src/agent.rs`, `--locked`.
fn is_name(w: &str) -> bool {
    let n = w.chars().count();
    let mixed = w.chars().zip(w.chars().skip(1)).any(|(a, b)| a.is_lowercase() && b.is_uppercase());
    let digits = w.chars().filter(char::is_ascii_digit).count();
    // Long runs of letters and digits are ids, hashes and keys.
    (3..=40).contains(&n) && digits <= 6 && w.chars().any(char::is_alphabetic) && (mixed || w[1..].contains(['_', '.', '/', '-']) && !w.contains("://"))
}

/// The names in `text`, in order. Words in backticks count too when they are short.
fn names(text: &str) -> impl Iterator<Item = &str> {
    let quoted = text.split('`').skip(1).step_by(2).filter(|q| q.len() < 40 && !q.contains(char::is_whitespace));
    let plain = text.split(|c: char| !(c.is_alphanumeric() || "_./-".contains(c))).map(|w| w.trim_matches(['.', '/'])).filter(|w| w.is_char_boundary(1) && is_name(w));
    plain.chain(quoted.map(|q| q.trim_matches(['.', '/', '(', ')'])).filter(|q| q.len() > 2 && q.chars().filter(char::is_ascii_digit).count() <= 6))
}

/// The end of `s`, at most `n` characters, on one line. Without ids, hashes, keys and long links.
fn tail(s: &str, n: usize) -> String {
    let said = |w: &&str| w.chars().count() <= 40 && w.chars().filter(char::is_ascii_digit).count() <= 6;
    let s = s.split_whitespace().filter(said).collect::<Vec<_>>().join(" ");
    let from = s.chars().count().saturating_sub(n);
    s.chars().skip(from).collect()
}

/// What the session is about, for the transcriber: the project, the names in play, the
/// last exchange, and the draft up to the cursor, which the words continue.
fn about(items: &[Item], draft: &str, project: &str, branch: Option<&str>) -> Context {
    const NAMES: usize = 40;
    const LOOK_BACK: usize = 60;
    let mut seen = HashSet::new();
    let mut terms: Vec<String> = vec![];
    let mut add = |text: &str| {
        for w in names(text) {
            // People say the file's name, not the way to it.
            let w = w.rsplit('/').next().unwrap_or(w);
            if w.len() > 2 && terms.len() < NAMES && seen.insert(w.to_lowercase()) {
                terms.push(w.into());
            }
        }
    };
    add(draft);
    let (mut asked, mut said) = (None, None);
    for it in items.iter().rev().take(LOOK_BACK) {
        match &it.kind {
            Kind::User(t) => {
                asked = asked.or(Some(t));
                add(t);
            }
            Kind::Text(t) if !t.trim().is_empty() => {
                said = said.or(Some(t));
                add(t);
            }
            Kind::Tool { input, .. } => ["path", "symbol", "query"].iter().filter_map(|k| input[k].as_str()).for_each(&mut add),
            _ => {}
        }
    }
    terms.reverse();
    let mut prompt = format!("A developer dictates to a coding agent, in the project {project}");
    if let Some(b) = branch {
        prompt += &format!(" on branch {b}");
    }
    prompt += ".";
    if let Some(t) = said {
        prompt += &format!(" {}", tail(t, 160));
    }
    if let Some(t) = asked {
        prompt += &format!(" {}", tail(t, 160));
    }
    if !terms.is_empty() {
        // Counted from the end, where the likeliest are.
        let mut room = 320;
        let from = terms.iter().rposition(|t| { let full = t.len() + 2 > room; room = room.saturating_sub(t.len() + 2); full }).map_or(0, |i| i + 1);
        prompt += &format!(" Names: {}.", terms[from..].join(", "));
    }
    let draft = tail(draft, 200);
    if !draft.is_empty() {
        prompt += &format!(" {draft}");
    }
    Context { prompt, terms }
}

impl Ui {
    /// The microphone, with how loud it is or a spinner beside it while it works.
    pub(super) fn mic(&self) -> String {
        const BARS: [&str; 8] = ["▁", "▂", "▃", "▄", "▅", "▆", "▇", "█"];
        let beside = match &self.voice {
            Voice::Off => " ".into(),
            Voice::Listening(r) => format!("{RED}{}{RST}", BARS[(r.level() * 7.0).round() as usize]),
            Voice::Writing(_) => format!("{ACCENT}{}{RST}", spin(self.boot_at.elapsed().as_millis())),
        };
        format!(" {beside}{}", touch(Hit::Mic, "🎤"))
    }

    /// What the footer says while dictating.
    pub(super) fn voice_hint(&self) -> Option<(String, &'static str)> {
        match &self.voice {
            Voice::Off => None,
            Voice::Listening(r) => {
                let s = r.started.elapsed().as_secs();
                Some((format!("{RED}● listening {}:{:02}{RST}", s / 60, s % 60), "ctrl+t done · esc cancel"))
            }
            Voice::Writing(_) => Some((format!("{ORCHID}writing down what you said…{RST}"), "esc cancel")),
        }
    }

    /// Ctrl+T or a click on the microphone: starts listening, then writes down what was said.
    pub(super) fn voice_key(&mut self) {
        match std::mem::take(&mut self.voice) {
            Voice::Off => match self.speech_service().and_then(|_| Recording::start(self.speech_settings()["stt_mic"].as_str().map(str::trim).filter(|m| !m.is_empty()))) {
                Ok(r) => {
                    self.toast = None;
                    self.voice = Voice::Listening(r);
                }
                Err(e) => self.show_toast(e, true),
            },
            Voice::Listening(r) => self.write_down(r),
            busy @ Voice::Writing(_) => self.voice = busy,
        }
    }

    pub(super) fn voice_cancel(&mut self) {
        self.voice = Voice::Off;
        self.show_toast("dictation cancelled", false);
    }

    /// Ends a recording that stopped by itself. True when there was one.
    pub(super) fn voice_tick(&mut self) -> bool {
        let over = matches!(&self.voice, Voice::Listening(r) if r.ended());
        if over {
            self.voice_key();
        }
        over
    }

    /// The settings, with dictation's own as they are saved now: the model may just have
    /// set it up for the user, and that applies without a restart.
    fn speech_settings(&self) -> Value {
        let mut raw = self.cfg.as_ref().map_or(Value::Null, |c| c.raw.clone());
        if cfg!(test) {
            return raw;
        }
        if let (Some(raw), Ok(Value::Object(saved))) = (raw.as_object_mut(), crate::config::read_config(&crate::config::config_path())) {
            raw.retain(|k, _| !k.starts_with("stt_") || saved.contains_key(k));
            raw.extend(saved.into_iter().filter(|(k, _)| k.starts_with("stt_")));
        }
        raw
    }

    fn speech_service(&self) -> Res<speech::Service> {
        let cfg = self.cfg.as_ref().ok_or("no provider yet")?;
        // The list comes in a moment after the start; the default provider is known at once.
        let own = [providers::from_config(cfg)];
        speech::service(&self.speech_settings(), if self.providers.is_empty() { &own } else { &self.providers })
    }

    fn write_down(&mut self, r: Recording) {
        let ready = self.speech_service().and_then(|s| Ok((s, r.finish()?)));
        let (service, wav) = match ready {
            Ok(ready) => ready,
            Err(e) => return self.show_toast(e, true),
        };
        let Some(tx) = self.tx.clone() else { return };
        let context = self.voice_context();
        self.voice_n += 1;
        let n = self.voice_n;
        self.voice = Voice::Writing(n);
        thread::spawn(move || tx.send(Msg::Heard(n, service.transcribe(&wav, &context))));
    }

    /// Nothing when `stt_context` is off.
    fn voice_context(&self) -> Context {
        self.context_with(&self.speech_settings())
    }

    fn context_with(&self, raw: &Value) -> Context {
        if raw["stt_context"] == false {
            return Context::default();
        }
        let (draft, cur) = if self.reply.is_some() { (&self.set_aside.0, self.set_aside.1) } else { (&self.input, self.cur) };
        let before: String = draft[..cur.min(draft.len())].iter().collect();
        let cwd = std::env::current_dir().unwrap_or_default();
        let project = cwd.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        about(&self.items, &before, &project, self.git_branch.as_deref())
    }

    /// The words go where the cursor is, for the user to check and send.
    pub(super) fn heard(&mut self, n: u64, res: Res<String>) {
        if !matches!(self.voice, Voice::Writing(now) if now == n) {
            return;
        }
        self.voice = Voice::Off;
        let text = match res {
            Ok(t) => sanitize_paste(&t).trim().to_string(),
            Err(e) => return self.show_toast(format!("speech to text: {}", trunc(&sanitize_raw(&e), 160)), true),
        };
        // A question from the model took the composer meanwhile: its draft is set aside.
        let (draft, cur) = if self.reply.is_some() { (&self.set_aside.0, self.set_aside.1) } else { (&self.input, self.cur) };
        let cur = cur.min(draft.len());
        let gap = |c: Option<&char>| if c.is_some_and(|c| !c.is_whitespace()) { " " } else { "" };
        let text = format!("{}{text}{}", gap(cur.checked_sub(1).and_then(|i| draft.get(i))), gap(draft.get(cur)));
        if self.reply.is_some() {
            let n = text.chars().count();
            self.set_aside.0.splice(cur..cur, text.chars());
            self.set_aside.1 = cur + n;
        } else {
            self.splice_input(&text);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::tests::test_ui;

    #[test]
    fn the_microphone_ends_the_composer_and_keeps_text_off_it() {
        let (mut ui, _rx) = test_ui();
        for text in ["", "short", &"a long draft that wraps ".repeat(12)] {
            ui.set_input(text);
            let (rows, _) = ui.frame(80, 24);
            let row = rows.iter().rposition(|r| r.contains('🎤')).unwrap();
            let shown = strip_ansi(&rows[row]);
            assert!(shown.ends_with("🎤 │") && vis(&rows[row]) == 80, "{shown:?}");
            assert!(rows[row + 1].contains('╰'), "it is on the last row");
            let spot = ui.pointer.spots.iter().find(|s| s.hit == Hit::Mic).unwrap();
            assert_eq!((spot.from, spot.to), (76, 78));
        }
        // No room for it in a narrow window.
        assert!(!ui.frame(24, 24).0.iter().any(|r| r.contains('🎤')));
    }

    #[test]
    fn the_transcriber_hears_what_the_session_is_about() {
        let items = vec![
            Item::new(Kind::User("why does parse_args fail? my key is sk-proj-8f3k2j5h7g9d1s4a6q8w0e2r4t6y8u0i".into())),
            Item::new(Kind::Text("`ContextPlan` in src/agent/warm.rs is wrong, not `serde`. See https://x.dev/a.".into())),
        ];
        let c = about(&items, "please look at tokio-rustls and", "atom", Some("main"));
        for name in ["parse_args", "ContextPlan", "warm.rs", "serde", "tokio-rustls"] {
            assert!(c.terms.iter().any(|t| t == name), "{name}: {:?}", c.terms);
        }
        assert_eq!(c.terms.last().unwrap(), "tokio-rustls");
        assert!(!c.terms.iter().any(|t| t.starts_with("sk-")) && !c.prompt.contains("sk-"));
        assert!(c.prompt.contains("project atom on branch main") && c.prompt.ends_with("please look at tokio-rustls and"), "{}", c.prompt);
        // However long the session, it stays within what Whisper reads.
        let long: Vec<Item> = (0..200).map(|n| Item::new(Kind::Text(format!("ünï the name_{n} of some_thing_{n} {}", "é ".repeat(300))))).collect();
        assert!(about(&long, &"word ".repeat(500), "atom", None).prompt.chars().count() < 1_000);

        let (mut ui, _rx) = test_ui();
        ui.set_input("fix parse_args");
        assert!(ui.voice_context().prompt.ends_with("fix parse_args"));
        assert!(ui.context_with(&serde_json::json!({"stt_context": false})).prompt.is_empty());
    }

    #[test]
    fn words_land_at_the_cursor_unless_cancelled() {
        let (mut ui, _rx) = test_ui();
        let text = |ui: &Ui| ui.input.iter().collect::<String>();
        ui.set_input("please now");
        ui.cur = 6;
        ui.voice = Voice::Writing(1);
        ui.heard(1, Ok("fix the tests\u{1b}".into()));
        assert_eq!(text(&ui), "please fix the tests now");
        ui.voice = Voice::Writing(2);
        assert!(strip_ansi(&ui.footer(120)).contains("writing down"));
        ui.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        ui.heard(2, Ok("late".into()));
        assert_eq!(text(&ui), "please fix the tests now");
        ui.voice = Voice::Writing(3);
        ui.heard(3, Err("no".into()));
        assert!(ui.toast.as_ref().is_some_and(|t| t.0.contains("speech to text: no")));
    }
}
