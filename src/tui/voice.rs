//! Dictation: the microphone in the composer, and what is said landing in the draft.
use super::*;
use crate::speech::{self, Recording};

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
            Voice::Off => match self.speech_service().and_then(|_| Recording::start()) {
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

    fn speech_service(&self) -> Res<speech::Service> {
        let cfg = self.cfg.as_ref().ok_or("no provider yet")?;
        // The list comes in a moment after the start; the default provider is known at once.
        let own = [providers::from_config(cfg)];
        speech::service(&cfg.raw, if self.providers.is_empty() { &own } else { &self.providers })
    }

    fn write_down(&mut self, r: Recording) {
        let ready = self.speech_service().and_then(|s| Ok((s, r.finish()?)));
        let (service, wav) = match ready {
            Ok(ready) => ready,
            Err(e) => return self.show_toast(e, true),
        };
        let Some(tx) = self.tx.clone() else { return };
        self.voice_n += 1;
        let n = self.voice_n;
        self.voice = Voice::Writing(n);
        thread::spawn(move || tx.send(Msg::Heard(n, service.transcribe(&wav))));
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
