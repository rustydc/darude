// ABI v2 Principal — the platform-implemented explore-your-tree cap
// provisioned at registration for `embodied: true` grains
// (docs/grain-abi-v2.md, "Principal"). One interface serves an
// embodied grain's judgment loop and, eventually, the shell's
// capabilities page — a user is a principal whose client happens to
// be the shell.
//
// Principal is Self's successor surface; until the graveyard sweep
// they share internals (SelfImpl's vend/restore machinery), so the
// two views can never disagree about what an entry is.
//
// sever/observe are declared in the schema but not implemented here:
// they take a TARGET CAPABILITY, which needs the membrane's cap→row
// reverse map. Callers get Unimplemented, not surprises; the
// cap-id-addressed shell APIs keep covering those operations.

use capnp::capability::Promise;
use capnp::private::capability::ClientHook;
use capnp_rpc::pry;
use darude_wire::grain_v2_capnp::principal;

use super::self_cap::SelfImpl;

pub struct PrincipalImpl {
    /// The subject-scoped vend/restore machinery this surface fronts.
    pub inner: SelfImpl,
}

/// Project one CapDetail into the shared Desc shape (cap-v1's Desc —
/// the same struct Cap.describe answers, so the bulk read and the
/// per-edge read can never drift).
fn fill_desc(
    mut d: darude_wire::cap_v1_capnp::cap::desc::Builder<'_>,
    c: &darude_broker::CapDetail,
) {
    d.set_label(c.label.as_deref().unwrap_or(""));
    let iface = c.interface.as_deref().unwrap_or("");
    d.set_interface(iface);
    if let Some((id, _)) = darude_wire::schema_for_interface(iface) {
        d.set_interface_id(id);
    }
    {
        let mut rights = d.reborrow().init_rights(c.rights.len() as u32);
        for (i, r) in c.rights.iter().enumerate() {
            rights.set(i as u32, r.as_str());
        }
    }
    d.set_source(match c.source {
        darude_broker::CapSource::Grant => darude_wire::cap_v1_capnp::cap::Source::Grant,
        darude_broker::CapSource::Saved => darude_wire::cap_v1_capnp::cap::Source::Saved,
    });
    d.set_offerer(c.offerer_username.as_deref().unwrap_or(""));
    d.set_tag(c.display_tag.as_deref().unwrap_or(""));
    // `logical` IS the slot name when the row is slot-wired; "" =
    // unslotted (runtime-acquired / tool-channel).
    d.set_slot(c.logical.as_deref().unwrap_or(""));
}

/// Who a principal IS, as plain data — the whoami projection shared
/// by the capnp surface and the shell's HTTP endpoint (the SAME
/// interface serves an embodied grain's judgment loop and the
/// capabilities page: a user is a principal whose client happens to
/// be the shell).
#[derive(Debug, Clone, serde::Serialize)]
pub struct WhoamiInfo {
    pub id: String,
    pub name: String,
    /// "grain" | "user" | "anonymous"
    pub kind: &'static str,
    pub owner: String,
    pub package: String,
}

pub fn whoami_info(db: &darude_broker::Db, subject: &str) -> WhoamiInfo {
    // A grain principal is an instance row; a user principal is a
    // users row; anything else is anonymous.
    let grain_name: Option<Option<String>> = db.with(|c| {
        c.query_row(
            "SELECT name FROM app_instances WHERE id = ?1",
            rusqlite::params![subject],
            |r| r.get::<_, Option<String>>(0),
        )
        .ok()
    });
    if let Some(display) = grain_name {
        let owner = crate::owners::get_owner(db, subject).ok().flatten().unwrap_or_default();
        let package = super::offer::read_manifest_for_instance(db, subject)
            .map(|m| m.id)
            .unwrap_or_default();
        return WhoamiInfo {
            id: subject.to_string(),
            name: display.filter(|s| !s.is_empty()).unwrap_or_else(|| subject.to_string()),
            kind: "grain",
            owner,
            package,
        };
    }
    if let Ok(Some(u)) = crate::users::get_user_by_id(db, subject) {
        return WhoamiInfo {
            id: subject.to_string(),
            name: if u.display_name.is_empty() { u.handle } else { u.display_name },
            kind: "user",
            owner: String::new(),
            package: String::new(),
        };
    }
    WhoamiInfo {
        id: subject.to_string(),
        name: subject.to_string(),
        kind: "anonymous",
        owner: String::new(),
        package: String::new(),
    }
}

