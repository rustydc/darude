//! Changes are small, serialized operations on the latest committed note.
//! Each top-level item and its sub-items form a contiguous block.
use serde::{Deserialize, Serialize};
use std::{collections::VecDeque, fs, io::Write, path::PathBuf};
use tokio::sync::watch;
use uuid::Uuid;

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Author {
    pub id: String,
    pub name: String,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Section {
    // Offline clients choose section IDs. Bind grants to this incarnation
    // even when a client recreates a deleted heading with the same ID.
    #[serde(default)]
    pub generation: u64,
    pub id: String,
    pub text: String,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Item {
    pub id: String,
    pub text: String,
    pub checked: bool,
    // Empty is the original, unsectioned list. Older rows have no author.
    #[serde(default)]
    pub section: String,
    // Empty for top-level items. Direct children always follow their parent.
    #[serde(default)]
    pub parent: String,
    #[serde(default)]
    pub added_by: Option<Author>,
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
    pub color: Color,
    #[serde(default)]
    pub sections: Vec<Section>,
    pub items: Vec<Item>,
}

impl Default for Note {
    fn default() -> Self {
        Self {
            revision: 0,
            title: "Shopping list".into(),
            body: String::new(),
            color: Color::Butter,
            sections: vec![],
            items: vec![],
        }
    }
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Change {
    Title {
        was: String,
        text: String,
    },
    Body {
        was: String,
        text: String,
    },
    Color(Color),
    Section {
        #[serde(flatten)]
        section: Section,
        #[serde(default)]
        include: std::collections::HashSet<String>,
    },
    Relabel {
        id: String,
        was: String,
        text: String,
    },
    Reorder {
        id: String,
        before: Option<String>,
    },
    Unsection {
        id: String,
        was: String,
    },
    #[serde(skip)]
    Append {
        text: String,
        section: String,
    },
    Add {
        lines: Vec<String>,
        #[serde(default)]
        section: String,
        #[serde(default)]
        parent: String,
    },
    Rename {
        id: String,
        was: String,
        text: String,
    },
    // A delegated item capability may only change its own checkbox.
    #[serde(skip)]
    CheckOne {
        id: String,
        checked: bool,
    },
    Check {
        id: String,
        checked: bool,
    },
    Move {
        id: String,
        before: Option<String>,
        #[serde(default)]
        section: String,
        #[serde(default)]
        parent: String,
    },
    Remove {
        id: String,
        text: String,
        checked: bool,
    },
    Restore {
        id: String,
    },
    Reset {
        revision: u64,
    },
    Clear {
        revision: u64,
    },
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

fn heading(text: &str) -> Result<String> {
    let text = text.trim();
    if text.is_empty() || text.contains(['\r', '\n']) || text.chars().count() > 100 {
        return Err(Error::Invalid("Use 1–100 characters for a section name."));
    }
    Ok(text.into())
}

// Only the server can supply a restored row's original author. Keep a small,
// in-memory undo history, scoped to the editor who removed the item.
#[derive(Clone)]
struct Removed {
    by: String,
    item: Item,
    children: Vec<String>,
    before: Option<String>,
}

impl Note {
    fn section_index(&self, id: &str) -> Result<usize> {
        self.sections.iter().position(|r| r.id == id).ok_or(Error::Conflict)
    }

    fn check_section(&self, id: &str) -> Result<()> {
        if !id.is_empty() {
            self.section_index(id)?;
        }
        Ok(())
    }

    fn index(&self, id: &str) -> Result<usize> {
        self.items.iter().position(|r| r.id == id).ok_or(Error::Conflict)
    }

    fn block_end(&self, index: usize) -> usize {
        let id = &self.items[index].id;
        index + 1 + self.items[index + 1..].iter().take_while(|i| i.parent == *id).count()
    }

    fn destination(&self, section: &str, parent: &str, before: Option<&str>) -> Result<usize> {
        if let Some(id) = before {
            let i = self.index(id)?;
            let next = &self.items[i];
            if next.section != section || next.parent != parent {
                return Err(Error::Conflict);
            }
            return Ok(i);
        }
        if parent.is_empty() {
            return Ok(self.items.len());
        }
        let i = self.index(parent)?;
        if self.items[i].section != section || !self.items[i].parent.is_empty() {
            return Err(Error::Conflict);
        }
        Ok(self.block_end(i))
    }

    // Also catches stale or partial section moves and a scoped checkbox
    // operation that would require changing an item outside its grant.
    fn validate_groups(&self) -> Result<()> {
        let mut root: Option<&Item> = None;
        for item in &self.items {
            if item.parent.is_empty() {
                root = Some(item);
            } else if !root.is_some_and(|r| {
                r.id == item.parent && r.section == item.section && (!r.checked || item.checked)
            }) {
                return Err(Error::Conflict);
            }
        }
        Ok(())
    }

    fn check(&mut self, index: usize, checked: bool) -> Result<()> {
        if !checked && !self.items[index].parent.is_empty() {
            let parent = self.index(&self.items[index].parent)?;
            self.items[parent].checked = false;
        }
        let end = self.block_end(index);
        for item in &mut self.items[index..end] {
            item.checked = checked;
        }
        Ok(())
    }

    // Only called on an uncommitted copy. An invalid paste is all-or-nothing.
    fn apply(
        &mut self,
        change: Change,
        author: &Author,
        undo: &mut VecDeque<Removed>,
    ) -> Result<Vec<String>> {
        use Change::*;
        let mut added = Vec::new();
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
            Color(color) => self.color = color,
            Section { mut section, mut include } => {
                if self.sections.len() >= 100 {
                    return Err(Error::Invalid("Use up to 100 sections."));
                }
                if Uuid::parse_str(&section.id).is_err() || self.section_index(&section.id).is_ok()
                {
                    return Err(Error::Conflict);
                }
                section.generation = self.revision + 1;
                section.text = heading(&section.text)?;
                // Group exactly the rows the editor saw. A concurrent move
                // must not silently pull an item out of its new section.
                for item in &mut self.items {
                    if item.section.is_empty() && include.remove(&item.id) {
                        item.section.clone_from(&section.id);
                    }
                }
                if !include.is_empty() {
                    return Err(Error::Conflict);
                }
                added.push(section.id.clone());
                self.sections.push(section);
            }
            Relabel { id, was, text } => {
                let i = self.section_index(&id)?;
                replace(&mut self.sections[i].text, was, heading(&text)?)?;
            }
            Reorder { id, before } => {
                let i = self.section_index(&id)?;
                let section = self.sections.remove(i);
                let at = match before {
                    Some(id) => self.section_index(&id)?,
                    None => self.sections.len(),
                };
                self.sections.insert(at, section);
            }
            Unsection { id, was } => {
                let i = self.section_index(&id)?;
                if self.sections[i].text != was {
                    return Err(Error::Conflict);
                }
                self.sections.remove(i);
                for item in self.items.iter_mut().filter(|r| r.section == id) {
                    item.section.clear();
                }
            }
            Append { text, section } => {
                self.check_section(&section)?;
                let text = item_text(&text)?;
                let key = text.to_lowercase();
                if !self.items.iter().any(|i| i.section == section && i.text.to_lowercase() == key)
                {
                    return self.apply(
                        Add { lines: vec![text], section, parent: String::new() },
                        author,
                        undo,
                    );
                }
            }
            Add { lines, section, parent } => {
                self.check_section(&section)?;
                if !parent.is_empty() && self.items[self.index(&parent)?].checked {
                    return Err(Error::Conflict);
                }
                if lines.is_empty() || lines.len() > 200 {
                    return Err(Error::Invalid("Add between 1 and 200 items at once."));
                }
                for line in lines {
                    let text = item_text(&line)?;
                    let key = text.to_lowercase();
                    if let Some(existing) = self.items.iter().position(|r| {
                        r.section == section && r.parent == parent && r.text.to_lowercase() == key
                    }) {
                        if self.items[existing].checked {
                            self.check(existing, false)?;
                        }
                        added.push(self.items[existing].id.clone());
                    } else {
                        let id = Uuid::new_v4().to_string();
                        let at = self.destination(&section, &parent, None)?;
                        self.items.insert(
                            at,
                            Item {
                                parent: parent.clone(),
                                id: id.clone(),
                                text,
                                checked: false,
                                section: section.clone(),
                                added_by: (!author.id.is_empty()).then(|| author.clone()),
                            },
                        );
                        added.push(id);
                    }
                }
            }
            Rename { id, was, text } => {
                let idx = self.index(&id)?;
                replace(&mut self.items[idx].text, was, item_text(&text)?)?;
            }
            Check { id, checked } => self.check(self.index(&id)?, checked)?,
            CheckOne { id, checked } => {
                let idx = self.index(&id)?;
                self.items[idx].checked = checked;
            }
            Move { id, section, before, parent } => {
                self.check_section(&section)?;
                let start = self.index(&id)?;
                let end = self.block_end(start);
                if !parent.is_empty() && end > start + 1 {
                    return Err(Error::Invalid("Move the sub-items out first."));
                }
                let mut block: Vec<_> = self.items.drain(start..end).collect();
                let at = self.destination(&section, &parent, before.as_deref())?;
                block[0].parent = parent;
                for item in &mut block {
                    item.section.clone_from(&section);
                }
                self.items.splice(at..at, block);
            }
            Remove { id, text, checked } => {
                let idx = self.index(&id)?;
                let end = self.block_end(idx);
                // Deleting one row never silently deletes someone else's work.
                let children = self.items[idx + 1..end]
                    .iter_mut()
                    .map(|child| {
                        child.parent.clear();
                        child.id.clone()
                    })
                    .collect();
                let item = self.items.remove(idx);
                if item.text != text || item.checked != checked {
                    return Err(Error::Conflict);
                }
                let before = self.items[idx..]
                    .iter()
                    .find(|r| r.section == item.section && r.parent == item.parent)
                    .map(|r| r.id.clone());
                undo.push_back(Removed { by: author.id.clone(), item, children, before });
                if undo.len() > 64 {
                    undo.pop_front();
                }
            }
            Restore { id } => {
                let idx = undo
                    .iter()
                    .position(|r| r.item.id == id && r.by == author.id)
                    .ok_or(Error::Conflict)?;
                let Removed { mut item, children, before, .. } = undo.remove(idx).unwrap();
                if self.check_section(&item.section).is_err() {
                    item.section.clear();
                }
                if !self.items.iter().any(|r| {
                    r.id == item.parent
                        && r.parent.is_empty()
                        && r.section == item.section
                        && (!r.checked || item.checked)
                }) {
                    item.parent.clear();
                }
                let before = before.filter(|id| {
                    self.items.iter().any(|r| {
                        r.id == *id && r.section == item.section && r.parent == item.parent
                    })
                });
                let at = self.destination(&item.section, &item.parent, before.as_deref())?;
                // Reattach only an intact group. Never adopt a new sibling
                // inserted by another editor during the undo window.
                let end = at + children.len();
                if !children.is_empty()
                    && self.items.get(end).is_none_or(|r| r.parent.is_empty())
                    && self.items.get(at..end).is_some_and(|rows| {
                        rows.iter().zip(&children).all(|(r, id)| {
                            r.id == *id
                                && r.parent.is_empty()
                                && r.section == item.section
                                && (!item.checked || r.checked)
                        })
                    })
                {
                    for child in &mut self.items[at..end] {
                        child.parent.clone_from(&item.id);
                    }
                }
                self.items.insert(at, item);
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
        self.validate_groups()?;
        Ok(added)
    }
}

#[derive(Serialize, Deserialize, Default)]
struct Saved {
    note: Note,
    // A response can get lost as a phone switches networks. A retry must
    // not reopen an item that someone checked after the first request.
    receipts: VecDeque<Receipt>,
}

// Retain the original row IDs on a retried paste, even after collaborators
// rename or move those rows. Only the grain issues permanent IDs because
// durable item grants are bound to them. Old string receipts remain valid.
#[derive(Clone, Serialize, Deserialize)]
#[serde(untagged)]
enum Receipt {
    Plain(String),
    Added { nonce: String, ids: Vec<String> },
}

impl Receipt {
    fn nonce(&self) -> &str {
        match self {
            Self::Plain(nonce) | Self::Added { nonce, .. } => nonce,
        }
    }
}

pub struct Store {
    path: PathBuf,
    saved: Saved,
    undo: VecDeque<Removed>,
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
        Ok(Self { saved, path, updates, undo: VecDeque::new() })
    }

    pub fn note(&self) -> &Note {
        &self.saved.note
    }

    pub fn commit(
        &mut self,
        change: Change,
        nonce: Option<String>,
        author: &Author,
    ) -> Result<Option<String>> {
        if let Some(nonce) = nonce.as_deref() {
            if let Some(ids) = self.receipt(nonce) {
                return Ok(ids.last().cloned());
            }
        }
        let mut note = self.saved.note.clone();
        let mut undo = self.undo.clone();
        let ids = note.apply(change, author, &mut undo)?;
        let id = ids.last().cloned();
        let mut receipts = self.saved.receipts.clone();
        if let Some(nonce) = nonce {
            receipts.push_back(if ids.is_empty() {
                Receipt::Plain(nonce)
            } else {
                Receipt::Added { nonce, ids }
            });
            if receipts.len() > 128 {
                receipts.pop_front();
            }
        }
        note.revision += 1;
        let next = Saved { note, receipts };
        self.persist(&next).map_err(|err| {
            eprintln!("jot save: {err}");
            Error::Storage
        })?;
        self.undo = undo;
        self.saved = next;
        self.updates.send_replace(self.saved.note.revision);
        Ok(id)
    }

    pub fn receipt(&self, nonce: &str) -> Option<&[String]> {
        self.saved.receipts.iter().rev().find(|r| r.nonce() == nonce).map(|r| match r {
            Receipt::Plain(_) => &[][..],
            Receipt::Added { ids, .. } => ids.as_slice(),
        })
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

    fn lee() -> Author {
        Author { id: "lee".into(), name: "Lee".into() }
    }

    fn add(line: &str) -> Change {
        Add { parent: String::new(), section: String::new(), lines: vec![line.to_owned()] }
    }

    #[test]
    fn subitems_travel_with_their_parent_without_crossing_sections_or_nesting_twice() {
        let mut s = store();
        let user = lee();
        let root = s.commit(add("Tacos"), None, &user).unwrap().unwrap();
        let other = s.commit(add("Dessert"), None, &user).unwrap().unwrap();
        let child = s.commit(add("Beans"), None, &user).unwrap().unwrap();
        let place = |id: &str, parent: &str, section: &str| Move {
            id: id.into(),
            parent: parent.into(),
            section: section.into(),
            before: None,
        };
        s.commit(place(&child, &root, ""), None, &user).unwrap();
        let section = Uuid::new_v4().to_string();
        let group = |include| Change::Section {
            section: super::Section { id: section.clone(), generation: 0, text: "Market".into() },
            include,
        };
        let before = s.note().clone();
        for bad in [
            place(&other, &child, ""),
            place(&root, &other, ""),
            place(&child, &child, ""),
            group([child.clone()].into()),
        ] {
            assert!(s.commit(bad, None, &user).is_err());
            assert_eq!(s.note(), &before);
        }
        s.commit(group(Default::default()), None, &user).unwrap();
        s.commit(place(&root, "", &section), None, &user).unwrap();
        assert!(s.commit(place(&other, &root, ""), None, &user).is_err());
        let mut s = Store::open(s.path).unwrap();
        let items = &s.note().items;
        assert_eq!(items[0].id, other);
        assert_eq!(items[1].id, root);
        assert_eq!(items[2].id, child);
        assert_eq!(items[2].section, section);
        assert_eq!(items[2].parent, root);
        assert_eq!(items[2].added_by, Some(user.clone()));
        s.commit(place(&child, "", &section), None, &user).unwrap();
        assert!(s.note().items[2].parent.is_empty());
        fs::remove_file(s.path).unwrap();
    }

    #[test]
    fn group_checking_reuse_and_removal_preserve_unrelated_rows() {
        let mut s = store();
        let user = lee();
        let root = s.commit(add("Picnic"), None, &user).unwrap().unwrap();
        let loose = s.commit(add("Bread"), None, &user).unwrap().unwrap();
        let groceries = || Add {
            parent: root.clone(),
            section: String::new(),
            lines: vec!["Bread".into(), "Cheese".into()],
        };
        let child = s.commit(groceries(), None, &user).unwrap().unwrap();
        assert_eq!(s.commit(groceries(), None, &user).unwrap(), Some(child.clone()));
        assert_eq!(s.note().items.len(), 4);
        let toggle = |id: &str, checked| Check { id: id.into(), checked };
        s.commit(toggle(&root, true), None, &user).unwrap();
        assert!(s.note().items[..3].iter().all(|r| r.checked));
        assert!(!s.note().items[3].checked);
        assert!(s.commit(groceries(), None, &user).is_err());
        s.commit(toggle(&child, false), None, &user).unwrap();
        assert!(!s.note().items[0].checked);
        assert!(s.note().items[1].checked);
        let remove = Remove { id: root.clone(), text: "Picnic".into(), checked: false };
        s.commit(remove, None, &user).unwrap();
        assert!(s.note().items.iter().all(|r| r.parent.is_empty()));
        s.commit(Restore { id: root.clone() }, None, &user).unwrap();
        assert!(s.note().items[1..3].iter().all(|r| r.parent == root));
        s.commit(toggle(&root, true), None, &user).unwrap();
        s.commit(Clear { revision: s.note().revision }, None, &user).unwrap();
        assert_eq!(s.note().items.len(), 1);
        assert_eq!(s.note().items[0].id, loose);
        fs::remove_file(s.path).unwrap();
    }

    #[test]
    fn legacy_rows_have_no_invented_author() {
        let path = store().path;
        fs::write(
            &path,
            r#"{"note":{"revision":3,"title":"Groceries","body":"","checklist":true,
            "color":"sage","items":[{"id":"a","text":"Basil","checked":true}]},"receipts":[]}"#,
        )
        .unwrap();
        let mut s = Store::open(path).unwrap();
        assert!(s.note().sections.is_empty());
        s.commit(add("Basil"), None, &lee()).unwrap();
        assert_eq!(s.note().items[0].added_by, None);
        assert!(s.note().items[0].section.is_empty());
        let change = serde_json::from_str(
            r#"{"add":{"lines":["Garlic"],"added_by":{"id":"fake","name":"Fake"}}}"#,
        )
        .unwrap();
        s.commit(change, None, &lee()).unwrap();
        let s = Store::open(s.path).unwrap();
        assert_eq!(s.note().items[1].added_by, Some(lee()));
        fs::remove_file(s.path).unwrap();
    }

    #[test]
    fn section_changes_are_atomic_and_preserve_authors() {
        let mut s = store();
        let sam = Author { id: "sam".into(), name: "Sam".into() };
        let id = s.commit(add("Milk"), None, &lee()).unwrap().unwrap();
        let store_id = Uuid::new_v4().to_string();
        let group = |section_id: String| Change::Section {
            section: super::Section { generation: 0, id: section_id, text: "Market".into() },
            include: [id.clone()].into(),
        };
        s.commit(group(store_id.clone()), None, &sam).unwrap();
        let change =
            Change::Relabel { id: store_id.clone(), was: "Market".into(), text: "Dairy".into() };
        s.commit(change, None, &sam).unwrap();
        assert_eq!(s.commit(group(Uuid::new_v4().to_string()), None, &lee()), Err(Error::Conflict));
        let stale = Unsection { id: store_id.clone(), was: "Market".into() };
        assert_eq!(s.commit(stale, None, &lee()), Err(Error::Conflict));
        let other = s.commit(add("Milk"), None, &sam).unwrap().unwrap();
        assert_ne!(id, other);
        let bad_move = Move {
            parent: String::new(),
            id: other,
            section: String::new(),
            before: Some(id.clone()),
        };
        assert_eq!(s.commit(bad_move, None, &sam), Err(Error::Conflict));
        s.commit(Remove { id: id.clone(), text: "Milk".into(), checked: false }, None, &sam)
            .unwrap();
        assert_eq!(s.commit(Restore { id: id.clone() }, None, &lee()), Err(Error::Conflict));
        s.commit(Restore { id: id.clone() }, None, &sam).unwrap();
        let mut s = Store::open(s.path).unwrap();
        assert_eq!(s.note().sections.len(), 1);
        let row = &s.note().items[s.note().index(&id).unwrap()];
        assert_eq!(row.section, store_id);
        assert_eq!(row.added_by, Some(lee()));
        s.commit(Unsection { id: store_id.clone(), was: "Dairy".into() }, None, &lee()).unwrap();
        assert!(s.note().items.iter().all(|r| r.section.is_empty()));
        assert_eq!(s.note().items.len(), 2);
        let stale_add =
            Add { parent: String::new(), lines: vec!["Bread".into()], section: store_id };
        assert_eq!(s.commit(stale_add, None, &lee()), Err(Error::Conflict));
        fs::remove_file(s.path).unwrap();
    }

    #[test]
    fn retry_after_restart_does_not_uncheck_an_item() {
        let mut s = store();
        let nonce = Some("phone/1".to_owned());
        let id = s.commit(add("Oats"), nonce.clone(), &lee()).unwrap().unwrap();
        s.commit(Check { id: id.clone(), checked: true }, None, &lee()).unwrap();
        let mut s = Store::open(s.path).unwrap();
        s.commit(add("Oats"), nonce, &lee()).unwrap();
        assert!(s.note().items[0].checked);
        assert_eq!(s.note().revision, 2);
        let reopened = s.commit(add(" oats "), None, &lee()).unwrap().unwrap();
        assert_eq!(id, reopened);
        assert_eq!(s.note().items.len(), 1);
        assert!(!s.note().items[0].checked);
        fs::remove_file(s.path).unwrap();
    }

    #[test]
    fn retried_paste_returns_canonical_ids_after_rename_and_restart() {
        let mut s = store();
        let old = s.commit(add("Milk"), None, &lee()).unwrap().unwrap();
        let paste = || Add {
            parent: String::new(),
            lines: vec!["milk".into(), "Eggs".into()],
            section: String::new(),
        };
        let last = s.commit(paste(), Some("user/1".into()), &lee()).unwrap().unwrap();
        let change = Rename { id: last.clone(), was: "Eggs".into(), text: "Large eggs".into() };
        s.commit(change, None, &lee()).unwrap();
        let mut s = Store::open(s.path).unwrap();
        s.commit(paste(), Some("user/1".into()), &lee()).unwrap();
        assert_eq!(s.receipt("user/1").unwrap(), &[old, last]);
        assert_eq!(s.note().items.len(), 2);
        assert_eq!(s.note().revision, 3);
        fs::remove_file(s.path).unwrap();
    }

    #[test]
    fn independent_edits_merge_and_stale_removal_and_overwrite_fail() {
        let mut s = store();
        let id = s.commit(add("Limes"), None, &lee()).unwrap().unwrap();
        let original = s.note().items[0].clone();
        s.commit(Check { id: id.clone(), checked: true }, None, &lee()).unwrap();
        let rename = |text: &str| Rename { id: id.clone(), was: "Limes".into(), text: text.into() };
        s.commit(rename("6 limes"), None, &lee()).unwrap();
        assert_eq!(s.commit(rename("8 limes"), None, &lee()), Err(Error::Conflict));
        assert_eq!(
            s.commit(
                Remove { id: original.id, text: original.text, checked: original.checked },
                None,
                &lee()
            ),
            Err(Error::Conflict)
        );
        assert_eq!(s.commit(Clear { revision: 2 }, None, &lee()), Err(Error::Conflict));
        let row = &s.note().items[0];
        assert!(row.checked);
        assert_eq!(row.text, "6 limes");
        assert_eq!(s.note().revision, 3);
        fs::remove_file(s.path).unwrap();
    }

    #[test]
    fn paste_and_move_never_partly_apply() {
        let mut s = store();
        let id = s.commit(add("A"), None, &lee()).unwrap().unwrap();
        let initial = s.note().clone();
        let paste = Add {
            parent: String::new(),
            section: String::new(),
            lines: vec!["B".into(), "x".repeat(501)],
        };
        assert!(matches!(s.commit(paste, None, &lee()), Err(Error::Invalid(_))));
        assert_eq!(
            s.commit(
                Move {
                    parent: String::new(),
                    section: String::new(),
                    id,
                    before: Some("gone".into())
                },
                None,
                &lee()
            ),
            Err(Error::Conflict)
        );
        assert_eq!(s.note(), &initial);
        assert_eq!(Store::open(s.path.clone()).unwrap().note(), &initial);
        fs::remove_file(s.path).unwrap();
    }

    #[test]
    fn note_text_and_list_order_survive_restart() {
        let mut s = store();
        let a = s.commit(add("A"), None, &lee()).unwrap().unwrap();
        let b = s.commit(add("B"), None, &lee()).unwrap().unwrap();
        s.commit(Check { id: b.clone(), checked: true }, None, &lee()).unwrap();
        s.commit(
            Move { parent: String::new(), section: String::new(), id: b, before: Some(a) },
            None,
            &lee(),
        )
        .unwrap();
        s.commit(Body { was: "".into(), text: "Some text".into() }, None, &lee()).unwrap();
        let mut s = Store::open(s.path).unwrap();
        s.commit(Reset { revision: s.note().revision }, None, &lee()).unwrap();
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
        assert_eq!(s.commit(add("A"), None, &lee()), Err(Error::Storage));
        assert_eq!(s.note(), &Note::default());
        assert!(!rx.has_changed().unwrap());
    }
}
