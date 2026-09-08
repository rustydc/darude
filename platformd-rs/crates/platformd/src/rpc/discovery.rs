// The discovery walk (docs/self-discovery.md, "Generalize the walk"),
// platformd half.
//
// The broker (`Broker::held_caps` / `rooted_caps`) does the pure data walk:
// a principal's held grants + its live saved caps, projected to `CapDetail`
// with provenance. This layer adds the two things the broker can't know:
//
//   1. INTERFACE for a requires-bound grant. An offered grant carries its
//      interface on the row (`offer_interface`); a requires-bound grant does
//      NOT — its interface lives in the *holder's* manifest, keyed by the
//      grant's logical slot (exactly how SupervisorRequiresResolver reads it
//      at handshake). We resolve it here, once per walk.
//
//   2. RIGHTS FILTERING with the platform-synthesized exemption. Platform
//      caps (spawn/schedule/…) encode scopes, not shareable rights, in
//      rights_json, so they're exempt from a rights-coverage filter — the
//      same exemption `is_platform_synth` drives in the resolver.
//
// This is step 1 of the migration: the walk itself. Step 2 wraps it in the
// grain-facing `Self` cap (held()/get()/watch()); this function is what that
// read half calls. It is HELD-rooted (the shelf) — the rooted/subtree view
// for observe/sever targeting is `Broker::rooted_caps`.

use anyhow::Result;
use darude_broker::{Broker, CapDetail, Db};

use crate::manifest::Requirement;

/// Enumerate the caps `subject` holds, as fully-resolved `CapDetail` rows:
/// the broker's held walk with requires-bound interfaces filled in from the
/// holder's manifest, then rights-filtered.
///
/// `rights_filter`: empty = no filtering (every held cap). Non-empty = keep a
/// cap iff it grants *all* of these rights, EXCEPT platform-synthesized caps,
/// which are always kept (their rights_json is a scope, not rights). This
/// mirrors the resolver's rights-coverage check, lifted into a query filter —
/// provisional, per the doc's open question on per-session rights.
pub fn enumerate_held(
    db: &Db,
    broker: &Broker,
    subject: &str,
    rights_filter: &[String],
) -> Result<Vec<CapDetail>> {
    let mut caps = broker.held_caps(subject)?;

    // Resolve requires-bound interfaces from the holder's manifest (read
    // once; a user principal has none, which is fine — those caps keep the
    // interface the row already carried, if any).
    let grain = crate::rpc::offer::read_manifest_for_instance(db, subject)
        .ok()
        .map(|manifest| manifest.grain);
    if let Some(grain) = grain.as_ref() {
        for c in caps.iter_mut() {
            if c.interface.is_some() {
                continue;
            }
            if let Some(logical) = c.logical.as_deref() {
                if let Some(Requirement::Interface { interface, .. }) = grain.requires.get(logical)
                {
                    c.interface = Some(interface.clone());
                }
            }
        }
    }

    if !rights_filter.is_empty() {
        caps.retain(|c| {
            c.interface.as_deref().is_some_and(crate::rpc::is_platform_synth)
                || rights_filter.iter().all(|r| c.rights.iter().any(|g| g == r))
        });
    }

    Ok(caps)
}

#[cfg(test)]
mod tests {
    use super::*;
    use darude_broker::{Broker, CapSource, Db, GrantParams};
    use std::sync::Arc;

    fn fresh() -> Arc<Broker> {
        Arc::new(Broker::new(Db::memory().unwrap()).unwrap())
    }

    fn grant(
        b: &Broker,
        subject: &str,
        logical: Option<&str>,
        rights: Vec<String>,
        iface: Option<&str>,
    ) -> String {
        b.grant_capability(&GrantParams {
            subject_id: subject.into(),
            object_id: "obj".into(),
            rights,
            parent_id: None,
            logical: logical.map(|s| s.into()),
            display_tag: None,
            offerer_username: None,
            offer_label: None,
            offer_interface: iface.map(|s| s.into()),
        })
        .unwrap()
    }