/// One edge of a principal's rooted subtree, as plain data — the
/// granted() projection shared by the capnp surface and the shell.
pub struct GrantedEdge {
    pub detail: darude_broker::CapDetail,
    /// Who holds it (instance or user id).
    pub holder: String,
}

/// The rooted-subtree union under every cap `subject` holds, minus
/// the subject's own rows — the edges granted OUT of its authority.
pub fn granted_edges(
    broker: &darude_broker::Broker,
    subject: &str,
) -> anyhow::Result<Vec<GrantedEdge>> {
    let mut seen = std::collections::HashSet::new();
    let mut edges = Vec::new();
    for held in broker.list_capabilities_for_subject(subject)? {
        for d in broker.rooted_caps(&held.id)? {
            if !seen.insert(d.cap_id.clone()) {
                continue;
            }
            let holder = broker
                .get_capability(&d.cap_id)?
                .map(|row| row.subject_id)
                .unwrap_or_default();
            if holder == subject {
                // My own edge (the subtree root is inclusive, and
                // self-delegations exist) — held(), not granted().
                continue;
            }
            edges.push(GrantedEdge { detail: d, holder });
        }
    }
    Ok(edges)
}

impl principal::Server for PrincipalImpl {
    fn whoami(
        &mut self,
        _: principal::WhoamiParams,
        mut results: principal::WhoamiResults,
    ) -> Promise<(), capnp::Error> {
        let w = whoami_info(&self.inner.db, &self.inner.subject_id);
        let mut info = results.get().init_info();
        info.set_id(&w.id);
        info.set_name(&w.name);
        info.set_kind(match w.kind {
            "user" => darude_wire::grain_v2_capnp::principal_info::Kind::User,
            "grain" => darude_wire::grain_v2_capnp::principal_info::Kind::Grain,
            _ => darude_wire::grain_v2_capnp::principal_info::Kind::Anonymous,
        });
        info.set_owner(&w.owner);
        info.set_package(&w.package);
        Promise::ok(())
    }

    fn held(
        &mut self,
        _: principal::HeldParams,
        mut results: principal::HeldResults,
    ) -> Promise<(), capnp::Error> {
        // The same discovery walk Self.held uses, projected FLAT: one
        // entry per held edge, desc.slot marking slot bindings ("" =
        // unslotted). Lazy caretakers; enumerating wakes nothing.
        let caps = pry!(super::discovery::enumerate_held(
            &self.inner.db,
            &self.inner.broker,
            &self.inner.subject_id,
            &[],
        )
        .map_err(|e| capnp::Error::failed(format!("principal.held: {e:#}"))));
        let mut out = results.get().init_entries(caps.len() as u32);
        for (i, c) in caps.iter().enumerate() {
            let mut ent = out.reborrow().get(i as u32);
            fill_desc(pry!(ent.reborrow().get_desc()), c);
            if let Some(iface) = c.interface.as_deref() {
                if let Some((_, bytes)) = darude_wire::schema_for_interface(iface) {
                    ent.set_schema(bytes);
                }
            }
            if let Some(hook) = self.inner.vend_entry(c) {
                ent.init_cap().set_as_capability(hook);
            }
        }
        Promise::ok(())
    }

