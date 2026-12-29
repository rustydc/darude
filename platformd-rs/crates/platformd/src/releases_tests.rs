use super::*;
use std::io::Cursor;

fn manifest(version: &str, extra: &str) -> String {
    format!(
        "id: notes\nname: Notes\nversion: \"{version}\"\nruntime:\n  type: image\n  \
         image: \"darude.local/notes\"\n  archive: img.tar\n  command: [\"/notes\"]\n{extra}"
    )
}

fn grain(extra: &str) -> GrainConfig {
    parse_manifest(&manifest("1", extra)).unwrap().grain
}

fn index(digest: &str) -> Vec<u8> {
    format!(r#"{{"schemaVersion":2,"manifests":[{{"digest":"{digest}"}}]}}"#).into_bytes()
}

fn member(name: &str, body: &[u8]) -> Vec<u8> {
    let mut h = vec![0u8; 512];
    h[..name.len()].copy_from_slice(name.as_bytes());
    let size = format!("{:011o}", body.len());
    h[124..124 + size.len()].copy_from_slice(size.as_bytes());
    h.extend_from_slice(body);
    h.resize(h.len().div_ceil(512) * 512, 0);
    h
}

/// An app dir in a scratch workspace: (workspace, app dir).
fn app_dir(yaml: &str, image: Option<&str>) -> (PathBuf, PathBuf) {
    let ws = std::env::temp_dir().join(format!("darude-rel-{}", uuid::Uuid::new_v4()));
    let dir = ws.join("notes");
    std::fs::create_dir_all(&dir).unwrap();
    write_app(&dir, yaml, image);
    (ws.canonicalize().unwrap(), dir.canonicalize().unwrap())
}

fn write_app(dir: &Path, yaml: &str, image: Option<&str>) {
    std::fs::write(dir.join("darude.app.yaml"), yaml).unwrap();
    if let Some(d) = image {
        let mut tar = member("blobs/sha256/aa", &[7u8; 1300]);
        tar.extend(member("index.json", &index(d)));
        tar.extend([0u8; 1024]);
        std::fs::write(dir.join("img.tar"), tar).unwrap();
    }
}

#[test]
fn finds_the_index_behind_the_layers() {
    let mut tar = member("./blobs/x", &[1; 5000]);
    tar.extend(member("./index.json", &index("sha256:abc")));
    let found = read_tar_member(&mut Cursor::new(&tar), "index.json").unwrap();
    assert_eq!(digest_from_index(&found).unwrap(), "sha256:abc");
    // Missing, cut short, or ending in tar's zero blocks: an error each time.
    let mut none = member("x", b"y");
    assert!(read_tar_member(&mut Cursor::new(&none), "index.json").is_err());
    none.extend([0u8; 1024]);
    assert!(read_tar_member(&mut Cursor::new(&none), "index.json").is_err());
    assert!(read_tar_member(&mut Cursor::new(&tar[..700]), "index.json").is_err());
}

#[test]
fn tar_sizes_in_both_encodings() {
    assert_eq!(tar_size(b"00000001750\0").unwrap(), 1000);
    assert_eq!(tar_size(&[0x80, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0]).unwrap(), 8 << 30);
    assert!(tar_size(&[0xff; 12]).is_err());
    assert!(tar_size(b"zzzzzzzzzzz\0").is_err());
}

#[test]
fn digest_covers_the_image_not_just_the_manifest() {
    let yaml = manifest("1", "");
    let a = release_digest(&yaml, Some("sha256:a"));
    assert_eq!(a, release_digest(&yaml, Some("sha256:a")));
    assert_ne!(a, release_digest(&yaml, Some("sha256:b")));
    assert_ne!(a, release_digest(&yaml, None));
    assert_ne!(a, release_digest(&manifest("2", ""), Some("sha256:a")));
}

#[test]
fn an_archive_that_contradicts_its_pin_is_refused() {
    let pinned =
        manifest("1", "").replace("darude.local/notes", "darude.local/notes@sha256:expected");
    let (_ws, dir) = app_dir(&pinned, Some("sha256:other"));
    assert!(read_candidate(&dir).err().unwrap().to_string().contains("pins"));
    write_app(&dir, &pinned, Some("sha256:expected"));
    assert_eq!(read_candidate(&dir).unwrap().image_digest.as_deref(), Some("sha256:expected"));
}

#[test]
fn launches_pin_the_release_image() {
    let (ws, dir) = app_dir(&manifest("1", ""), Some("sha256:one"));
    let db = Db::memory().unwrap();
    let pkg = crate::install::install_app(&db, &ws, &dir).unwrap();
    let r = current(&db, &pkg.package_id).unwrap().unwrap();
    assert_eq!(r.pinned_image("darude.local/notes").unwrap(), "darude.local/notes@sha256:one");
    assert_eq!(r.pinned_image("x@sha256:old").unwrap(), "x@sha256:one");
}

#[test]
fn a_rebuilt_workspace_app_becomes_a_new_release_and_keeps_its_approval() {
    let (ws, dir) = app_dir(&manifest("1", ""), Some("sha256:one"));
    let db = Db::memory().unwrap();
    let broker = Broker::new(db.clone()).unwrap();
    let id = crate::install::install_app(&db, &ws, &dir).unwrap().package_id;
    let first = current(&db, &id).unwrap().unwrap();
    broker.grant_privileged_isolation(&first.digest, "host-kernel", "", "admin").unwrap();

    sync(&db, &broker, &id).unwrap();
    assert_eq!(current(&db, &id).unwrap().unwrap().id, first.id, "nothing changed on disk");

    // Same manifest, new code: the case the old manifest-only digest missed.
    write_app(&dir, &manifest("1", ""), Some("sha256:two"));
    sync(&db, &broker, &id).unwrap();
    let second = current(&db, &id).unwrap().unwrap();
    assert_ne!(second.id, first.id);
    assert_eq!(second.image_digest.as_deref(), Some("sha256:two"));
    let tier = |d: &str| broker.privileged_tier_for_digest(Some(d)).unwrap();
    assert_eq!(tier(&second.digest).as_deref(), Some("host-kernel"));

    // Once revoked, the next release does not bring it back.
    broker.revoke_privileged_isolation(&second.digest, "admin").unwrap();
    write_app(&dir, &manifest("1", ""), Some("sha256:three"));
    sync(&db, &broker, &id).unwrap();
    assert_eq!(tier(&current(&db, &id).unwrap().unwrap().digest), None);

    // An archive missing mid-rebuild leaves the last good release current.
    std::fs::remove_file(dir.join("img.tar")).unwrap();
    sync(&db, &broker, &id).unwrap();
    let now = current(&db, &id).unwrap().unwrap();
    assert_eq!(now.image_digest.as_deref(), Some("sha256:three"));
}

#[test]
fn uploads_never_pick_up_changes_or_approvals_by_themselves() {
    let (_, dir) = app_dir(&manifest("1", ""), Some("sha256:one"));
    let (elsewhere, _) = app_dir(&manifest("1", ""), None);
    let db = Db::memory().unwrap();
    let broker = Broker::new(db.clone()).unwrap();
    let id = crate::install::install_app_external(&db, &elsewhere, &dir).unwrap().package_id;
    let first = current(&db, &id).unwrap().unwrap();
    broker.grant_privileged_isolation(&first.digest, "host-kernel", "", "admin").unwrap();
    assert!(!updates_itself(&db, &id).unwrap());

    write_app(&dir, &manifest("2", ""), Some("sha256:two"));
    sync(&db, &broker, &id).unwrap();
    assert_eq!(current(&db, &id).unwrap().unwrap().id, first.id);

    let c = read_candidate(&dir).unwrap();
    let (second, new) = record(&db, &id, &dir, &c, Some("admin")).unwrap();
    assert!(new);
    assert_eq!(broker.privileged_tier_for_digest(Some(&second.digest)).unwrap(), None);
    // The same bytes again are the same release.
    let (again, new) = record(&db, &id, &dir, &c, Some("admin")).unwrap();
    assert!(!new && again.id == second.id);
}

/// The Docker deployment keeps its data dir inside the workspace root.
#[test]
fn an_upload_is_an_upload_even_under_the_workspace_root() {
    let (root, _) = app_dir(&manifest("1", ""), None);
    let data = root.join("data");
    let dir = data.join("packages/p");
    std::fs::create_dir_all(&dir).unwrap();
    write_app(&dir, &manifest("1", ""), Some("sha256:one"));
    let db = Db::memory().unwrap();
    let broker = Broker::new(db.clone()).unwrap();
    let id = crate::install::install_app_external(&db, &root, &dir).unwrap().package_id;
    assert!(!updates_itself(&db, &id).unwrap());

    // One misfiled earlier is put right at boot, adopted already or not.
    for reset in ["", ", current_release_id = NULL"] {
        db.with(|c| c.execute(&format!("UPDATE app_packages SET origin = 'workspace'{reset}"), []))
            .unwrap();
        adopt_all(&db, &broker, &root, &data).unwrap();
        assert!(!updates_itself(&db, &id).unwrap());
    }
}

#[test]
fn packages_from_before_releases_are_adopted_with_their_approval() {
    let (ws, dir) = app_dir(&manifest("1", ""), Some("sha256:one"));
    let db = Db::memory().unwrap();
    let broker = Broker::new(db.clone()).unwrap();
    db.with(|c| {
        c.execute_batch(&format!(
            "INSERT INTO app_packages (id, source_url, source_ref, resolved_commit,
                                       manifest_json, created_at, content_digest)
             VALUES ('p', 'file://{}', 'local', 'local', '{{}}', 0, 'sha256:manifest-only'),
                    ('gone', 'file:///nonexistent', 'local', 'local', '{{}}', 0, NULL);
             INSERT INTO app_instances (id, package_id, name, state_path, route_path, status,
                                        created_at)
             VALUES ('i', 'p', 'Notes', '/x', '/', 'installed', 0),
                    ('j', 'gone', 'Lost', '/x', '/', 'installed', 0);",
            dir.display()
        ))
    })
    .unwrap();
    broker.grant_privileged_isolation("sha256:manifest-only", "host-kernel", "", "admin").unwrap();

    for _ in 0..2 {
        adopt_all(&db, &broker, &ws, Path::new("/nonexistent-data")).unwrap();
    }
    let r = for_instance(&db, "i").unwrap().unwrap();
    assert_eq!(r.image_digest.as_deref(), Some("sha256:one"));
    assert!(updates_itself(&db, "p").unwrap());
    let tier = broker.privileged_tier_for_digest(Some(&r.digest)).unwrap();
    assert_eq!(tier.as_deref(), Some("host-kernel"));
    assert!(for_instance(&db, "j").unwrap().is_none(), "one bad package blocks nothing");
}