    // Without a manifest (a user, or an instance with none), interface
    // resolution is a no-op and offered interfaces still come through.
    #[test]
    fn enumerate_keeps_offer_interface_without_manifest() {
        let b = fresh();
        let db = b.db();
        let offered = grant(&b, "user-x", None, vec!["read".into()], Some("forgejo.v1"));
        let caps = enumerate_held(&db, &b, "user-x", &[]).unwrap();
        let c = caps.iter().find(|c| c.cap_id == offered).unwrap();
        assert_eq!(c.interface.as_deref(), Some("forgejo.v1"));
        assert_eq!(c.source, CapSource::Grant);
    }

    // The rights filter keeps caps that cover the requested rights and drops
    // those that don't; a platform-synth cap is exempt even with no rights.
    #[test]
    fn rights_filter_covers_and_exempts_platform_synth() {
        let b = fresh();
        let db = b.db();
        let full = grant(&b, "g", None, vec!["read".into(), "write".into()], Some("forgejo.v1"));
        let readonly = grant(&b, "g", None, vec!["read".into()], Some("forgejo.v1"));
        // A platform-synth cap: no rights, scope-encoded — must survive.
        let spawner = grant(&b, "g", None, vec![], Some("spawn.v1"));

        let ids: Vec<_> = enumerate_held(&db, &b, "g", &["write".into()])
            .unwrap()
            .into_iter()
            .map(|c| c.cap_id)
            .collect();
        assert!(ids.contains(&full), "a cap covering [write] is kept");
        assert!(!ids.contains(&readonly), "a cap lacking [write] is dropped");
        assert!(ids.contains(&spawner), "a platform-synth cap is exempt from the rights filter");
    }

    // The layer's core job: a requires-bound grant carries NO interface on
    // its row (offer_interface is null for cluster-wiring) — discovery
    // resolves it from the holder's manifest, keyed by the grant's logical.
    #[test]
    fn enumerate_resolves_requires_bound_interface_from_manifest() {
        let tmp = std::env::temp_dir().join(format!("darude-disco-{}", uuid::Uuid::new_v4()));
        let db = Db::memory().unwrap();
        let broker = Arc::new(Broker::new(db.clone()).unwrap());
        let data_dir = tmp.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let mk = |id: &str, yaml: &str| {
            let dir = tmp.join(id);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("darude.app.yaml"), yaml).unwrap();
            let pkg = crate::install::install_app(&db, &tmp, &dir).unwrap();
            let launched = rt
                .block_on(crate::install::launch_auto_start_grains(
                    &db, &broker, &pkg, &data_dir, "owner",
                ))
                .unwrap();
            (pkg, launched[0].instance.instance_id.clone())
        };
        let (_ppkg, provider_inst) = mk(
            "provider",
            "id: provider\nname: P\nversion: '0'\n\
             runtime: { type: image, image: darude.local/t, command: [/bin/true] }\n\
             api: llm.chat.v1\n",
        );
        let (_cpkg, chat_inst) = mk(
            "chat",
            "id: chat\nname: Chat\nversion: '0'\n\
             runtime: { type: image, image: darude.local/t, command: [/bin/true] }\n\
             routes: [{ path: /, type: http }]\n\
             requires:\n  llm: { interface: llm.chat.v1 }\n",
        );
        // A slot grant whose row carries NO interface — the shape the
        // retired launch wiring minted (offers stamp offer_interface;
        // this models a legacy row discovery must still resolve).
        broker
            .grant_capability(&darude_broker::GrantParams {
                subject_id: chat_inst.clone(),
                object_id: provider_inst.clone(),
                rights: Vec::new(),
                parent_id: None,
                logical: Some("llm".into()),
                display_tag: None,
                offerer_username: None,
                offer_label: None,
                offer_interface: None,
            })
            .unwrap();

        // The chat holds a cluster-wire `llm` grant with a NULL row interface.
        let caps = enumerate_held(&db, &broker, &chat_inst, &[]).unwrap();
        let llm = caps
            .iter()
            .find(|c| c.logical.as_deref() == Some("llm"))
            .expect("chat holds its llm require");
        // Discovery filled the interface in from the manifest.
        assert_eq!(
            llm.interface.as_deref(),
            Some("llm.chat.v1"),
            "requires-bound interface resolved from the manifest"
        );
    }
}
