use std::{fs, io::ErrorKind, path::Path, time::UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::{buttons::player::Mode, config::write_atomically, local_targets::invalid};

pub const FILE: &str = "shared-macros.json";
const MAX_MACROS: usize = 500;
const MAX_STEPS: usize = 1000;
const MAX_DELAY_MS: u32 = 60_000;

pub type Entry = Map<String, Value>;

#[derive(Debug, Deserialize, Serialize)]
pub struct MacroStep {
    key: String,
    down: bool,
    delay: u32,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct MacroPayload {
    name: String,
    mode: Mode,
    steps: Vec<MacroStep>,
    #[serde(default)]
    hold: Vec<MacroStep>,
    #[serde(default)]
    release: Vec<MacroStep>,
}

#[derive(Debug, PartialEq, Serialize)]
pub struct SharedList {
    list: String,
    clicks: bool,
    macros: Vec<Entry>,
}

#[derive(Default, Deserialize, Serialize)]
struct Contents {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    list: Option<String>,
    #[serde(default)]
    macros: Vec<Entry>,
    #[serde(default)]
    used: Map<String, Value>,
    #[serde(default)]
    last_id: u64,
    #[serde(flatten)]
    other: Map<String, Value>,
}

impl Contents {
    fn read(path: &Path) -> Result<Self> {
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => {
                return Err(error).with_context(|| format!("could not read {}", path.display()));
            }
        };
        serde_json::from_slice(&bytes)
            .with_context(|| format!("could not parse {}", path.display()))
    }

    fn write(&mut self, path: &Path) -> Result<()> {
        if self.list.is_none() {
            self.list = Some(UNIX_EPOCH.elapsed()?.as_nanos().to_string());
        }
        write_atomically(path, &serde_json::to_vec_pretty(self)?)
    }

    fn find(&self, uid: &str) -> Option<usize> {
        let mut entries = self.macros.iter();
        entries
            .position(|entry| uid_of(entry) == Some(uid))
            .or_else(|| {
                self.macros.iter().position(|entry| {
                    uid_of(entry).is_none()
                        && entry.get("id").map(Value::to_string).as_deref() == Some(uid)
                })
            })
    }
}

fn uid_of(entry: &Entry) -> Option<&str> {
    entry.get("uid").and_then(Value::as_str)
}

fn check_uid(uid: &str) -> Result<()> {
    let allowed = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'-';
    if !(1..=64).contains(&uid.len()) || !uid.bytes().all(allowed) {
        return invalid("a macro id must be 1 to 64 letters, digits or hyphens");
    }
    Ok(())
}

fn check_payload(payload: &MacroPayload) -> Result<()> {
    if payload.name.chars().count() > 100 {
        return invalid("a macro name can have at most 100 characters");
    }
    let parts = [&payload.steps, &payload.hold, &payload.release];
    if parts.iter().map(|part| part.len()).sum::<usize>() > MAX_STEPS {
        return invalid("a macro can have at most 1000 steps");
    }
    for step in parts.into_iter().flatten() {
        if !(1..=20).contains(&step.key.len())
            || !step
                .key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b' ')
        {
            return invalid("a macro key must be 1 to 20 letters, digits or spaces");
        }
        if step.delay > MAX_DELAY_MS {
            return invalid("a macro delay can be at most 60000 ms");
        }
    }
    Ok(())
}

pub fn list(path: &Path) -> Result<SharedList> {
    let mut contents = Contents::read(path)?;
    if contents.list.is_none() {
        contents.write(path)?;
    }
    Ok(SharedList {
        list: contents.list.unwrap_or_default(),
        clicks: true,
        macros: contents.macros,
    })
}

pub fn put(path: &Path, uid: &str, payload: &MacroPayload) -> Result<Entry> {
    check_uid(uid)?;
    check_payload(payload)?;
    let mut contents = Contents::read(path)?;
    let index = match contents.find(uid) {
        Some(index) => index,
        None => {
            if contents.macros.len() >= MAX_MACROS {
                return invalid("at most 500 macros can be saved");
            }
            let ids = contents.macros.iter().filter_map(|entry| entry.get("id"));
            let highest = ids.filter_map(Value::as_u64).max().unwrap_or(0);
            contents.last_id = highest
                .max(contents.last_id)
                .checked_add(1)
                .context("the macro list has no free id left")?;
            contents.macros.push(Entry::from_iter([
                ("id".to_owned(), contents.last_id.into()),
                ("uid".to_owned(), uid.into()),
            ]));
            contents.macros.len() - 1
        }
    };
    let entry = &mut contents.macros[index];
    if let Value::Object(fields) = serde_json::to_value(payload)? {
        entry.extend(fields);
    }
    entry.insert("delays".to_owned(), "after".into());
    let stored = entry.clone();
    contents.write(path)?;
    Ok(stored)
}