#[test]
fn added_access_names_only_what_is_new() {
    let none = grain("");
    let added = |a: &str, b: &str| added_access(&grain(a), &grain(b));
    let any = "requires:\n  net: { egress: true }\n";
    let one = "requires:\n  net: { egress: [a.com] }\n";
    let two = "requires:\n  net: { egress: [a.com, b.com] }\n";
    assert_eq!(added_access(&none, &grain(any)), ["Internet access to any site"]);
    assert_eq!(added(one, two), ["Internet access to b.com"]);
    assert_eq!(added(one, any), ["Internet access to any site"]);
    assert!(added(any, one).is_empty());
    assert!(added(two, one).is_empty());
    assert!(added(any, "").is_empty());

    // Slots the owner must connect, and a read-only Self, are not access.
    let slots = "requires:\n  llm: { interface: llm.chat.v1, rights: [complete] }\n  \
                 self: { interface: self.v1, rights: [read] }\n";
    assert!(added("", slots).is_empty());

    let own = "requires:\n  s: { interface: spawn.v1 }\n";
    let star = "requires:\n  s: { interface: spawn.v1, rights: [\"spawn:*\"] }\n";
    assert_eq!(added("", own), ["Start more copies of itself"]);
    assert_eq!(added(own, star), ["Start any app you can launch"]);
    assert!(added(star, own).is_empty());

    let ping = "requires:\n  n: { interface: user-notify.v1 }\ncaps: [CAP_CHOWN]\n";
    assert_eq!(
        added("", ping),
        [
            "Send notifications to users who opt in",
            "Extra privileges inside its sandbox (CAP_CHOWN)"
        ]
    );
    assert!(added(ping, ping).is_empty());
}
