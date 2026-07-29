// Emit the OCI config.json for running llm-fake under runsc, via the REAL
// darude_sandbox::build_oci_config. Exercises the production bundle builder.
//
//   gen-bundle <rootfs-dir> <run-host-src> <out-config.json>
//
// rootfs-dir   readonly root holding /darude/bin/llm-fake (+ its libs)
// run-host-src host dir bind-mounted at /darude/run (where session.sock lands)

use darude_sandbox::{build_oci_config, OciBind, OciGrainSpec, OciResourceLimits};
use std::path::PathBuf;

fn main() {
    let a: Vec<String> = std::env::args().collect();
    if a.len() != 4 {
        eprintln!("usage: gen-bundle <rootfs-dir> <run-host-src> <out-config.json>");
        std::process::exit(2);
    }
    let spec = OciGrainSpec {
        rootfs: PathBuf::from(&a[1]),
        root_readonly: true,
        command: vec!["/darude/bin/llm-fake".into()],
        env: vec![(
            "DARUDE_SESSION_SOCKET".into(),
            "/darude/run/session.sock".into(),
        )],
        binds: vec![OciBind {
            source: PathBuf::from(&a[2]),
            destination: "/darude/run".into(),
            readonly: false,
        }],
        cwd: "/".into(),
        // Representative per-grain caps for an untrusted grain. (Not enforced
        // under --ignore-cgroups, but they belong in the spec.)
        limits: OciResourceLimits {
            memory_bytes: Some(256 * 1024 * 1024),
            pids: Some(256),
            ..Default::default()
        },
        cgroups_path: None,
        caps: vec![],
        hostname: None,
    };
    let cfg = build_oci_config(&spec);
    std::fs::write(&a[3], serde_json::to_string_pretty(&cfg).unwrap())
        .unwrap_or_else(|e| panic!("write {}: {e}", a[3]));
}