    fn granted(
        &mut self,
        _: principal::GrantedParams,
        mut results: principal::GrantedResults,
    ) -> Promise<(), capnp::Error> {
        // My rooted subtree — the shared projection (see granted_edges).
        let edges = pry!(granted_edges(&self.inner.broker, &self.inner.subject_id)
            .map_err(|e| capnp::Error::failed(format!("principal.granted: {e:#}"))));
        let mut out = results.get().init_edges(edges.len() as u32);
        for (i, edge) in edges.iter().enumerate() {
            let mut e = out.reborrow().get(i as u32);
            fill_desc(pry!(e.reborrow().get_desc()), &edge.detail);
            e.set_subject(&edge.holder);
            e.set_cap_id(&edge.detail.cap_id);
        }
        Promise::ok(())
    }

    fn restore(
        &mut self,
        params: principal::RestoreParams,
        mut results: principal::RestoreResults,
    ) -> Promise<(), capnp::Error> {
        let token_bytes = pry!(pry!(params.get()).get_token());
        let token = String::from_utf8_lossy(token_bytes).to_string();
        match self.inner.restore_hook(&token) {
            Some(hook) => {
                let mut r = results.get();
                r.set_found(true);
                r.init_cap().set_as_capability(hook);
            }
            None => results.get().set_found(false),
        }
        Promise::ok(())
    }

    // sever @4 / observe @5: deliberately not implemented — see the
    // module note. The default server answers Unimplemented.

    fn profile(
        &mut self,
        _: principal::ProfileParams,
        mut results: principal::ProfileResults,
    ) -> Promise<(), capnp::Error> {
        let (persona, notes) = pry!(self
            .inner
            .broker
            .principal_profile(&self.inner.subject_id)
            .map_err(|e| capnp::Error::failed(format!("principal.profile: {e:#}"))));
        let mut r = results.get();
        r.set_persona(&persona);
        r.set_notes(&notes);
        Promise::ok(())
    }

    fn update_notes(
        &mut self,
        params: principal::UpdateNotesParams,
        _results: principal::UpdateNotesResults,
    ) -> Promise<(), capnp::Error> {
        let notes = pry!(pry!(pry!(params.get()).get_notes()).to_str()).to_string();
        // The AGENT's own field; the owner-controlled persona is not
        // writable from here — the shell edits that.
        pry!(self
            .inner
            .broker
            .set_principal_notes(&self.inner.subject_id, &notes)
            .map_err(|e| capnp::Error::failed(format!("principal.updateNotes: {e:#}"))));
        tracing::info!(principal = %self.inner.subject_id, "principal: notes updated");
        Promise::ok(())
    }
}

/// Boxed-hook constructor for the registration path (grain_v2.rs
/// takes hooks, not typed clients).
pub fn principal_hook(inner: SelfImpl) -> Box<dyn ClientHook> {
    use capnp::capability::FromClientHook;
    let c: principal::Client = capnp_rpc::new_client(PrincipalImpl { inner });
    c.into_client_hook()
}

#[cfg(test)]
mod tests {
    use super::*;
    use darude_broker::{Broker, Db, GrantParams};
    use std::rc::Rc;
    use std::sync::Arc;

