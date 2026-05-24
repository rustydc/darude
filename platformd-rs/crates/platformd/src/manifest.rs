// darude.app.yaml schema — direct port of packages/runtime/src/manifest.ts.
// Heterogeneous `requires` is intentional: interface caps and platform
// caps (just net.egress for now) ride the same map.

use anyhow::{anyhow, Result};
use serde::Deserialize;
use serde_yaml::Value as Yaml;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Deserialize)]
// Don't `deny_unknown_fields` — the TS manifest has fields we ignore
// in the Rust port (e.g. `storage` for SQLite-backed apps). Future
// fields land here as needed.
pub struct Manifest {
    pub id: String,
    pub name: String,
    pub version: String,
    pub runtime: RuntimeSpec,
    #[serde(default)]
    pub routes: Vec<HttpRoute>,
    #[serde(default)]
    pub provides: Vec<ProvidesEntry>,
    /// Heterogeneous; parsed in a second pass via from_yaml so we can
    /// dispatch on `egress` vs `interface` without leaning on serde
    /// untagged (which silently swallows mistypes).
    #[serde(default, skip)]
    pub requires: BTreeMap<String, Requirement>,
    #[serde(default)]
    pub permissions: Vec<String>,
    /// Hibernation policy. When present and `idle_secs > 0`, the
    /// supervisor SIGTERMs this instance after it's been Ready and
    /// unused for `idle_secs` seconds. Wake-on-call (phase 1) brings
    /// it back on the next cross-grain method. Absent/None = never
    /// hibernate; same behavior as the pre-phase-4 supervisor.
    #[serde(default)]
    pub hibernate: Option<HibernatePolicy>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct HibernatePolicy {
    /// Idle threshold in seconds. The supervisor checks every
    /// ~10s; actual hibernation lags by at most that interval.
    pub idle_secs: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum RuntimeSpec {
    Node {
        entrypoint: String,
        #[serde(default)]
        binds: Vec<String>,
    },
    Command {
        command: Vec<String>,
        #[serde(default)]
        binds: Vec<String>,
    },
}

impl RuntimeSpec {
    pub fn binds(&self) -> &[String] {
        match self {
            RuntimeSpec::Node { binds, .. } => binds,
            RuntimeSpec::Command { binds, .. } => binds,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct HttpRoute {
    pub path: String,
    #[serde(rename = "type")]
    pub kind: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ProvidesEntry {
    pub interface: String,
    #[serde(default)]
    pub rights: Vec<String>,
}

#[derive(Debug, Clone)]
pub enum Requirement {
    Interface { interface: String, rights: Vec<String> },
    Egress { enabled: bool },
}

pub fn parse(raw: &str) -> Result<Manifest> {
    let yaml: Yaml = serde_yaml::from_str(raw)?;
    // First: pull `requires` out and stash it; we parse the heterogeneous
    // shape manually after the strict-typed pass.
    let mut yaml = yaml;
    let requires_yaml = if let Some(map) = yaml.as_mapping_mut() {
        map.remove("requires").unwrap_or(Yaml::Null)
    } else {
        Yaml::Null
    };

    let mut m: Manifest = serde_yaml::from_value(yaml)
        .map_err(|e| anyhow!("manifest parse: {e}"))?;

    // Now decode requires manually.
    if let Yaml::Mapping(map) = requires_yaml {
        for (k, v) in map {
            let logical = k.as_str().ok_or_else(|| anyhow!("manifest: requires key not a string"))?.to_string();
            let entry = v.as_mapping().ok_or_else(|| anyhow!("manifest: requires.{logical} not a map"))?;
            // egress-style: { egress: true|false } or logical == "net"
            if logical == "net" || entry.iter().any(|(k, _)| k.as_str() == Some("egress")) {
                let enabled = entry
                    .get(&Yaml::String("egress".into()))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                m.requires.insert(logical, Requirement::Egress { enabled });
            } else if let Some(Yaml::String(iface)) =
                entry.get(&Yaml::String("interface".into()))
            {
                let rights = entry
                    .get(&Yaml::String("rights".into()))
                    .and_then(|v| v.as_sequence())
                    .map(|s| {
                        s.iter()
                            .filter_map(|x| x.as_str().map(|s| s.to_string()))
                            .collect()
                    })
                    .unwrap_or_default();
                m.requires
                    .insert(logical, Requirement::Interface { interface: iface.clone(), rights });
            } else {
                return Err(anyhow!("manifest: requires.{logical} unrecognized"));
            }
        }
    }
    Ok(m)
}

pub fn manifest_egress(m: &Manifest) -> bool {
    match m.requires.get("net") {
        Some(Requirement::Egress { enabled }) => *enabled,
        _ => false,
    }
}

/// True iff the app needs a Cap'n Web/capnp handshake (i.e. it
/// provides or requires an interface). Pure-HTTP apps (collab-notes,
/// wave) get readiness from the http.sock appearing instead.
pub fn manifest_needs_rpc(m: &Manifest) -> bool {
    if !m.provides.is_empty() {
        return true;
    }
    m.requires
        .values()
        .any(|r| matches!(r, Requirement::Interface { .. }))
}

pub fn manifest_has_http(m: &Manifest) -> bool {
    m.routes.iter().any(|r| r.kind == "http")
}

pub fn manifest_command(m: &Manifest, node_path: &str) -> Vec<String> {
    match &m.runtime {
        RuntimeSpec::Node { entrypoint, .. } => vec![node_path.to_string(), entrypoint.clone()],
        RuntimeSpec::Command { command, .. } => command.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_basic_chat_manifest() {
        let yaml = r#"
id: basic-chat
name: Basic Chat
version: 0.1.0
runtime:
  type: node
  entrypoint: dist/server.js
routes:
  - path: /
    type: http
provides:
  - interface: llm.chat.v1
    rights: []
requires:
  llm:
    interface: llm.chat.v1
    rights: []
"#;
        let m = parse(yaml).unwrap();
        assert_eq!(m.id, "basic-chat");
        match &m.runtime {
            RuntimeSpec::Node { entrypoint, .. } => assert_eq!(entrypoint, "dist/server.js"),
            _ => panic!("expected node"),
        }
        assert!(manifest_has_http(&m));
        assert!(manifest_needs_rpc(&m));
        assert!(!manifest_egress(&m));
        match m.requires.get("llm").unwrap() {
            Requirement::Interface { interface, .. } => assert_eq!(interface, "llm.chat.v1"),
            _ => panic!("wrong kind"),
        }
    }

    #[test]
    fn parses_egress() {
        let yaml = r#"
id: foo
name: Foo
version: 0.1.0
runtime: { type: command, command: ["/bin/true"] }
requires:
  net:
    egress: true
"#;
        let m = parse(yaml).unwrap();
        assert!(manifest_egress(&m));
        assert!(!manifest_needs_rpc(&m));
    }
}
