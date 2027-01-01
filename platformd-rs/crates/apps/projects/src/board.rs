//! A board is a single ordered document. Both front ends submit small operations
//! against the latest state. Publish a revision only after the durable rename.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, VecDeque},
    fs,
    io::Write,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::sync::watch;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Actor {
    pub id: String,
    pub name: String,
    pub via_api: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Column {
    pub id: u64,
    pub title: String,
    pub done: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Step {
    pub id: u64,
    pub text: String,
    pub checked: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Comment {
    pub id: u64,
    pub text: String,
    pub author: String,
    pub at: u64,
    pub via_api: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Card {
    pub id: u64,
    pub version: u64,
    pub list: u64,
    pub title: String,
    pub notes: String,
    pub due: String,
    pub labels: String,
    pub assignee: String,
    pub creator: String,
    pub archived: bool,
    pub steps: Vec<Step>,
    pub comments: Vec<Comment>,
}

impl Card {
    pub fn matches(&self, query: &str) -> bool {
        query.is_empty()
            || self.title.to_lowercase().contains(query)
            || self.notes.to_lowercase().contains(query)
            || self.labels.to_lowercase().contains(query)
            || self.steps.iter().any(|s| s.text.to_lowercase().contains(query))
            || self.comments.iter().any(|c| c.text.to_lowercase().contains(query))
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Event {
    pub revision: u64,
    pub at: u64,
    pub author: String,
    pub via_api: bool,
    pub action: String,
    pub title: String,
    pub card: u64,
    pub assigned_to: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Board {
    pub revision: u64,
    pub title: String,
    pub lists: Vec<Column>,
    pub cards: Vec<Card>,
    pub people: BTreeMap<String, String>,
    pub activity: VecDeque<Event>,
}

impl Default for Board {
    fn default() -> Self {
        Self {
            revision: 0,
            title: "My project".into(),
            lists: vec![
                Column { id: 1, title: "To do".into(), done: false },
                Column { id: 2, title: "In progress".into(), done: false },
                Column { id: 3, title: "Done".into(), done: true },
            ],
            cards: vec![],
            people: Default::default(),
            activity: Default::default(),
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fields {
    pub title: Option<String>,
    pub notes: Option<String>,
    pub labels: Option<String>,
    pub due: Option<String>,
    pub assignee: Option<String>,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(tag = "op", rename_all = "camelCase", deny_unknown_fields)]
pub enum Change {
    Rename { list: u64, current: String, title: String },
    AddList { title: String },
    ShiftList { list: u64, left: bool },
    RemoveList { list: u64, current: String },
    Add { list: u64, fields: Fields },
    Update { id: u64, version: u64, fields: Fields },
    Move { id: u64, version: u64, list: u64, before: u64 },
    Archive { id: u64, version: u64, archived: bool },
    AddStep { id: u64, text: String },
    SetStep { id: u64, step: u64, checked: bool },
    RemoveStep { id: u64, step: u64, checked: bool },
    Comment { id: u64, text: String },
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
            Self::Invalid(msg) => msg,
            Self::Conflict => "This item changed. Review the latest version before trying again.",
            Self::Storage => "Could not save the project. Check the grain’s storage.",
        }
    }
}
type Result<T> = std::result::Result<T, Error>;
use Error::{Conflict, Invalid};

fn short(text: &str, max: usize) -> Result<String> {
    let value = text.trim();
    if value.is_empty() || value.contains(['\r', '\n']) || value.chars().count() > max {
        return Err(Invalid("Enter a shorter, nonempty single line."));
    }
    Ok(value.into())
}

pub fn date(s: &str) -> Result<()> {
    if !s.is_empty()
        && (s.len() != 10
            || s.starts_with("0000")
            || !chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").is_ok_and(|d| d.to_string() == s))
    {
        return Err(Invalid("Use a real date in YYYY-MM-DD format."));
    }
    Ok(())
}

fn labels(s: &str) -> Result<String> {
    let mut result: Vec<String> = vec![];
    for name in s.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        if !result.iter().any(|x| x.eq_ignore_ascii_case(name)) {
            result.push(short(name, 32)?);
        }
    }
    if result.len() > 8 {
        return Err(Invalid("Use up to eight labels."));
    }
    Ok(result.join(", "))
}

impl Board {
    fn column(&self, id: u64) -> Result<usize> {
        self.lists.iter().position(|l| l.id == id).ok_or(Conflict)
    }
    fn index(&self, id: u64) -> Result<usize> {
        self.cards.iter().position(|c| c.id == id).ok_or(Conflict)
    }
    fn active(&self, id: u64) -> Result<usize> {
        let i = self.index(id)?;
        if self.cards[i].archived {
            return Err(Invalid("Restore the card first."));
        }
        Ok(i)
    }
    fn list_title(&self, title: &str, except: u64) -> Result<String> {
        let title = short(title, 80)?;
        if self.lists.iter().any(|l| l.id != except && l.title.eq_ignore_ascii_case(&title)) {
            return Err(Invalid("A list already has that name."));
        }
        Ok(title)
    }

    fn fields(
        &mut self,
        i: usize,
        fields: Fields,
        people: &BTreeMap<String, String>,
        event: &mut Event,
    ) -> Result<()> {
        let card = &mut self.cards[i];
        if let Some(value) = fields.title {
            card.title = short(&value, 180)?
        }
        if card.title.is_empty() {
            return Err(Invalid("Enter a card title."));
        }
        if let Some(value) = fields.notes {
            if value.chars().count() > 16000 {
                return Err(Invalid("Use up to 16,000 characters in notes."));
            }
            card.notes = value;
        }
        if let Some(value) = fields.labels {
            card.labels = labels(&value)?
        }
        if let Some(value) = fields.due {
            date(&value)?;
            card.due = value
        }
        if let Some(id) = fields.assignee {
            if id != card.assignee {
                if !id.is_empty() {
                    let name = people.get(&id).ok_or(Invalid("Choose a known collaborator."))?;
                    self.people.insert(id.clone(), name.clone());
                    event.assigned_to = id.clone();
                }
                card.assignee = id;
            }
        }
        card.version = event.revision;
        event.card = card.id;
        Ok(())
    }

    // Card version guards its fields and position. Comments and individual
    // checklist operations commute with edits to those fields.
    fn apply(
        &mut self,
        change: Change,
        actor: &Actor,
        people: &BTreeMap<String, String>,
    ) -> Result<u64> {
        use Change::*;
        let rev = self.revision + 1;
        let at =
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
        let mut e = Event {
            revision: rev,
            author: actor.id.clone(),
            at,
            via_api: actor.via_api,
            ..Default::default()
        };
        self.people.insert(actor.id.clone(), actor.name.clone());
        let mut result = rev;
        e.action = match change {
            Rename { list, current, title } => {
                if list == 0 {
                    if self.title != current {
                        return Err(Conflict);
                    }
                    self.title = short(&title, 100)?;
                    e.title = self.title.clone();
                    "renamed the project to".into()
                } else {
                    let i = self.column(list)?;
                    if self.lists[i].title != current {
                        return Err(Conflict);
                    }
                    self.lists[i].title = self.list_title(&title, list)?;
                    e.title = self.lists[i].title.clone();
                    format!("renamed {current} to")
                }
            }
            AddList { title } => {
                if self.lists.len() >= 24 {
                    return Err(Invalid("Use up to 24 lists."));
                }
                e.title = self.list_title(&title, 0)?;
                result = rev + 3;
                self.lists.insert(
                    self.lists.len() - 1,
                    Column { id: result, title: e.title.clone(), done: false },
                );
                "added list".into()
            }
            ShiftList { list, left } => {
                let i = self.column(list)?;
                let j = if left { i.checked_sub(1).ok_or(Conflict)? } else { i + 1 };
                if i >= self.lists.len() - 1 || j >= self.lists.len() - 1 {
                    return Err(Invalid("The completion list stays last."));
                }
                e.title = self.lists[i].title.clone();
                self.lists.swap(i, j);
                "reordered list".into()
            }
            RemoveList { list, current } => {
                let i = self.column(list)?;
                if self.lists[i].title != current {
                    return Err(Conflict);
                }
                if self.lists.len() <= 2
                    || self.lists[i].done
                    || self.cards.iter().any(|c| c.list == list)
                {
                    return Err(Invalid("Keep one open list and the completion list. Move all cards, including archived cards, before removing a list."));
                }
                e.title = self.lists.remove(i).title;
                "removed list".into()
            }
            Add { list, fields } => {
                if self.cards.len() >= 2000 {
                    return Err(Invalid("This project already has 2,000 cards."));
                }
                let i = if list == 0 { 0 } else { self.column(list)? };
                let column = &self.lists[i];
                let action = format!("added to {}", column.title);
                self.cards.push(Card {
                    id: rev,
                    list: column.id,
                    creator: actor.id.clone(),
                    ..Default::default()
                });
                self.fields(self.cards.len() - 1, fields, people, &mut e)?;
                action
            }
            Update { id, version, fields } => {
                let i = self.active(id)?;
                if self.cards[i].version != version {
                    return Err(Conflict);
                }
                self.fields(i, fields, people, &mut e)?;
                "updated".into()
            }
            Move { id, version, list, before } => {
                let i = self.active(id)?;
                if self.cards[i].version != version {
                    return Err(Conflict);
                }
                let col = self.column(list)?;
                let mut card = self.cards.remove(i);
                let at = if before == 0 {
                    self.cards.len()
                } else {
                    let j = self.active(before)?;
                    if self.cards[j].list != list {
                        return Err(Conflict);
                    }
                    j
                };
                let action = if card.list == list {
                    "reordered".into()
                } else {
                    format!("moved to {}", self.lists[col].title)
                };
                card.list = list;
                card.version = rev;
                e.card = id;
                self.cards.insert(at, card);
                action
            }
            Archive { id, version, archived } => {
                let i = self.index(id)?;
                let card = &mut self.cards[i];
                if card.version != version {
                    return Err(Conflict);
                }
                card.archived = archived;
                card.version = rev;
                e.card = id;
                if archived { "archived" } else { "restored" }.into()
            }
            AddStep { id, text } => {
                let i = self.active(id)?;
                if self.cards[i].steps.len() >= 100 {
                    return Err(Invalid("Use up to 100 checklist items."));
                }
                self.cards[i].steps.push(Step {
                    id: rev,
                    text: short(&text, 300)?,
                    checked: false,
                });
                e.card = id;
                "added a step to".into()
            }
            SetStep { id, step, checked } => {
                let i = self.active(id)?;
                let row = self.cards[i].steps.iter_mut().find(|s| s.id == step).ok_or(Conflict)?;
                row.checked = checked;
                e.card = id;
                if checked { "checked a step on" } else { "reopened a step on" }.into()
            }
            RemoveStep { id, step, checked } => {
                let i = self.active(id)?;
                let steps = &mut self.cards[i].steps;
                let j = steps
                    .iter()
                    .position(|s| s.id == step && s.checked == checked)
                    .ok_or(Conflict)?;
                steps.remove(j);
                e.card = id;
                "removed a step from".into()
            }
            Comment { id, text } => {
                let i = self.active(id)?;
                let comments = &mut self.cards[i].comments;
                if comments.len() >= 500 || text.trim().is_empty() || text.chars().count() > 4000 {
                    return Err(Invalid("Use 1–4,000 characters and up to 500 comments per card."));
                }
                comments.push(crate::board::Comment {
                    id: rev,
                    text: text.trim().into(),
                    author: actor.id.clone(),
                    at,
                    via_api: actor.via_api,
                });
                e.card = id;
                "commented on".into()
            }
        };
        if e.card != 0 {
            e.title = self.cards[self.index(e.card)?].title.clone();
        }
        self.revision = rev;
        self.activity.push_back(e);
        if self.activity.len() > 300 {
            self.activity.pop_front();
        }
        Ok(result)
    }
}

#[derive(Serialize, Deserialize, Clone)]
struct Receipt {
    user: String,
    nonce: String,
    digest: [u8; 32],
    result: u64,
}
#[derive(Serialize, Deserialize, Default, Clone)]
struct Saved {
    board: Board,
    receipts: VecDeque<Receipt>,
}

pub struct Store {
    saved: Saved,
    path: PathBuf,
    pub updates: watch::Sender<u64>,
    // Editors can be assigned as soon as they visit. Persist only actual
    // participants in the project, never a directory of all Darude users.
    editors: BTreeMap<String, String>,
}
impl Store {
    pub fn open(path: PathBuf) -> anyhow::Result<Self> {
        let saved: Saved = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Saved::default(),
            Err(e) => return Err(e.into()),
        };
        let updates = watch::channel(saved.board.revision).0;
        Ok(Self { saved, path, updates, editors: Default::default() })
    }
    pub fn board(&self) -> &Board {
        &self.saved.board
    }
    pub fn visit(&mut self, actor: &Actor) {
        self.editors.insert(actor.id.clone(), actor.name.clone());
    }
    pub fn people(&self) -> BTreeMap<String, String> {
        let mut names = self.board().people.clone();
        names.extend(self.editors.clone());
        names
    }

    pub fn commit(&mut self, change: Change, nonce: String, actor: &Actor) -> Result<u64> {
        if actor.id.is_empty() || nonce.trim().is_empty() || nonce.len() > 128 {
            return Err(Invalid("Use a unique request nonce of up to 128 bytes."));
        }
        let digest: [u8; 32] =
            Sha256::digest(serde_json::to_vec(&change).map_err(|_| Error::Storage)?).into();
        if let Some(r) = self.saved.receipts.iter().find(|r| r.user == actor.id && r.nonce == nonce)
        {
            return if r.digest == digest {
                Ok(r.result)
            } else {
                Err(Invalid("This nonce was already used for a different edit."))
            };
        }
        self.visit(actor);
        let mut next = self.saved.clone();
        let result = next.board.apply(change, actor, &self.people())?;
        next.receipts.push_back(Receipt { user: actor.id.clone(), nonce, digest, result });
        if next.receipts.len() > 256 {
            next.receipts.pop_front();
        }
        let bytes = serde_json::to_vec(&next).map_err(|_| Error::Storage)?;
        if bytes.len() > 8 * 1024 * 1024 {
            return Err(Invalid("The project has reached 8 MiB."));
        }
        self.persist(&bytes).map_err(|_| Error::Storage)?;
        self.saved = next;
        self.updates.send_replace(self.board().revision);
        Ok(result)
    }

    fn persist(&self, bytes: &[u8]) -> std::io::Result<()> {
        let temp = self.path.with_extension("tmp");
        let mut file = fs::File::create(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(temp, &self.path)?;
        if let Some(dir) = self.path.parent() {
            if let Err(e) = fs::File::open(dir).and_then(|d| d.sync_all()) {
                eprintln!("project directory sync: {e}")
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Change::{Add, AddList, AddStep, Archive, Move, RemoveList, SetStep, Update},
        *,
    };

    fn actor(id: &str) -> Actor {
        Actor { id: id.into(), name: id.to_uppercase(), via_api: id == "agent" }
    }
    fn add(title: &str) -> Change {
        Add { list: 1, fields: Fields { title: Some(title.into()), ..Default::default() } }
    }
    fn store() -> Store {
        let file = std::env::temp_dir().join(format!("projects-{}.json", uuid::Uuid::new_v4()));
        Store::open(file).unwrap()
    }
    #[test]
    fn retries_are_durable_and_principal_scoped() {
        let mut s = store();
        let id = s.commit(add("Paint"), "one".into(), &actor("agent")).unwrap();
        let mut s = Store::open(s.path.clone()).unwrap();
        assert_eq!(s.commit(add("Paint"), "one".into(), &actor("agent")), Ok(id));
        assert!(s.commit(add("Other"), "one".into(), &actor("agent")).is_err());
        s.commit(add("Other"), "one".into(), &actor("lee")).unwrap();
        assert_eq!(s.board().cards.len(), 2);
        assert_eq!(s.board().cards[0].creator, "agent");
        assert!(s.board().activity[0].via_api);
        fs::remove_file(s.path).unwrap();
    }
    #[test]
    fn concurrent_conversation_survives_and_stale_edits_fail() {
        let mut s = store();
        let id = s.commit(add("Garden"), "a".into(), &actor("lee")).unwrap();
        let comment = Change::Comment { id, text: "Ordered.".into() };
        s.commit(comment, "b".into(), &actor("agent")).unwrap();
        let step = s
            .commit(AddStep { id, text: "Collect parts".into() }, "c".into(), &actor("lee"))
            .unwrap();
        s.commit(SetStep { id, step, checked: true }, "d".into(), &actor("agent")).unwrap();
        let edit = || Update {
            id,
            version: id,
            fields: Fields {
                assignee: Some("agent".into()),
                notes: Some("Saturday".into()),
                ..Default::default()
            },
        };
        s.commit(edit(), "e".into(), &actor("lee")).unwrap();
        assert_eq!(s.commit(edit(), "f".into(), &actor("lee")), Err(Conflict));
        let c = &s.board().cards[0];
        assert!(c.steps[0].checked);
        assert_eq!(c.comments[0].author, "agent");
        assert_eq!(c.notes, "Saturday");
        assert_eq!(s.board().activity.back().unwrap().assigned_to, "agent");
        fs::remove_file(s.path).unwrap();
    }
    #[test]
    fn move_is_atomic_and_archive_preserves_its_list() {
        let mut s = store();
        let mut change = |c: Change| s.commit(c, uuid::Uuid::new_v4().to_string(), &actor("april"));
        let a = change(add("First")).unwrap();
        let b = change(add("Second")).unwrap();
        let list = change(AddList { title: "Review".into() }).unwrap();
        assert_eq!(change(Move { id: a, version: a, list, before: b }), Err(Conflict));
        change(Move { id: b, version: b, list: 1, before: a }).unwrap();
        let v = change(Move { id: a, version: a, list, before: 0 }).unwrap();
        let archived = change(Archive { id: a, version: v, archived: true }).unwrap();
        assert!(change(RemoveList { list, current: "Review".into() }).is_err());
        assert!(change(AddStep { id: a, text: "Archived".into() }).is_err());
        change(Archive { id: a, version: archived, archived: false }).unwrap();
        assert_eq!(s.board().cards[0].id, b);
        assert_eq!(s.board().cards[1].list, list);
        fs::remove_file(s.path).unwrap();
    }
    #[test]
    fn invalid_data_cannot_mutate_the_board() {
        assert!(date("2028-02-29").is_ok());
        for bad in ["2026-02-29", "2027-13-15", "2029-3-3", "tomorrow", "0000-01-01"] {
            assert!(date(bad).is_err())
        }
        assert_eq!(labels("Home, home, Pets,").unwrap(), "Home, Pets");
        let mut s = store();
        let new = Add {
            list: 0,
            fields: Fields {
                title: Some("Prep".into()),
                assignee: Some("unknown".into()),
                ..Default::default()
            },
        };
        assert!(s.commit(new, "x".into(), &actor("alice")).is_err());
        assert!(s.board().cards.is_empty());
        assert_eq!(s.board().revision, 0);
        assert!(!s.path.exists());
    }
}
