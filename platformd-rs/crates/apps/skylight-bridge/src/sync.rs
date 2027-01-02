//! Each link is bound to one live Jot grant, never to "the first list".
//! Only initial, unambiguous matches use names. Subsequent merges use IDs.
use super::*;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub text: String,
    pub checked: bool,
}
pub type Rows = BTreeMap<String, Row>;
#[derive(Clone, Serialize, Deserialize)]
struct Pair {
    sky: String,
    base: Row,
}
type Pairs = BTreeMap<String, Pair>;

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum Side {
    Jot,
    Skylight,
}

#[derive(Serialize, Deserialize, Clone)]
struct Create {
    source: Side,
    id: String,
    row: Row,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Link {
    pub grant: Choice,
    pub enabled: bool,
    pub last: Option<u64>,
    pairs: Pairs,
    // Written before POST. A timeout or crash must never cause a blind retry.
    pending: Option<Create>,
    pub issues: Vec<Issue>,
}
impl Link {
    pub fn new(grant: Choice) -> Self {
        Self {
            grant,
            enabled: false,
            last: None,
            pairs: Pairs::new(),
            pending: None,
            issues: vec![],
        }
    }
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Issue {
    pub key: String,
    pub message: String,
    pub jot: Option<Row>,
    pub sky: Option<Row>,
    pub choices: Vec<String>,
}
fn digest(value: impl Serialize) -> String {
    format!("{:x}", Sha256::digest(serde_json::to_vec(&value).expect("serializable list data")))
}
enum Work {
    Add(Create),
    Edit { j: String, s: String, row: Row },
    Delete { j: String, s: String },
}
#[derive(Default)]
struct Plan {
    pairs: Pairs,
    work: Vec<Work>,
    issues: Vec<Issue>,
    resolved: bool,
}
#[derive(Deserialize)]
pub struct Decision {
    key: String,
    choice: String,
}

fn merge<T: Eq + Clone>(base: Option<&T>, j: &T, s: &T) -> Option<T> {
    if j == s || base == Some(s) {
        Some(j.clone())
    } else if base == Some(j) {
        Some(s.clone())
    } else {
        None
    }
}

struct Snapshot {
    jot: Rows,
    sky: Rows,
}
impl Snapshot {
    fn pair(
        &self,
        plan: &mut Plan,
        j: &str,
        s: &str,
        base: Option<&Row>,
        decision: Option<&Decision>,
    ) {
        let a = self.jot.get(j);
        let b = self.sky.get(s);
        if a.is_none() && b.is_none() {
            plan.pairs.remove(j);
            return;
        }
        if let (Some(a), Some(b)) = (a, b) {
            if a == b {
                plan.pairs.insert(j.into(), Pair { sky: s.into(), base: a.clone() });
                return;
            }
            if let (Some(text), Some(checked)) = (
                merge(base.map(|r| &r.text), &a.text, &b.text),
                merge(base.map(|r| &r.checked), &a.checked, &b.checked),
            ) {
                plan.work.push(Work::Edit { j: j.into(), s: s.into(), row: Row { text, checked } });
                return;
            }
        }
        let key = digest((j, s, a, b, base));
        let gone = a.is_none() || b.is_none();
        if let Some(d) = decision.filter(|d| d.key == key) {
            let work = match (a, b, d.choice.as_str()) {
                (Some(r), Some(_), "Use Jot") | (Some(_), Some(r), "Use Skylight") => {
                    Work::Edit { j: j.into(), s: s.into(), row: r.clone() }
                }
                (Some(row), None, "Restore") => {
                    Work::Add(Create { source: Side::Jot, id: j.into(), row: row.clone() })
                }
                (None, Some(row), "Restore") => {
                    Work::Add(Create { source: Side::Skylight, id: s.into(), row: row.clone() })
                }
                (_, _, "Delete remaining") if gone => Work::Delete { j: j.into(), s: s.into() },
                _ => return,
            };
            plan.resolved = true;
            plan.work.insert(0, work);
            return;
        }
        let (message, choices) = if gone {
            ("Removed on one side", vec!["Restore", "Delete remaining"])
        } else {
            ("Different edits", vec!["Use Jot", "Use Skylight"])
        };
        plan.issues.push(Issue {
            key,
            message: message.into(),
            jot: a.cloned(),
            sky: b.cloned(),
            choices: choices.into_iter().map(String::from).collect(),
        });
    }

