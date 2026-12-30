//! Changes are small, serialized operations on the latest committed note.
//! Checking an item never writes its text or touches a sibling's state.
use serde::{Deserialize, Serialize};
use std::{collections::VecDeque, fs, io::Write, path::PathBuf};
use tokio::sync::watch;
use uuid::Uuid;

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Item {
    pub id: String,
    pub text: String,
    pub checked: bool,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Color {
    Butter,
    Sage,
    Peach,
    Lilac,
    Sky,
    Paper,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Note {
    pub revision: u64,
    pub title: String,
    pub body: String,
    pub checklist: bool,
    pub color: Color,
    pub items: Vec<Item>,
}

impl Default for Note {
    fn default() -> Self {
        Self {
            revision: 0,
            title: "Shopping list".into(),
            body: String::new(),
            checklist: true,
            color: Color::Butter,
            items: vec![],
        }
    }
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Change {
    Title { was: String, text: String },
    Body { was: String, text: String },
    Checklist(bool),
    Color(Color),
    Add { lines: Vec<String> },
    Rename { id: String, was: String, text: String },
    Check { id: String, checked: bool },
    Move { id: String, before: Option<String> },
    Remove(Item),
    Restore { item: Item, before: Option<String> },
    Reset { revision: u64 },
    Clear { revision: u64 },
}

#[derive(Debug, PartialEq)]
pub enum Error {
    Invalid(&'static str),
    Conflict,
    Storage,
}

impl Error {
    pub fn message(&self) -> &'static str {
        match self {
            Self::Invalid(message) => message,
            Self::Conflict => "The note changed. Review the latest version and try again.",
            Self::Storage => "Could not save this note. Check the grain's storage.",
        }
    }
}

type Result<T> = std::result::Result<T, Error>;

fn item_text(input: &str) -> Result<String> {
    let text = input.trim();
    if text.is_empty() || text.contains(['\r', '\n']) || text.chars().count() > 500 {
        return Err(Error::Invalid("Use 1–500 characters per item."));
    }
    Ok(text.into())
}

fn replace(value: &mut String, was: String, text: String) -> Result<()> {
    if *value != was && *value != text {
        return Err(Error::Conflict);
    }
    *value = text;
    Ok(())
}

impl Note {
    fn index(&self, id: &str) -> Result<usize> {
        self.items.iter().position(|r| r.id == id).ok_or(Error::Conflict)
    }

    fn insert(&mut self, item: Item, before: Option<String>) -> Result<()> {
        let at = match before {
            Some(id) => self.index(&id)?,
            None => self.items.len(),
        };
        self.items.insert(at, item);
        Ok(())
    }

    // Only called on an uncommitted copy. An invalid paste is all-or-nothing.
    fn apply(&mut self, change: Change) -> Result<Option<String>> {
        use Change::*;
        let mut added = None;
        match change {
            Title { was, text } => {
                if text.contains(['\r', '\n']) || text.chars().count() > 160 {
                    return Err(Error::Invalid("Use up to 160 characters for the title."));
                }
                replace(&mut self.title, was, text)?;
            }
            Body { was, text } => {
                if text.chars().count() > 50000 {
                    return Err(Error::Invalid("Use up to 50,000 characters in the note."));
                }
                replace(&mut self.body, was, text)?;
            }
            Checklist(visible) => self.checklist = visible,
            Color(color) => self.color = color,
            Add { lines } => {
                if lines.is_empty() || lines.len() > 200 {
                    return Err(Error::Invalid("Add between 1 and 200 items at once."));
                }
                for line in lines {
                    let text = item_text(&line)?;
                    let key = text.to_lowercase();
                    if let Some(existing) =
                        self.items.iter_mut().find(|r| r.text.to_lowercase() == key)
                    {
                        existing.checked = false;
                        added = Some(existing.id.clone());
                    } else {
                        let id = Uuid::new_v4().to_string();
                        self.items.push(Item { id: id.clone(), text, checked: false });
                        added = Some(id);
                    }
                }
                self.checklist = true;
            }
            Rename { id, was, text } => {
                let idx = self.index(&id)?;
                replace(&mut self.items[idx].text, was, item_text(&text)?)?;
            }
            Check { id, checked } => {
                let idx = self.index(&id)?;
                self.items[idx].checked = checked;
            }
            Move { id, before } => {
                let idx = self.index(&id)?;
                let item = self.items.remove(idx);
                self.insert(item, before)?;
            }
            Remove(item) => {
                let idx = self.index(&item.id)?;
                if self.items[idx] != item {
                    return Err(Error::Conflict);
                }
                self.items.remove(idx);
            }
            Restore { mut item, before } => {
                if Uuid::parse_str(&item.id).is_err() || self.index(&item.id).is_ok() {
                    return Err(Error::Conflict);
                }
                item.text = item_text(&item.text)?;
                self.insert(item, before)?;
            }
            Reset { revision } | Clear { revision } if revision != self.revision => {
                return Err(Error::Conflict)
            }
            Reset { .. } => self.items.iter_mut().for_each(|i| i.checked = false),
            Clear { .. } => self.items.retain(|i| !i.checked),
        }
        if self.items.len() > 2000 {
            return Err(Error::Invalid("This list is full. Clear some checked items."));
        }
        Ok(added)
    }
}

#[derive(Serialize, Deserialize, Default)]
struct Saved {
    note: Note,
    // A response can get lost as a phone switches networks. A retry must
    // not reopen an item that someone checked after the first request.
    receipts: VecDeque<String>,
}

pub struct Store {
    path: PathBuf,
    saved: Saved,
    pub updates: watch::Sender<u64>,
}

impl Store {
    pub fn open(path: PathBuf) -> anyhow::Result<Self> {
        let saved: Saved = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Saved::default(),
            Err(e) => return Err(e.into()),
        };
        let updates = watch::channel(saved.note.revision).0;
        Ok(Self { saved, path, updates })
    }

    pub fn note(&self) -> &Note {
        &self.saved.note
    }

    pub fn commit(&mut self, change: Change, nonce: Option<String>) -> Result<Option<String>> {
        let mut receipts = self.saved.receipts.clone();
        if let Some(nonce) = nonce {
            if receipts.contains(&nonce) {
                return Ok(None);
            }
            receipts.push_back(nonce);
            if receipts.len() > 128 {
                receipts.pop_front();
            }
        }
        let mut note = self.saved.note.clone();
        let id = note.apply(change)?;
        note.revision += 1;
        let next = Saved { note, receipts };
        self.persist(&next).map_err(|err| {
            eprintln!("jot save: {err}");
            Error::Storage
        })?;
        self.saved = next;
        self.updates.send_replace(self.saved.note.revision);
        Ok(id)
    }

    fn persist(&self, next: &Saved) -> std::io::Result<()> {
        let temp = self.path.with_extension("tmp");
        let mut file = fs::File::create(&temp)?;
        file.write_all(&serde_json::to_vec(next)?)?;
        file.sync_all()?;
        fs::rename(temp, &self.path)?;
        if let Some(dir) = self.path.parent() {
            if let Err(e) = fs::File::open(dir).and_then(|d| d.sync_all()) {
                eprintln!("jot directory sync: {e}");
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{Change::*, *};

    fn store() -> Store {
        let file = std::env::temp_dir().join(format!("jot-{}.json", Uuid::new_v4()));
        Store::open(file).unwrap()
    }

    fn add(line: &str) -> Change {
        Add { lines: vec![line.to_owned()] }
    }

    #[test]
    fn retry_after_restart_does_not_uncheck_an_item() {
        let mut s = store();
        let nonce = Some("phone/1".to_owned());
        let id = s.commit(add("Oats"), nonce.clone()).unwrap().unwrap();
        s.commit(Check { id: id.clone(), checked: true }, None).unwrap();
        let mut s = Store::open(s.path).unwrap();
        s.commit(add("Oats"), nonce).unwrap();
        assert!(s.note().items[0].checked);
        assert_eq!(s.note().revision, 2);
        let reopened = s.commit(add(" oats "), None).unwrap().unwrap();
        assert_eq!(id, reopened);
        assert_eq!(s.note().items.len(), 1);
        assert!(!s.note().items[0].checked);
        fs::remove_file(s.path).unwrap();
    }

    #[test]
    fn independent_edits_merge_and_stale_removal_and_overwrite_fail() {
        let mut s = store();
        let id = s.commit(add("Limes"), None).unwrap().unwrap();
        let original = s.note().items[0].clone();
        s.commit(Check { id: id.clone(), checked: true }, None).unwrap();
        let rename = |text: &str| Rename { id: id.clone(), was: "Limes".into(), text: text.into() };
        s.commit(rename("6 limes"), None).unwrap();
        assert_eq!(s.commit(rename("8 limes"), None), Err(Error::Conflict));
        assert_eq!(s.commit(Remove(original), None), Err(Error::Conflict));
        assert_eq!(s.commit(Clear { revision: 2 }, None), Err(Error::Conflict));
        let row = &s.note().items[0];
        assert!(row.checked);
        assert_eq!(row.text, "6 limes");
        assert_eq!(s.note().revision, 3);
        fs::remove_file(s.path).unwrap();
    }

    #[test]
    fn paste_and_move_never_partly_apply() {
        let mut s = store();
        let id = s.commit(add("A"), None).unwrap().unwrap();
        let initial = s.note().clone();
        let paste = Add { lines: vec!["B".into(), "x".repeat(501)] };
        assert!(matches!(s.commit(paste, None), Err(Error::Invalid(_))));
        assert_eq!(s.commit(Move { id, before: Some("gone".into()) }, None), Err(Error::Conflict));
        assert_eq!(s.note(), &initial);
        assert_eq!(Store::open(s.path.clone()).unwrap().note(), &initial);
        fs::remove_file(s.path).unwrap();
    }

    #[test]
    fn list_order_survives_checking_and_switching_to_plain_notes() {
        let mut s = store();
        let a = s.commit(add("A"), None).unwrap().unwrap();
        let b = s.commit(add("B"), None).unwrap().unwrap();
        s.commit(Check { id: b.clone(), checked: true }, None).unwrap();
        s.commit(Move { id: b, before: Some(a) }, None).unwrap();
        s.commit(Checklist(false), None).unwrap();
        s.commit(Body { was: "".into(), text: "Some text".into() }, None).unwrap();
        let mut s = Store::open(s.path).unwrap();
        assert!(!s.note().checklist);
        s.commit(Checklist(true), None).unwrap();
        s.commit(Reset { revision: s.note().revision }, None).unwrap();
        assert_eq!(s.note().items[0].text, "B");
        assert!(!s.note().items[0].checked);
        assert_eq!(s.note().body, "Some text");
        fs::remove_file(s.path).unwrap();
    }

    #[test]
    fn save_failure_does_not_publish_uncommitted_state() {
        let mut s = store();
        s.path.push("missing");
        let rx = s.updates.subscribe();
        assert_eq!(s.commit(add("A"), None), Err(Error::Storage));
        assert_eq!(s.note(), &Note::default());
        assert!(!rx.has_changed().unwrap());
    }
}
