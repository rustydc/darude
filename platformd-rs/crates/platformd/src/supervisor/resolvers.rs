// The supervisor's session-pool glue: InstanceStarter, the requires/
// restored resolvers the handshake calls, and the in-flight call guard.

use super::*;

/// `InstanceStarter` impl exposed to the cap.sock layer so caretakers
/// can wake providers on demand without depending on the Supervisor
/// type directly. Lives in the supervisor module because the impl needs
/// `Rc<Supervisor>` (for `ensure_running`'s `self: &Rc<Self>` shape).
pub struct SupervisorStarter {
    pub sup: Rc<Supervisor>,
}

impl InstanceStarter for SupervisorStarter {
    fn ensure_running<'a>(
        &'a self,
        instance_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + 'a>> {
        let sup = self.sup.clone();
        let id = instance_id.to_string();
        Box::pin(async move { sup.ensure_running(&id).await })
    }

    fn note_call_start(&self, instance_id: &str) -> Box<dyn crate::rpc::CallGuard> {
        let Some(state) = self.sup.state.borrow().get(instance_id).cloned() else {
            // No state row yet (race between ensure_running setting
            // it up and us getting here). Falling back to a no-op
            // guard is harmless: the worst case is the sweep
            // hibernates an instance that has a brand-new call
            // queued, and the next ensure_running revives it.
            return Box::new(crate::rpc::NoopGuard);
        };
        *state.active_calls.borrow_mut() += 1;
        Box::new(SupervisorCallGuard { state })
    }
}

/// Per-session requires resolver — the PLATFORM-SYNTH BOOTSTRAP.
/// Walks the broker's capability rows for `grain_id` and vends the
/// platform-synthesized caps (self, spawner, notify, delegate, …)
/// whose grants fill declared slots. Provider-backed bindings are NOT
/// pushed: the grain pulls them from `Self.held()` at factory time
/// (docs/self-discovery.md step 5) — this resolver only has to get
/// `Self` (and its synth siblings) into the grain's hands.
pub struct SupervisorRequiresResolver {
    pub sup: Rc<Supervisor>,
}

