// Boot ordering: parents (spawners, cluster roots) before children.

use super::*;

/// Topological order so providers come up before consumers. For each
/// instance, find the instances it depends on via non-egress capability
/// rows (object_id is another instance).
pub fn topological_order(db: &Db, instances: &[AppInstanceRow]) -> Result<Vec<AppInstanceRow>> {
    use std::collections::HashMap;
    let mut by_id: HashMap<String, AppInstanceRow> = HashMap::new();
    for i in instances {
        by_id.insert(i.id.clone(), i.clone());
    }
    let mut deps: HashMap<String, HashSet<String>> = HashMap::new();
    for i in instances {
        deps.insert(i.id.clone(), HashSet::new());
    }
    let edges: Vec<(String, String)> = db.with(|c| -> Result<Vec<_>> {
        // Walk every bootstrap (parent_id IS NULL) capability row
        // to seed the deps graph. Egress used to live in this
        // table under interface = "egress" and got filtered out
        // here; the migration to drop the interface column also
        // removed that row entirely (egress is sandbox config now,
        // not a broker grant), so a plain subject→object scan is
        // all the topo sort needs.
        let mut stmt = c.prepare(
            "SELECT subject_id, object_id FROM capabilities WHERE parent_id IS NULL",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
            ))
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    })?;
    for (subj, obj) in edges {
        if by_id.contains_key(&obj) && by_id.contains_key(&subj) {
            deps.get_mut(&subj).unwrap().insert(obj);
        }
    }
    let mut visited: HashSet<String> = HashSet::new();
    let mut out: Vec<AppInstanceRow> = Vec::new();
    fn visit(
        id: &str,
        deps: &HashMap<String, HashSet<String>>,
        by_id: &HashMap<String, AppInstanceRow>,
        visited: &mut HashSet<String>,
        visiting: &mut HashSet<String>,
        out: &mut Vec<AppInstanceRow>,
    ) {
        if visited.contains(id) || visiting.contains(id) {
            return;
        }
        visiting.insert(id.into());
        if let Some(ds) = deps.get(id) {
            for d in ds {
                visit(d, deps, by_id, visited, visiting, out);
            }
        }
        visiting.remove(id);
        visited.insert(id.into());
        if let Some(row) = by_id.get(id) {
            out.push(row.clone());
        }
    }
    let mut visiting = HashSet::new();
    for i in instances {
        visit(&i.id, &deps, &by_id, &mut visited, &mut visiting, &mut out);
    }
    Ok(out)
}