    fn run<F: std::future::Future>(f: F) -> F::Output {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, f)
    }

    fn principal_for(b: &Arc<Broker>, subject: &str) -> principal::Client {
        let data_dir = std::env::temp_dir().join(format!("princ-test-{}", uuid::Uuid::new_v4()));
        capnp_rpc::new_client(PrincipalImpl {
            inner: SelfImpl {
                db: b.db(),
                broker: b.clone(),
                sessions: Rc::new(super::super::session_pool::SessionPool::new(data_dir)),
                starter: Rc::new(super::super::lazy_provider::NoopStarter),
                subject_id: subject.into(),
                principal: super::super::session_pool::PrincipalKey::anonymous(),
                authority_cap_id: String::new(),
                session_id: "platform-channel".into(),
                rights: Vec::new(),
                synth: None,
            },
        })
    }

    fn grant(
        b: &Broker,
        subject: &str,
        object: &str,
        parent: Option<&str>,
        label: Option<&str>,
        iface: Option<&str>,
    ) -> String {
        b.grant_capability(&GrantParams {
            subject_id: subject.into(),
            object_id: object.into(),
            rights: vec!["use".into()],
            parent_id: parent.map(Into::into),
            logical: None,
            display_tag: None,
            offerer_username: Some("alice".into()),
            offer_label: label.map(Into::into),
            offer_interface: iface.map(Into::into),
        })
        .unwrap()
    }

    #[test]
    fn held_projects_flat_descs_and_granted_shows_the_subtree() {
        run(async {
            let b = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());
            // An edge I hold…
            let mine = grant(&b, "me", "toolgrain", None, Some("echo"), Some("web.fetch.v1"));
            // …and one I granted onward (chained under mine, held by a peer).
            let delegated =
                grant(&b, "peer", "toolgrain", Some(&mine), Some("echo"), Some("web.fetch.v1"));

            let client = principal_for(&b, "me");

            // held(): flat entries with the shared Desc shape; the
            // grant vends a live inline cap.
            let resp = client.held_request().send().promise.await.unwrap();
            let entries = resp.get().unwrap().get_entries().unwrap();
            assert_eq!(entries.len(), 1);
            let e = entries.get(0);
            let d = e.get_desc().unwrap();
            assert_eq!(d.get_label().unwrap().to_str().unwrap(), "echo");
            assert_eq!(d.get_interface().unwrap().to_str().unwrap(), "web.fetch.v1");
            assert_eq!(d.get_offerer().unwrap().to_str().unwrap(), "alice");
            assert_eq!(d.get_slot().unwrap().to_str().unwrap(), "", "unslotted");
            assert!(e.has_cap(), "a grant vends inline");
            assert!(!e.get_schema().unwrap().is_empty(), "wire-known schema rides along");

            // granted(): the delegated edge, with holder + row id — my
            // own row never appears.
            let resp = client.granted_request().send().promise.await.unwrap();
            let edges = resp.get().unwrap().get_edges().unwrap();
            assert_eq!(edges.len(), 1);
            let g = edges.get(0);
            assert_eq!(g.get_subject().unwrap().to_str().unwrap(), "peer");
            assert_eq!(g.get_cap_id().unwrap().to_str().unwrap(), delegated);

            // Severing the delegated edge removes it from granted().
            b.sever(&delegated, "test").unwrap();
            let resp = client.granted_request().send().promise.await.unwrap();
            assert_eq!(resp.get().unwrap().get_edges().unwrap().len(), 0);

            // restore(): only my own saved tokens re-derive.
            let anchor = grant(&b, "me", "provider", None, None, None);
            let tok = b
                .mint_sturdy_ref("provider", "trigger.v1", Some("o"), "me", Some(&anchor))
                .unwrap();
            b.record_saved_cap("me", &tok, "immediate", None, "").unwrap();
            let mut req = client.restore_request();
            req.get().set_token(tok.as_bytes());
            let resp = req.send().promise.await.unwrap();
            assert!(resp.get().unwrap().get_found());
            let mut req = client.restore_request();
            req.get().set_token(b"not-a-token");
            let resp = req.send().promise.await.unwrap();
            assert!(!resp.get().unwrap().get_found());

            // sever/observe: declared, deliberately unimplemented.
            let mut req = client.sever_request();
            {
                use capnp::capability::FromClientHook;
                let target: principal::Client = principal_for(&b, "me");
                req.get().get_target().set_as_capability(target.into_client_hook());
            }
            match req.send().promise.await {
                Err(e) => assert_eq!(e.kind, capnp::ErrorKind::Unimplemented),
                Ok(_) => panic!("sever should be unimplemented"),
            }
        });
    }
}
