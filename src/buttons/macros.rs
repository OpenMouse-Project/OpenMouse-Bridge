use std::{
    collections::BTreeMap,
    sync::{Arc, mpsc},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use serde::Deserialize;
use serde_json::Value;

use super::player::{KeyEvent, Mode, Player};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub struct MacroStep {
    pub usage: u8,
    pub down: bool,
    #[serde(default)]
    pub delay: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct MacroBody {
    #[serde(default)]
    pub mode: Mode,
    #[serde(default)]
    pub steps: Vec<MacroStep>,
    #[serde(default)]
    pub hold: Vec<MacroStep>,
    #[serde(default)]
    pub release: Vec<MacroStep>,
}

impl MacroBody {
    pub fn parse(value: &Value) -> Option<Self> {
        let body: Self = serde_json::from_value(value.clone()).ok()?;
        let all = body.steps.iter().chain(&body.hold).chain(&body.release);
        let mut any = false;
        for step in all {
            if !super::can_press_alone(step.usage) {
                return None;
            }
            any = true;
        }
        any.then_some(body)
    }

    fn player(&self) -> Player {
        let part = |steps: &[MacroStep]| {
            steps
                .iter()
                .map(|s| {
                    (
                        KeyEvent {
                            usage: s.usage,
                            down: s.down,
                        },
                        s.delay,
                    )
                })
                .collect::<Vec<_>>()
        };
        match self.mode {
            Mode::Sequence => {
                Player::sequence(part(&self.steps), part(&self.hold), part(&self.release))
            }
            mode => Player::new(part(&self.steps), mode),
        }
    }
}

enum Message {
    Press(u16, Arc<MacroBody>),
    Release(u16),
    StopAll,
    Quit,
}

pub struct Engine {
    tx: mpsc::Sender<Message>,
    thread: Option<JoinHandle<()>>,
}

impl Engine {
    pub fn start(send: fn(KeyEvent)) -> Self {
        let (tx, rx) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("openmouse-bridge-macros".into())
            .spawn(move || run(&rx, send))
            .ok();
        Self { tx, thread }
    }

    pub fn press(&self, slot: u16, body: Arc<MacroBody>) {
        let _ = self.tx.send(Message::Press(slot, body));
    }

    pub fn release(&self, slot: u16) {
        let _ = self.tx.send(Message::Release(slot));
    }

    pub fn stop_all(&self) {
        let _ = self.tx.send(Message::StopAll);
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        let _ = self.tx.send(Message::Quit);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn run(rx: &mpsc::Receiver<Message>, send: fn(KeyEvent)) {
    let mut players: BTreeMap<u16, (Arc<MacroBody>, Player)> = BTreeMap::new();
    loop {
        let wait = players
            .values()
            .filter_map(|(_, p)| p.next_deadline())
            .min()
            .map_or(Duration::from_secs(1), |at| {
                at.saturating_duration_since(Instant::now())
            });
        let message = match rx.recv_timeout(wait) {
            Ok(message) => Some(message),
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(mpsc::RecvTimeoutError::Disconnected) => Some(Message::Quit),
        };
        let now = Instant::now();
        match message {
            Some(Message::Press(slot, body)) => {
                let entry = players
                    .entry(slot)
                    .or_insert_with(|| (Arc::clone(&body), body.player()));
                if entry.0 != body {
                    entry.1.stop().into_iter().for_each(send);
                    *entry = (Arc::clone(&body), body.player());
                }
                entry.1.press(now);
            }
            Some(Message::Release(slot)) => {
                if let Some((_, player)) = players.get_mut(&slot) {
                    player.release(now);
                }
            }
            Some(Message::StopAll | Message::Quit) => {
                for (_, player) in players.values_mut() {
                    player.stop().into_iter().for_each(send);
                }
                players.clear();
                if matches!(message, Some(Message::Quit)) {
                    return;
                }
            }
            None => {}
        }
        for (_, player) in players.values_mut() {
            player.due(Instant::now()).into_iter().for_each(send);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use serde_json::json;

    use super::*;

    #[test]
    fn a_macro_reads_its_type_and_parts() {
        let body = MacroBody::parse(&json!({
            "mode": "sequence",
            "steps": [{ "usage": 4, "down": true, "delay": 0 }, { "usage": 4, "down": false, "delay": 20 }],
            "release": [{ "usage": 0xe0, "down": true }, { "usage": 0xe0, "down": false }],
        }))
        .unwrap();
        assert_eq!(body.mode, Mode::Sequence);
        assert_eq!(
            body.steps[1],
            MacroStep {
                usage: 4,
                down: false,
                delay: 20
            }
        );
        assert_eq!(body.release.len(), 2);
        assert!(body.hold.is_empty());
    }

    #[test]
    fn a_macro_with_no_steps_or_a_key_bridge_cannot_press_is_refused() {
        assert!(MacroBody::parse(&json!({ "mode": "once", "steps": [] })).is_none());
        assert!(MacroBody::parse(&json!({ "steps": [{ "usage": 0x99, "down": true }] })).is_none());
        assert!(
            MacroBody::parse(
                &json!({ "mode": "sometimes", "steps": [{ "usage": 4, "down": true }] })
            )
            .is_none()
        );
    }

    static SENT: Mutex<Vec<KeyEvent>> = Mutex::new(Vec::new());

    fn record(event: KeyEvent) {
        SENT.lock().unwrap().push(event);
    }

    #[test]
    fn the_engine_repeats_while_held_and_ends_with_every_key_up() {
        let engine = Engine::start(record);
        let body = Arc::new(
            MacroBody::parse(&json!({ "mode": "hold", "steps": [{ "usage": 4, "down": true }, { "usage": 4, "down": false, "delay": 5 }] }))
                .unwrap(),
        );
        engine.press(8, body);
        thread::sleep(Duration::from_millis(60));
        engine.release(8);
        thread::sleep(Duration::from_millis(60));
        drop(engine);
        let sent = SENT.lock().unwrap().clone();
        assert!(sent.len() >= 4, "repeated while held: {sent:?}");
        assert_eq!(
            sent.iter().filter(|e| e.down).count(),
            sent.iter().filter(|e| !e.down).count()
        );
    }
}