    fn plan(&self, pairs: &Pairs, decision: Option<&Decision>) -> Plan {
        let mut plan = Plan { pairs: pairs.clone(), ..Plan::default() };
        let mut claimed = HashSet::new();
        for (j, p) in pairs {
            claimed.insert(&p.sky);
            self.pair(&mut plan, j, &p.sky, Some(&p.base), decision);
        }
        // Never collapse two shopping rows under different stores/parents.
        let mut names: BTreeMap<String, (Vec<&String>, Vec<&String>)> = BTreeMap::new();
        for (id, r) in &self.jot {
            names.entry(r.text.to_lowercase()).or_default().0.push(id);
        }
        for (id, r) in &self.sky {
            names.entry(r.text.to_lowercase()).or_default().1.push(id);
        }
        for (_, (js, ss)) in names {
            let j = js.iter().copied().find(|id| !pairs.contains_key(*id));
            let s = ss.iter().copied().find(|id| !claimed.contains(id));
            if j.is_none() && s.is_none() {
                continue;
            }
            if js.len() != usize::from(j.is_some()) || ss.len() != usize::from(s.is_some()) {
                plan.issues.push(Issue {
                    key: digest((&js, &ss)),
                    message: "Duplicate name. Rename an item to distinguish it.".into(),
                    jot: j.map(|k| self.jot[k].clone()),
                    sky: s.map(|k| self.sky[k].clone()),
                    choices: vec![],
                });
                continue;
            }
            match (j, s) {
                (Some(j), Some(s)) => self.pair(&mut plan, j, s, None, decision),
                (Some(id), None) => plan.work.push(Work::Add(Create {
                    source: Side::Jot,
                    id: id.clone(),
                    row: self.jot[id].clone(),
                })),
                (None, Some(id)) => plan.work.push(Work::Add(Create {
                    source: Side::Skylight,
                    id: id.clone(),
                    row: self.sky[id].clone(),
                })),
                _ => {}
            }
        }
        plan
    }

    fn check_create(&self, c: &Create) -> Result<()> {
        // Jot's addItem can return (and reopen) a matching row. A restore
        // must never take ownership of an unrelated row with the same label.
        let target = if c.source == Side::Jot { &self.sky } else { &self.jot };
        let name = c.row.text.to_lowercase();
        ensure!(
            !target.values().any(|r| r.text.to_lowercase() == name),
            "An item with this name already exists. Rename it before restoring."
        );
        Ok(())
    }

    fn recover(&self, link: &mut Link, c: &Create, decision: Option<&Decision>) -> Result<bool> {
        let (source, target) =
            if c.source == Side::Jot { (&self.jot, &self.sky) } else { (&self.sky, &self.jot) };
        let mut found = target.iter().filter(|(_, r)| r.text == c.row.text);
        let candidate = found.next();
        let key = digest((c, source.get(&c.id), candidate));
        let can_link = candidate.is_some_and(|(id, _)| match c.source {
            Side::Jot => !link.pairs.values().any(|p| p.sky == *id),
            Side::Skylight => !link.pairs.contains_key(id),
        }) && found.next().is_none()
            && source.contains_key(&c.id);
        if let Some(d) = decision.filter(|d| d.key == key) {
            match d.choice.as_str() {
                "Confirm match" if can_link => link.record(c, candidate.unwrap().0.clone())?,
                "Recheck and retry" => link.pending = None,
                _ => bail!("Review this interrupted transfer again."),
            }
            return Ok(true);
        }
        let (a, b) = (Some(c.row.clone()), candidate.map(|(_, r)| r.clone()));
        let (jot, sky) = if c.source == Side::Jot { (a, b) } else { (b, a) };
        let choice = if can_link { "Confirm match" } else { "Recheck and retry" };
        link.issues = vec![Issue {
            key,
            jot,
            sky,
            message: "An add was interrupted. Check both lists before continuing.".into(),
            choices: vec![choice.into()],
        }];
        Ok(false)
    }
}

impl Link {
    fn record(&mut self, c: &Create, new_id: String) -> Result<()> {
        let (j, s) =
            if c.source == Side::Jot { (c.id.clone(), new_id) } else { (new_id, c.id.clone()) };
        ensure!(
            !self.pairs.contains_key(&j) && !self.pairs.values().any(|p| p.sky == s),
            "The new item matches an existing link. Review both lists."
        );
        // Both add endpoints create an unchecked item. A subsequent tick is
        // a separate, idempotent update and survives a crash between writes.
        self.pairs
            .insert(j, Pair { sky: s, base: Row { text: c.row.text.clone(), checked: false } });
        self.pending = None;
        Ok(())
    }
}

impl Bridge {
    async fn snapshot(&mut self, target: &jot::Target) -> Result<(String, Snapshot)> {
        let (name, jot) = target.read().await?;
        let sky = self.items().await?;
        Ok((name, Snapshot { jot, sky }))
    }

