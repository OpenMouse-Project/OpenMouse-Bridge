use std::{
    collections::BTreeMap,
    sync::{Arc, mpsc},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use serde::Deserialize;
use serde_json::Value;

use super::player::{KeyEvent, Mode, Player};

pub const PAUSE: u16 = 0;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub struct MacroStep {
    pub usage: u16,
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
        let mut body: Self = serde_json::from_value(value.clone()).ok()?;
        let all = body.steps.iter().chain(&body.hold).chain(&body.release);
        let mut any = false;
        for step in all.filter(|step| step.usage != PAUSE) {
            if !super::can_play(step.usage) {
                return None;
            }
            any = true;
        }
        if value.get("delays").and_then(Value::as_str) != Some("after") {
            for part in [&mut body.steps, &mut body.hold, &mut body.release] {
                *part = after_order(part);
            }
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

fn after_order(steps: &[MacroStep]) -> Vec<MacroStep> {
    let lead = steps.first().map_or(0, |step| step.delay);
    let pause = (lead > 0).then_some(MacroStep {
        usage: PAUSE,
        down: false,
        delay: lead,
    });
    let next = steps.iter().skip(1).map(|step| step.delay).chain([0]);
    pause
        .into_iter()
        .chain(
            steps
                .iter()
                .zip(next)
                .map(|(step, delay)| MacroStep { delay, ..*step }),
        )
        .collect()
}

enum Message {
    Press(u16, Arc<MacroBody>),
    Release(u16),
    Stop(u16),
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

    pub fn stop_changed<T: PartialEq>(
        &self,
        first_slot: u16,
        before: &BTreeMap<u8, T>,
        now: &BTreeMap<u8, T>,
    ) {
        for (key, action) in before {
            if now.get(key) != Some(action) {
                let _ = self.tx.send(Message::Stop(first_slot + u16::from(*key)));
            }
        }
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
            Some(Message::Stop(slot)) => {
                if let Some((_, mut player)) = players.remove(&slot) {
                    player.stop().into_iter().for_each(send);
                }
            }
            Some(Message::Quit) => {
                for (_, player) in players.values_mut() {
                    player.stop().into_iter().for_each(send);
                }
                return;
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
    use crate::buttons::{BACK, FRONT};

    #[test]
    fn a_macro_reads_its_type_and_parts() {
        let body = MacroBody::parse(&json!({
            "mode": "sequence",
            "delays": "after",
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
    fn a_macro_saved_with_delays_before_each_step_moves_them_after_the_step_before() {
        let step = |usage, down, delay| MacroStep { usage, down, delay };
        let body = MacroBody::parse(&json!({
            "mode": "hold",
            "steps": [
                { "usage": 4, "down": true, "delay": 15 },
                { "usage": 4, "down": false, "delay": 30 },
                { "usage": 5, "down": true, "delay": 100 },
                { "usage": 5, "down": false, "delay": 40 },
            ],
        }))
        .unwrap();
        assert_eq!(
            body.steps,
            [
                step(PAUSE, false, 15),
                step(4, true, 30),
                step(4, false, 100),
                step(5, true, 40),
                step(5, false, 0),
            ]
        );
        assert!(
            MacroBody::parse(&json!({ "delays": "after", "steps": [{ "usage": PAUSE, "down": false, "delay": 9 }] }))
                .is_none()
        );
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

    #[test]
    fn a_macro_may_click_the_five_mouse_buttons_and_no_other() {
        let body =
            |usage: u16| MacroBody::parse(&json!({ "steps": [{ "usage": usage, "down": true }] }));
        for usage in 0x0901..=0x0905 {
            assert_eq!(body(usage).unwrap().steps[0].usage, usage);
        }
        assert!(body(0x0900).is_none());
        assert!(body(0x0906).is_none());
        let bits: Vec<_> = (0x0900..=0x0906).map(super::super::click_bit).collect();
        assert_eq!(
            bits,
            [
                None,
                Some(1),
                Some(2),
                Some(4),
                Some(BACK),
                Some(FRONT),
                None
            ]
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

    #[test]
    fn a_running_macro_stops_when_its_own_button_changes_and_the_others_run_on() {
        static SENT: Mutex<Vec<(u16, bool)>> = Mutex::new(Vec::new());
        let toggle = |usage: u16| {
            let steps = json!([{ "usage": usage, "down": true, "delay": 60_000 }, { "usage": usage, "down": false }]);
            let body = json!({ "mode": "toggle", "delays": "after", "steps": steps });
            Arc::new(MacroBody::parse(&body).unwrap())
        };
        let engine = Engine::start(|event| SENT.lock().unwrap().push((event.usage, event.down)));
        let before = BTreeMap::from([(8, toggle(4)), (16, toggle(5))]);
        for (button, body) in &before {
            engine.press(u16::from(*button), Arc::clone(body));
        }
        let saved_again = BTreeMap::from([(8, toggle(4)), (16, toggle(5))]);
        engine.stop_changed(0, &before, &saved_again);
        engine.press(1, toggle(6));
        engine.stop_changed(0, &before, &BTreeMap::from([(16, toggle(5))]));
        engine.press(2, toggle(7));
        drop(engine);
        assert_eq!(
            *SENT.lock().unwrap(),
            [
                (4, true),
                (5, true),
                (6, true),
                (4, false),
                (7, true),
                (6, false),
                (7, false),
                (5, false),
            ]
        );
    }
}