impl crate::rpc::session_pool::RequiresResolver for SupervisorRequiresResolver {
    fn resolve_for<'a>(
        &'a self,
        grain_id: &'a str,
        principal: &'a crate::rpc::session_pool::PrincipalKey,
        // Per-session rights are the discovery-query filter now (step 4):
        // passed straight to enumerate_held. Empty on the platform channel
        // (where requires resolve), so today this filters nothing. Each
        // binding is still DIALED under its own GRANT's rights (below), so an
        // attenuated cap stays attenuated regardless of the session.
        rights: &'a [String],
    ) -> Pin<Box<dyn Future<Output = Result<Vec<crate::rpc::session_pool::RequiredCap>>> + 'a>>
    {
        Box::pin(async move {
            // Read the consumer's manifest so we know each logical's
            // interface (capabilities table no longer carries that).
            let (manifest, grain_template_id) =
                match crate::rpc::offer::read_manifest_and_grain_for_instance(
                    &self.sup.db,
                    grain_id,
                ) {
                    Ok(v) => v,
                    Err(_) => {
                        // No manifest = no requires we can resolve.
                        return Ok(Vec::new());
                    }
                };
            let grain = manifest
                .grain(&grain_template_id)
                .unwrap_or_else(|| manifest.primary_grain());
            // Source the enumeration from the discovery walk (docs/
            // self-discovery.md, migration step 4: the handshake is answered
            // OVER discovery). `enumerate_held` is the same held-grants walk
            // `Self.held()` uses; the requires resolver picks the grants whose
            // `logical` fills a manifest slot, and `rights` is the discovery
            // query filter. Behaviour-preserving today: the platform channel
            // passes empty rights (no filtering) and the grant set + order
            // match the old list_capabilities_for_subject. Saved caps are
            // skipped here — requires are LIVE grants; durable held caps
            // re-vend through the restored resolver.
            let details = crate::rpc::discovery::enumerate_held(
                &self.sup.broker.db(),
                &self.sup.broker,
                grain_id,
                rights,
            )?;
            let starter: Rc<dyn InstanceStarter> =
                Rc::new(SupervisorStarter { sup: self.sup.clone() });
            let mut out: Vec<crate::rpc::session_pool::RequiredCap> = Vec::new();
            for d in details {
                if d.source != darude_broker::CapSource::Grant {
                    continue;
                }
                // The row backs the per-cap vending below (arms + caretaker).
                let Some(cap) = self.sup.broker.get_capability(&d.cap_id)? else {
                    continue;
                };
                let Some(logical) = cap.logical.clone() else {
                    continue;
                };
                let Some(req) = grain.requires.get(&logical) else {
                    // Grant for a logical the manifest no longer
                    // declares — orphan, skip.
                    continue;
                };
                let interface = match req {
                    crate::manifest::Requirement::Egress { .. } => continue,
                    crate::manifest::Requirement::Interface { interface, .. } => {
                        interface.clone()
                    }
                };
                // PROVIDER-BACKED bindings are no longer pushed
                // (docs/self-discovery.md step 5, blocker (b)): the
                // grain pulls them from its Self.held() slots at
                // factory time (SessionRequires::pull_from_self),
                // where the same grant row vends the same
                // session-bound caretaker — one vend path instead of
                // two. Only the platform-synthesized caps ride the
                // handshake: they are the bootstrap (Self itself must
                // arrive somehow), and their impls need no provider
                // dial.
                if !crate::rpc::is_platform_synth(&interface) {
                    continue;
                }
                // Per-binding label: the offer label when the grant
                // carries one (powerbox slot offers, labeled `from:`
                // wiring), else the logical name. `many:` consumers
                // use it to tell bindings apart.
                let label = cap
                    .offer_label
                    .clone()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| logical.clone());
                if interface == "spawn.v1" {
                    use darude_wire::spawn_capnp::spawn;
                    use capnp::capability::FromClientHook;
                    let scope =
                        crate::rpc::spawner::SpawnScope::from_rights_json(&cap.rights_json);
                    let spawn_impl = crate::rpc::spawner::SpawnImpl {
                        db: self.sup.broker.db(),
                        broker: self.sup.broker.clone(),
                        sessions: self.sup.sessions.clone(),
                        starter: starter.clone(),
                        data_dir: self.sup.data_dir.clone(),
                        spawner_instance_id: grain_id.to_string(),
                        authority_cap_id: cap.id.clone(),
                        scope,
                        session_id: "platform-channel".to_string(),
                    };
                    let client: spawn::Client = capnp_rpc::new_client(spawn_impl);
                    out.push(crate::rpc::session_pool::RequiredCap {
                        logical,
                        label,
                        hook: client.into_client_hook(),
                    });
                    continue;
                }
                if interface == "schedule.v1" {
                    use darude_wire::schedule_v1_capnp::schedule;
                    use capnp::capability::FromClientHook;
                    let client: schedule::Client =
                        capnp_rpc::new_client(crate::rpc::schedule::ScheduleImpl {
                            broker: self.sup.broker.clone(),
                            holder_instance_id: grain_id.to_string(),
                            authority_cap_id: cap.id.clone(),
                        });
                    out.push(crate::rpc::session_pool::RequiredCap {
                        logical,
                        label,
                        hook: client.into_client_hook(),
                    });
                    continue;
                }
                if interface == "delegate.v1" {
                    use darude_wire::delegate_v1_capnp::delegate;
                    use capnp::capability::FromClientHook;
                    let client: delegate::Client =
                        capnp_rpc::new_client(crate::rpc::delegate::DelegateImpl {
                            broker: self.sup.broker.clone(),
                            holder_instance_id: grain_id.to_string(),
                            authority_cap_id: cap.id.clone(),
                        });
                    out.push(crate::rpc::session_pool::RequiredCap {
                        logical,
                        label,
                        hook: client.into_client_hook(),
                    });
                    continue;
                }
                if interface == "self.v1" {
                    use darude_wire::self_v1_capnp::self_;
                    use capnp::capability::FromClientHook;
                    let client: self_::Client =
                        capnp_rpc::new_client(crate::rpc::self_cap::SelfImpl {
                            db: self.sup.broker.db(),
                            broker: self.sup.broker.clone(),
                            sessions: self.sup.sessions.clone(),
                            starter: starter.clone(),
                            subject_id: grain_id.to_string(),
                            principal: principal.clone(),
                            authority_cap_id: cap.id.clone(),
                            session_id: "platform-channel".to_string(),
                            rights: serde_json::from_str(&cap.rights_json).unwrap_or_default(),
                            synth: Some(crate::rpc::self_cap::SynthCtx {
                                data_dir: self.sup.data_dir.clone(),
                                cmd_tx: self.sup.cmd_tx(),
                                events: self.sup.snapshot.bus().cloned(),
                                public_scheme: self.sup.public_scheme.clone(),
                                public_host: self.sup.public_host.clone(),
                            }),
                        });
                    out.push(crate::rpc::session_pool::RequiredCap {
                        logical,
                        label,
                        hook: client.into_client_hook(),
                    });
                    continue;
                }
                if interface == "saver.v1" {
                    use darude_wire::saver_capnp::saver;
                    use capnp::capability::FromClientHook;
                    let client: saver::Client =
                        capnp_rpc::new_client(crate::rpc::schedule::SaverImpl {
                            broker: self.sup.broker.clone(),
                            holder_instance_id: grain_id.to_string(),
                            authority_cap_id: cap.id.clone(),
                        });
                    out.push(crate::rpc::session_pool::RequiredCap {
                        logical,
                        label,
                        hook: client.into_client_hook(),
                    });
                    continue;
                }
                if interface == "deliver.v1" {
                    use darude_wire::schedule_v1_capnp::deliver;
                    use capnp::capability::FromClientHook;
                    let client: deliver::Client =
                        capnp_rpc::new_client(crate::rpc::triggers::DeliverImpl {
                            db: self.sup.broker.db(),
                            broker: self.sup.broker.clone(),
                            sessions: self.sup.sessions.clone(),
                            starter: starter.clone(),
                            authority_cap_id: cap.id.clone(),
                        });
                    out.push(crate::rpc::session_pool::RequiredCap {
                        logical,
                        label,
                        hook: client.into_client_hook(),
                    });
                    continue;
                }
                if interface == "powerbox_request.v1" {
                    use darude_wire::powerbox_request_capnp::powerbox_request;
                    use capnp::capability::FromClientHook;
                    let client: powerbox_request::Client =
                        capnp_rpc::new_client(crate::rpc::powerbox::PowerboxRequestImpl {
                            db: self.sup.broker.db(),
                            broker: self.sup.broker.clone(),
                            instance_id: grain_id.to_string(),
                            authority_cap_id: cap.id.clone(),
                            events: self.sup.snapshot.bus().cloned(),
                        });
                    out.push(crate::rpc::session_pool::RequiredCap {
                        logical,
                        label,
                        hook: client.into_client_hook(),
                    });
                    continue;
                }
                if interface == "user-notify.v1" {
                    use darude_wire::user_notify_v1_capnp::user_notify_v1;
                    use capnp::capability::FromClientHook;
                    // A fresh PushCtx per handshake is fine: grain boots
                    // are rare, the VAPID key is one file read, and the
                    // rate limiter is process-global by row id so a
                    // reconnect never refills a budget.
                    let push = std::sync::Arc::new(crate::push::PushCtx::from_parts(
                        &self.sup.data_dir,
                        &self.sup.public_scheme,
                        &self.sup.public_host,
                    ));
                    let client: user_notify_v1::Client =
                        capnp_rpc::new_client(crate::rpc::notify::NotifyImpl {
                            db: self.sup.broker.db(),
                            broker: self.sup.broker.clone(),
                            instance_id: grain_id.to_string(),
                            authority_cap_id: cap.id.clone(),
                            push,
                            limiter: crate::rpc::notify::global_limiter(),
                        });
                    out.push(crate::rpc::session_pool::RequiredCap {
                        logical,
                        label,
                        hook: client.into_client_hook(),
                    });
                    continue;
                }
                if interface == "shelf.v1" {
                    use darude_wire::shelf_capnp::shelf;
                    use capnp::capability::FromClientHook;
                    // The grant's object_id names WHOSE shelf this is
                    // (the grain's owner at grant time — see
                    // install::grant_shelf_caps). The grant chains
                    // under that user's root cap, so suspension kills
                    // it transitively.
                    let client: shelf::Client =
                        capnp_rpc::new_client(crate::rpc::shelf::ShelfImpl {
                            ctx: crate::rpc::shelf::ShelfCtx {
                                db: self.sup.broker.db(),
                                broker: self.sup.broker.clone(),
                                sessions: self.sup.sessions.clone(),
                                starter: starter.clone(),
                                data_dir: self.sup.data_dir.clone(),
                                cmd_tx: self.sup.cmd_tx(),
                                events: self.sup.snapshot.bus().cloned(),
                                public_scheme: self.sup.public_scheme.clone(),
                                public_host: self.sup.public_host.clone(),
                            },
                            user_id: cap.object_id.clone(),
                            authority_cap_id: cap.id.clone(),
                            session_id: "platform-channel".to_string(),
                        });
                    out.push(crate::rpc::session_pool::RequiredCap {
                        logical,
                        label,
                        hook: client.into_client_hook(),
                    });
                    continue;
                }
                // Unreachable: every platform-synth interface matched an
                // arm above. A new synth without an arm is a bug we want
                // loud in logs, not a silent missing binding.
                tracing::warn!(
                    grain = %grain_id, %logical, %interface,
                    "requires resolver: platform-synth interface with no vend arm"
                );
            }
            tracing::debug!(
                grain = %grain_id,
                logicals = ?out.iter().map(|c| c.logical.as_str()).collect::<Vec<_>>(),
                "requires resolver: delivering"
            );
            Ok(out)
        })
    }
}