    pub async fn preview(&mut self, key: &str, confirm: Option<&str>) -> Result<Value> {
        ensure!(self.state.link.is_none(), "Already paired.");
        let target = self.target(key).await?;
        let (name, items) = self.snapshot(&target).await?;
        let plan = items.plan(&Pairs::new(), None);
        let hash = digest((key, self.frame()?, self.list()?, &items.jot, &items.sky));
        if let Some(code) = confirm {
            ensure!(code == hash, "The lists changed. Preview again before connecting.");
            let mut link = Link::new(Choice { id: key.into(), name });
            link.enabled = true;
            link.pairs = plan.pairs;
            self.state.link = Some(link);
            self.save()?;
            self.synchronize(None).await?;
            return Ok(json!({}));
        }
        let into_jot = plan
            .work
            .iter()
            .filter(|w| matches!(w,Work::Add(c) if c.source==Side::Skylight))
            .count();
        Ok(json!({"name":name,"code":hash,"intoJot":into_jot,"intoSky":plan.work.len()-into_jot,
            "matches":plan.pairs.len(),"issues":plan.issues.len()}))
    }

    pub async fn synchronize(&mut self, mut decision: Option<Decision>) -> Result<()> {
        self.healthy()?;
        let mut link = self.state.link.clone().context("Choose a Jot list first.")?;
        let target = self.target(&link.grant.id).await?;
        // Bound each pass so other callers get a turn, even during first import.
        let started = tokio::time::Instant::now();
        for _ in 0..20 {
            if started.elapsed() >= Duration::from_secs(12) {
                break;
            }
            let (_, snap) = self.snapshot(&target).await?;
            if let Some(c) = link.pending.clone() {
                if snap.recover(&mut link, &c, decision.as_ref())? {
                    decision = None;
                    self.state.link = Some(link.clone());
                    self.save()?;
                    continue;
                }
                self.state.link = Some(link);
                return self.save();
            }
            let plan = snap.plan(&link.pairs, decision.as_ref());
            ensure!(
                decision.take().is_none() || plan.resolved,
                "The conflict has changed. Review both lists again."
            );
            link.pairs = plan.pairs;
            link.issues = plan.issues;
            let Some(work) = plan.work.into_iter().next() else {
                link.last = Some(now());
                self.state.link = Some(link);
                return self.save();
            };
            match work {
                Work::Add(c) => {
                    snap.check_create(&c)?;
                    // An explicitly restored item replaces its old (missing) ID.
                    link.pairs.retain(|j, p| {
                        if c.source == Side::Jot {
                            j != &c.id
                        } else {
                            p.sky != c.id
                        }
                    });
                    link.pending = Some(c.clone());
                    self.state.link = Some(link.clone());
                    self.save()?;
                    let id = match c.source {
                        Side::Jot => self.append(&c.row.text).await?,
                        Side::Skylight => target.append(&c.row.text).await?,
                    };
                    link.record(&c, id)?;
                }
                Work::Edit { j, s, row } => {
                    let (a, b) = (&snap.jot[&j], &snap.sky[&s]);
                    if a != &row {
                        target.change(&j, a, Some(&row)).await?;
                    }
                    if b != &row {
                        self.change(&s, b, Some(&row)).await?;
                    }
                    link.pairs.insert(j, Pair { sky: s, base: row });
                }
                Work::Delete { j, s } => {
                    if let Some(a) = snap.jot.get(&j) {
                        target.change(&j, a, None).await?;
                    } else {
                        self.change(&s, &snap.sky[&s], None).await?;
                    }
                    link.pairs.remove(&j);
                }
            }
            self.state.link = Some(link.clone());
            self.save()?;
        }
        Ok(())
    }
}
impl Link {
    pub fn status(&self) -> Value {
        json!({"name":self.grant.name,"enabled":self.enabled,"last":self.last,
            "linked":self.pairs.len(),"issues":self.issues,"pending":self.pending.is_some()})
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn row(text: &str, checked: bool) -> Row {
        Row { text: text.into(), checked }
    }
    fn old() -> Pairs {
        [("j".into(), Pair { sky: "1".into(), base: row("Milk", false) })].into()
    }
    fn snap(a: Row, b: Row) -> Snapshot {
        Snapshot { jot: [("j".into(), a)].into(), sky: [("1".into(), b)].into() }
    }
    #[test]
    fn first_pair_requires_unambiguous_names_and_checks() {
        let mut s = snap(row("Milk", false), row("Milk", true));
        let p = s.plan(&Pairs::new(), None);
        assert_eq!(p.issues.len(), 1);
        assert!(p.pairs.is_empty() && p.work.is_empty());
        s.jot.insert("other".into(), row("MILK", true));
        let p = s.plan(&Pairs::new(), None);
        assert!(p.work.is_empty() && p.issues[0].choices.is_empty());
    }
    #[test]
    fn independent_fields_merge_and_replays_are_quiet() {
        let s = snap(row("Oat milk", false), row("Milk", true));
        let p = s.plan(&old(), None);
        let Work::Edit { row: merged, .. } = &p.work[0] else { panic!() };
        assert_eq!(*merged, row("Oat milk", true));
        let again = snap(merged.clone(), merged.clone()).plan(&old(), None);
        assert!(again.work.is_empty());
        assert_eq!(again.pairs["j"].base, *merged);
    }
    #[test]
    fn decisions_are_for_one_specific_conflict_and_deletes_wait() {
        let mut s = snap(row("Soy", false), row("Oat", false));
        let plan = s.plan(&old(), None);
        assert!(plan.work.is_empty());
        let d = Decision { key: plan.issues[0].key.clone(), choice: "Use Jot".into() };
        assert!(s.plan(&old(), Some(&d)).resolved);
        s.sky.clear();
        let stale = s.plan(&old(), Some(&d));
        assert!(!stale.resolved && stale.work.is_empty());
        let d = Decision { key: stale.issues[0].key.clone(), choice: "Delete remaining".into() };
        assert!(matches!(s.plan(&old(), Some(&d)).work[0], Work::Delete { .. }));
        s.jot.clear();
        assert!(s.plan(&old(), None).pairs.is_empty());
    }
    #[test]
    fn restore_does_not_claim_a_second_same_named_row() {
        let c = Create { source: Side::Skylight, id: "2".into(), row: row("Milk", false) };
        let mut s = snap(row("MILK", true), row("Milk", false));
        s.sky.insert(c.id.clone(), c.row.clone());
        assert!(s.check_create(&c).is_err());
        let mut link = Link::new(Choice { id: "k".into(), name: "Market".into() });
        link.pairs = old();
        s.jot.get_mut("j").unwrap().text = "Milk".into();
        assert!(!s.recover(&mut link, &c, None).unwrap());
        assert_eq!(link.issues[0].choices, vec!["Recheck and retry"]);
    }
    #[test]
    fn lost_create_response_requires_review_and_preserves_pending_tick() {
        let c = Create { source: Side::Jot, id: "j".into(), row: row("Milk", true) };
        let mut link = Link::new(Choice { id: "k".into(), name: "Market".into() });
        link.pending = Some(c.clone());
        let mut link: Link = serde_json::from_slice(&serde_json::to_vec(&link).unwrap()).unwrap();
        let s = snap(c.row.clone(), row("Milk", false));
        assert!(!s.recover(&mut link, &c, None).unwrap());
        let d = Decision { key: link.issues[0].key.clone(), choice: "Confirm match".into() };
        assert!(s.recover(&mut link, &c, Some(&d)).unwrap());
        assert!(link.pending.is_none());
        assert!(matches!(s.plan(&link.pairs,None).work[0],Work::Edit{ref row,..} if row.checked));
    }
}