pub fn remove(path: &Path, uid: &str) -> Result<()> {
    check_uid(uid)?;
    let mut contents = Contents::read(path)?;
    let Some(index) = contents.find(uid) else {
        return Ok(());
    };
    let id = contents.macros.remove(index).remove("id");
    contents.used.retain(|_, used| id.as_ref() != Some(&*used));
    contents.write(path)
}

#[cfg(test)]
mod tests {
    use std::{
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
    };

    use serde_json::json;

    use super::*;
    use crate::local_targets::InvalidInput;

    struct TempFile(PathBuf);

    impl TempFile {
        fn empty() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "bridge-shared-macros-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir.join(FILE))
        }

        fn with(contents: &Value) -> Self {
            let file = Self::empty();
            fs::write(&file.0, contents.to_string()).unwrap();
            file
        }

        fn json(&self) -> Value {
            serde_json::from_slice(&fs::read(&self.0).unwrap()).unwrap()
        }
    }

    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(self.0.parent().unwrap());
        }
    }

    fn payload(name: &str) -> MacroPayload {
        serde_json::from_value(json!({
            "name": name, "mode": "hold",
            "steps": [{"key": "L", "down": true, "delay": 20}, {"key": "Wait", "down": true, "delay": 500}],
        }))
        .unwrap()
    }

    fn desktop_file() -> Value {
        json!({
            "macros": [
                {"id": 7, "name": "Desktop", "mode": "once", "delays": "after", "steps": [], "color": "red"},
                {"id": 8, "uid": "web-8", "name": "Web", "mode": "once", "delays": "after", "steps": []},
            ],
            "used": {"046d:c54f/1/3": 7, "046d:c54f/1/4": 8, "046d:c54f/2/3": 7},
            "last_id": 11,
            "folders": ["games"],
        })
    }

    #[test]
    fn a_new_macro_gets_the_next_number_in_a_new_file() {
        let file = TempFile::empty();
        let fresh = list(&file.0).unwrap();
        assert!(fresh.macros.is_empty());
        let stored = put(&file.0, "0f9c-1", &payload("Reload")).unwrap();
        let expected = json!({
            "id": 1, "uid": "0f9c-1", "name": "Reload", "mode": "hold", "delays": "after",
            "steps": [{"key": "L", "down": true, "delay": 20}, {"key": "Wait", "down": true, "delay": 500}],
            "hold": [], "release": [],
        });
        assert_eq!(Value::Object(stored.clone()), expected);
        assert_eq!(
            file.json(),
            json!({"list": fresh.list, "macros": [expected], "used": {}, "last_id": 1})
        );
        let expected = SharedList {
            clicks: true,
            macros: vec![stored],
            ..fresh
        };
        assert_eq!(list(&file.0).unwrap(), expected);
    }

    #[test]
    fn a_lost_or_rebuilt_file_is_another_list() {
        let file = TempFile::empty();
        put(&file.0, "a", &payload("A")).unwrap();
        let first = list(&file.0).unwrap();
        assert_eq!(list(&file.0).unwrap(), first);
        fs::remove_file(&file.0).unwrap();
        let second = list(&file.0).unwrap();
        assert_ne!(second.list, first.list);
        assert_eq!(list(&file.0).unwrap(), second);
    }

    #[test]
    fn the_next_number_is_above_every_id_and_the_last_one_given() {
        let file = TempFile::with(&desktop_file());
        assert_eq!(put(&file.0, "a", &payload("A")).unwrap()["id"], 12);
        assert_eq!(file.json()["last_id"], 12);

        let mut behind = desktop_file();
        behind["last_id"] = 2.into();
        let file = TempFile::with(&behind);
        assert_eq!(put(&file.0, "a", &payload("A")).unwrap()["id"], 9);
        assert_eq!(file.json()["last_id"], 9);
    }

    #[test]
    fn a_macro_is_replaced_by_its_uid_or_by_its_number_without_one() {
        let file = TempFile::with(&desktop_file());
        let by_uid = put(&file.0, "web-8", &payload("Web 2")).unwrap();
        assert_eq!(
            (&by_uid["id"], &by_uid["uid"]),
            (&json!(8), &json!("web-8"))
        );
        let by_number = put(&file.0, "7", &payload("Desktop 2")).unwrap();
        assert_eq!(by_number["id"], 7);
        assert_eq!(by_number["color"], "red");
        assert!(!by_number.contains_key("uid"));

        let mut expected = desktop_file();
        expected["macros"][0] = by_number.into();
        expected["macros"][1] = by_uid.into();
        expected["list"] = file.json()["list"].clone();
        assert_eq!(file.json(), expected);

        let added = put(&file.0, "8", &payload("Not number 8")).unwrap();
        assert_eq!((&added["id"], &added["uid"]), (&json!(12), &json!("8")));
    }

    #[test]
    fn deleting_a_macro_takes_it_off_its_buttons_and_leaves_the_rest() {
        let file = TempFile::with(&desktop_file());
        remove(&file.0, "7").unwrap();
        let mut expected = desktop_file();
        expected["macros"].as_array_mut().unwrap().remove(0);
        expected["used"] = json!({"046d:c54f/1/4": 8});
        expected["list"] = file.json()["list"].clone();
        assert_eq!(file.json(), expected);

        remove(&file.0, "7").unwrap();
        assert_eq!(file.json(), expected);

        let missing = TempFile::empty();
        remove(&missing.0, "7").unwrap();
        assert!(!missing.0.exists());
    }

    #[test]
    fn a_file_that_cannot_be_read_is_reported_and_never_overwritten() {
        for broken in ["", "{nope", "[]", r#"{"macros":{}}"#, r#"{"macros":[1]}"#] {
            let file = TempFile::empty();
            fs::write(&file.0, broken).unwrap();
            for error in [
                list(&file.0).unwrap_err(),
                put(&file.0, "a", &payload("A")).unwrap_err(),
                remove(&file.0, "a").unwrap_err(),
            ] {
                assert!(error.downcast_ref::<InvalidInput>().is_none(), "{broken}");
            }
            assert_eq!(fs::read_to_string(&file.0).unwrap(), broken);
        }
    }

    #[test]
    fn a_macro_with_mouse_clicks_is_stored_under_the_names_desktop_uses() {
        let file = TempFile::empty();
        let clicks: MacroPayload = serde_json::from_value(json!({
            "name": "Clicks",
            "mode": "once",
            "steps": [{"key": "Mouse Left", "down": true, "delay": 20}, {"key": "Mouse Left", "down": false, "delay": 0}],
        }))
        .unwrap();
        put(&file.0, "a", &clicks).unwrap();
        let shared = list(&file.0).unwrap();
        assert!(shared.clicks);
        assert_eq!(shared.macros[0]["steps"][0]["key"], "Mouse Left");
    }

    #[test]
    fn input_over_the_limits_is_refused_without_writing() {
        let file = TempFile::empty();
        let refused = |uid: &str, payload: &MacroPayload| {
            let error = put(&file.0, uid, payload).unwrap_err();
            assert!(error.downcast_ref::<InvalidInput>().is_some(), "{error}");
            assert!(!file.0.exists());
        };
        for uid in ["", "a/b", "a_b", "\u{e4}", &"a".repeat(65)] {
            refused(uid, &payload("A"));
            assert!(remove(&file.0, uid).is_err());
        }
        refused("a", &payload(&"\u{e4}".repeat(101)));
        for (key, delay) in [("", 0), ("Num +", 0), (&"A".repeat(21), 0), ("A", 60_001)] {
            let mut long = payload("A");
            long.release = vec![MacroStep {
                key: key.into(),
                down: true,
                delay,
            }];
            refused("a", &long);
        }
        let mut long = payload("A");
        let step = || MacroStep {
            key: "A".into(),
            down: true,
            delay: 60_000,
        };
        long.hold = (0..999).map(|_| step()).collect();
        refused("a", &long);
        long.hold.pop();
        put(&file.0, &"a".repeat(64), &long).unwrap();

        let full: Vec<Value> = (1..=500)
            .map(|id| json!({"id": id, "name": "", "delays": "after", "steps": []}))
            .collect();
        let file = TempFile::with(&json!({"macros": full, "last_id": 500}));
        let error = put(&file.0, "a", &payload("A")).unwrap_err();
        assert!(error.downcast_ref::<InvalidInput>().is_some());
        put(&file.0, "500", &payload("A")).unwrap();
    }
}
