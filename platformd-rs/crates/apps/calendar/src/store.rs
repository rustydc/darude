use crate::ical::{self, Event, Fields, Moment, Resource};
use anyhow::{ensure, Context, Result};
use chrono::{Duration, Utc};
use rrule::Tz;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fs, path::PathBuf, rc::Rc};
use uuid::Uuid;

#[derive(Serialize, Deserialize, Default)]
struct Disk {
    #[serde(default)]
    generations: BTreeMap<String, u64>,
    revision: u64,
    files: BTreeMap<String, String>,
}

type Files = BTreeMap<String, Rc<Resource>>;

pub struct Store {
    // Birth revision, independent of ETag. CalDAV clients can reuse a
    // resource path (and even identical data) after deleting an event.
    pub generations: BTreeMap<String, u64>,
    path: PathBuf,
    pub files: Files,
    pub revision: u64,
    pub updates: tokio::sync::watch::Sender<u64>,
}

pub struct Slot<'a> {
    pub id: &'a str,
    pub resource: &'a Resource,
    pub event: &'a Event,
    pub start: String,
    pub end: String,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "camelCase")]
pub enum Change {
    Save { id: String, version: String, fields: Fields },
    Delete { id: String, version: String },
    Import { data: String },
}

pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 200
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.@+".contains(&b))
        && !matches!(id, "." | "..")
}

impl Store {
    pub fn open(path: PathBuf) -> Result<Self> {
        let disk: Disk = if path.try_exists()? {
            serde_json::from_slice(&fs::read(&path)?)?
        } else {
            Disk::default()
        };
        let mut files = Files::new();
        for (id, data) in disk.files {
            let mut items = ical::parse(&data)?;
            ensure!(valid_id(&id) && items.len() == 1, "Invalid stored resource.");
            files.insert(id, Rc::new(items.remove(0)));
        }
        let revision = disk.revision;
        let generations = files
            .keys()
            .map(|id| (id.clone(), disk.generations.get(id).copied().unwrap_or(0)))
            .collect();
        Ok(Self {
            generations,
            files,
            path,
            revision,
            updates: tokio::sync::watch::channel(revision).0,
        })
    }

    fn commit(&mut self, files: Files) -> Result<()> {
        let mut uids = std::collections::HashSet::new();
        ensure!(
            files.values().all(|r| uids.insert(&r.uid)),
            "An event with that UID already exists."
        );
        ensure!(
            files.len() <= 10000
                && files.values().map(|r| r.data.len()).sum::<usize>() <= 32 * 1024 * 1024,
            "Calendar is full."
        );
        let disk = Disk {
            generations: files
                .keys()
                .map(|id| {
                    (id.clone(), self.generations.get(id).copied().unwrap_or(self.revision + 1))
                })
                .collect(),
            revision: self.revision + 1,
            files: files.iter().map(|(id, r)| (id.clone(), r.data.clone())).collect(),
        };
        let tmp = self.path.with_extension("tmp");
        let f = fs::File::create(&tmp)?;
        let mut writer = std::io::BufWriter::new(&f);
        serde_json::to_writer(&mut writer, &disk)?;
        std::io::Write::flush(&mut writer)?;
        f.sync_all()?;
        fs::rename(tmp, &self.path)?;
        self.generations = disk.generations;
        self.files = files;
        self.revision = disk.revision;
        self.updates.send_replace(self.revision);
        Ok(())
    }

    pub fn put(&mut self, id: String, r: Option<Resource>) -> Result<()> {
        ensure!(valid_id(&id), "Invalid event ID.");
        let mut files = self.files.clone();
        if let Some(r) = r {
            ensure!(
                files.get(&id).is_none_or(|old| old.uid == r.uid),
                "Cannot change an event UID."
            );
            files.insert(id, Rc::new(r));
        } else {
            files.remove(&id).context("Event no longer exists.")?;
        }
        self.commit(files)
    }

    fn check(&self, id: &str, version: &str) -> Result<()> {
        ensure!(
            self.files.get(id).map_or("", |r| r.etag.as_str()) == version,
            "This event changed. Reopen it to see the latest version."
        );
        Ok(())
    }

    pub fn change(&mut self, change: Change) -> Result<String> {
        match change {
            Change::Save { id, version, fields } => {
                ensure!(valid_id(&id), "Choose a unique event ID, such as a UUID.");
                self.check(&id, &version)?;
                let old = self.files.get(&id).map(Rc::as_ref);
                let uid = old.map(|r| r.uid.clone()).unwrap_or_else(|| format!("{id}@darude"));
                let resource = ical::edit(old, &uid, fields)?;
                self.put(id.clone(), Some(resource))?;
                Ok(id)
            }
            Change::Delete { id, version } => {
                self.check(&id, &version)?;
                self.put(id.clone(), None)?;
                Ok(id)
            }
            Change::Import { data } => {
                let rows = ical::parse(&data)?;
                let mut files = self.files.clone();
                let existing: std::collections::HashSet<_> =
                    files.values().map(|r| r.uid.clone()).collect();
                for r in rows {
                    if !existing.contains(&r.uid) {
                        files.insert(Uuid::new_v4().to_string(), Rc::new(r));
                    }
                }
                let count = files.len() - self.files.len();
                if count > 0 {
                    self.commit(files)?
                }
                Ok(count.to_string())
            }
        }
    }

    pub fn range(&self, from: Moment, to: Moment) -> Result<Vec<Slot<'_>>> {
        ensure!(to > from && to - from <= Duration::days(370), "Choose a range of up to one year.");
        let mut slots = vec![];
        for (id, r) in &self.files {
            for event in std::iter::once(&r.master).chain(&r.exceptions) {
                for d in event.occurrences(from, to)? {
                    let stamp = |m: Moment| {
                        if event.all_day {
                            m.date_naive().to_string()
                        } else {
                            m.with_timezone(&Utc).format("%Y-%m-%dT%H:%M:%SZ").to_string()
                        }
                    };
                    let s = Slot {
                        id,
                        resource: r,
                        event,
                        start: stamp(d),
                        end: stamp(d + event.duration),
                    };
                    slots.push(s);
                    ensure!(slots.len() <= 10000, "Too many events. Choose a smaller range.");
                }
            }
        }
        slots.sort_by(|a, b| a.start.cmp(&b.start));
        Ok(slots)
    }

    pub fn between(&self, from: &str, to: &str) -> Result<Vec<Slot<'_>>> {
        self.range(ical::moment(from, Tz::UTC)?, ical::moment(to, Tz::UTC)?)
    }
}