/// Re-vends durable held caps at a grain's handshake (Mechanism 2,
/// docs/durable-held-caps.md). For each `saved_caps` row whose holder is
/// this grain, hands back a `DurableTriggerHook` keyed by the saved-cap
/// token: calling it re-derives a live cap from the token and applies the
/// Sink's wakeup policy, so the grain just calls its saved caps again
/// after its own hibernation. Rows whose underlying sturdy_ref is gone
/// (forgotten/severed) are skipped and GC'd.
pub struct SupervisorRestoredResolver {
    pub sup: Rc<Supervisor>,
}

impl crate::rpc::session_pool::RestoredResolver for SupervisorRestoredResolver {
    fn resolve_for<'a>(
        &'a self,
        grain_id: &'a str,
        starter: &'a Rc<dyn InstanceStarter>,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<crate::rpc::session_pool::RestoredCap>>> + 'a>>
    {
        Box::pin(async move {
            let saved = self.sup.broker.list_saved_caps(grain_id)?;
            let db = self.sup.broker.db();
            let mut out = Vec::new();
            for row in saved {
                // A saved_cap whose sturdy_ref no longer resolves (the
                // provider forgot it, or a parent grant was severed) is
                // dead — drop the registry row and don't re-vend it.
                let parent_cap_id = match self
                    .sup
                    .broker
                    .restore_sturdy_ref_privileged(&row.token)?
                {
                    Some(sr) => sr.parent_cap_id,
                    None => {
                        let _ = self.sup.broker.delete_saved_cap(grain_id, &row.token);
                        continue;
                    }
                };
                let hook = crate::rpc::triggers::DurableTriggerHook::new(
                    grain_id.to_string(),
                    row.token.clone(),
                    parent_cap_id,
                    db.clone(),
                    self.sup.broker.clone(),
                    self.sup.sessions.clone(),
                    starter.clone(),
                );
                out.push(crate::rpc::session_pool::RestoredCap { token: row.token, hook });
            }
            Ok(out)
        })
    }
}

struct SupervisorCallGuard {
    state: Rc<InstanceState>,
}

impl crate::rpc::CallGuard for SupervisorCallGuard {}

impl Drop for SupervisorCallGuard {
    fn drop(&mut self) {
        let mut count = self.state.active_calls.borrow_mut();
        *count = count.saturating_sub(1);
        // Bump last_seen on call completion too — this is the
        // "natural" timeout-resetter for long-running calls. Without
        // it a 5-minute call could finish, drop the guard, and then
        // hibernate would fire 10s later because last_seen hadn't
        // moved since call entry.
        *self.state.last_seen_at.borrow_mut() = std::time::Instant::now();
    }
}
