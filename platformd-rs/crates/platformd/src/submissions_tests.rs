use super::*;

const ONE: &str = "one";

fn manifest(id: &str, version: &str, extra: &str) -> String {
    format!(
        "id: {id}\nname: Notes\nversion: \"{version}\"\nruntime:\n  type: image\n  \
         image: \"darude.local/notes\"\n  archive: img.tar\n  command: [\"/notes\"]\n{extra}"
    )
}

fn entry(name: &str, kind: u8, body: &[u8]) -> Vec<u8> {
    let mut e = vec![0u8; 512];
    e[..name.len()].copy_from_slice(name.as_bytes());
    e[124..135].copy_from_slice(format!("{:011o}", body.len()).as_bytes());
    e[156] = kind;
    e.extend(body);
    e.resize(e.len().div_ceil(512) * 512, 0);
    e
}

fn sha(body: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(body))
}

/// An archive of `entries` whose index names the image `digest`.
fn archive(digest: &str, entries: &[Vec<u8>]) -> Vec<u8> {
    let index = format!(r#"{{"manifests":[{{"digest":"sha256:{digest}"}}]}}"#);
    let mut tar = entry("index.json", b'0', index.as_bytes());
    tar.extend(entries.concat());
    tar.resize(tar.len() + 1024, 0);
    tar
}

fn image(body: &str) -> Vec<u8> {
    let blob = format!("blobs/sha256/{}", sha(body));
    archive(&sha(body), &[entry("blobs/", b'5', b""), entry(&blob, b'0', body.as_bytes())])
}

struct World {
    db: Db,
    data: PathBuf,
}

impl World {
    fn new() -> Self {
        let db = Db::memory().unwrap();
        db.with(|c| {
            c.execute_batch(
                "INSERT INTO app_packages (id, source_url, source_ref, resolved_commit,
                                           manifest_json, created_at)
                 VALUES ('ws', 'file:///nonexistent', '', '', '{}', 0);
                 INSERT INTO app_instances (id, package_id, name, state_path, route_path, status,
                                            created_at)
                 VALUES ('me', 'ws', 'Workspace', '', '', 'x', 0),
                        ('other', 'ws', 'Other', '', '', 'x', 0);",
            )
        })
        .unwrap();
        let data = std::env::temp_dir().join(format!("darude-sub-{}", uuid::Uuid::new_v4()));
        Self { db, data }
    }

    fn draft(&self) -> Result<Draft> {
        Draft::new(&self.db, &self.data, "me", " why ", false)
    }

    async fn submit(&self, yaml: &str, body: &str) -> Result<(String, String)> {
        self.submit_archive(yaml, &image(body)).await
    }

    async fn submit_archive(&self, yaml: &str, img: &[u8]) -> Result<(String, String)> {
        let mut d = self.draft()?;
        d.write(MANIFEST, yaml.as_bytes()).await?;
        // In pieces, as it arrives over the wire.
        for chunk in img.chunks(700) {
            d.write("img.tar", chunk).await?;
        }
        d.finish(&self.db).await
    }

    /// An app an admin uploaded earlier.
    fn uploaded(&self, id: &str) -> String {
        let dir = self.data.join("packages").join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(MANIFEST), manifest(id, "1", "")).unwrap();
        std::fs::write(dir.join("img.tar"), image(ONE)).unwrap();
        let ws = Path::new("/nonexistent-ws");
        crate::install::install_app_external(&self.db, ws, &dir).unwrap().package_id
    }

    fn files(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.data.join("submissions"))
            .map(|d| d.flatten().map(|e| e.file_name().into_string().unwrap()).collect())
            .unwrap_or_default();
        names.sort();
        names
    }
}

fn refused<T>(r: Result<T>, why: &str) {
    let e = format!("{:#}", r.err().expect("should be refused"));
    assert!(e.contains(why), "{e}");
}

#[tokio::test]
async fn a_new_app_then_a_newer_try_at_it() {
    let w = World::new();
    let (first, summary) = w.submit(&manifest("notes", "1", ""), ONE).await.unwrap();
    assert_eq!(summary, "Notes 1, a new app");
    let p = pending(&w.db).unwrap();
    assert_eq!((p[0].note.as_str(), p[0].package_id.as_deref()), ("why", None));

    let (second, _) = w.submit(&manifest("notes", "2", ""), ONE).await.unwrap();
    assert_eq!(status(&w.db, "me", &first).unwrap(), "replaced");
    assert_eq!(pending(&w.db).unwrap().len(), 1);
    assert_eq!(w.files(), std::slice::from_ref(&second), "the replaced one's files are gone");
    refused(status(&w.db, "other", &second), "no submission");
}

#[tokio::test]
async fn an_update_names_the_app_it_changes() {
    let w = World::new();
    let app = w.uploaded("notes");
    refused(w.submit(&manifest("notes", "1", ""), ONE).await, "already published");
    let (_, summary) = w.submit(&manifest("notes", "2", ""), "two").await.unwrap();
    assert_eq!(summary, "Notes 1 → 2");
    assert_eq!(pending(&w.db).unwrap()[0].package_id.as_deref(), Some(app.as_str()));
    // Submitting changed nothing about the app itself.
    assert_eq!(releases::current(&w.db, &app).unwrap().unwrap().version, "1");

    w.uploaded("notes");
    refused(w.submit(&manifest("notes", "3", ""), "three").await, "2 uploaded apps");
    w.db.with(|c| c.execute("UPDATE app_packages SET origin = 'workspace'", [])).unwrap();
    refused(w.submit(&manifest("notes", "3", ""), "three").await, "ships with Darude");
    assert_eq!(w.files().len(), 1, "refused uploads leave nothing behind");
}

/// The manifest is the grain's own words. None of its paths may lead out of
/// the package, where an icon would be served or a template copied.
#[tokio::test]
async fn nothing_reaches_outside_the_package() {
    let w = World::new();
    let secret = w.data.join("secret");
    std::fs::create_dir_all(&w.data).unwrap();
    std::fs::write(&secret, "s").unwrap();
    let abs = secret.to_str().unwrap();
    for path in ["../secret", abs, "a/../../secret", ".hidden", "", "./x"] {
        let mut d = w.draft().unwrap();
        refused(d.write(path, b"x").await, "not a file inside");
    }
    for icon in ["../secret", "../../secret", abs] {
        let yaml = manifest("notes", "1", &format!("icon: \"{icon}\"\n"));
        refused(w.submit(&yaml, ONE).await, "not a file inside");
    }
    let yaml = manifest("notes", "1", "icon: missing.svg\n");
    refused(w.submit(&yaml, ONE).await, "was not sent");
    let yaml = manifest("notes", "1", "").replace("archive: img.tar", "archive: ../../secret");
    refused(w.submit(&yaml, ONE).await, "not a file inside");
    let yaml = manifest("notes", "1", "template: ../../instances/other/state\n");
    refused(w.submit(&yaml, ONE).await, "template");
    assert_eq!(std::fs::read_to_string(&secret).unwrap(), "s");
}

/// Unpacked images are cached by digest, so an archive that lies about its
/// own would put its files in another app's place.
#[tokio::test]
async fn an_image_cannot_claim_anothers_digest() {
    let w = World::new();
    let (theirs, mine) = (sha("theirs"), sha("mine"));
    let at = |d: &str| format!("blobs/sha256/{d}");
    let good = entry(&at(&mine), b'0', b"mine");
    for (tar, why) in [
        (archive(&theirs, &[entry(&at(&theirs), b'0', b"mine")]), "don't match"),
        (archive(&theirs, std::slice::from_ref(&good)), "doesn't contain"),
        (archive("../../x", std::slice::from_ref(&good)), "doesn't contain"),
        // Ways to show this check one thing and the extractor another.
        (archive(&mine, &[good.clone(), entry("index.json", b'0', b"{}")]), "twice"),
        (archive(&mine, &[good.clone(), entry("./index.json", b'0', b"{}")]), "twice"),
        (archive(&mine, &[good.clone(), entry("blobs/../index.json", b'0', b"{}")]), "unexpected"),
        (archive(&mine, &[good.clone(), entry("x", b'x', b"path=index.json")]), "plain tar"),
        (archive(&mine, &[good.clone(), entry("x", b'L', b"index.json")]), "plain tar"),
        (archive(&mine, &[good.clone(), entry(&at("b"), b'2', b"")]), "plain tar"),
    ] {
        refused(w.submit_archive(&manifest("notes", "1", ""), &tar).await, why);
    }
    w.submit(&manifest("notes", "1", ""), "mine").await.unwrap();
}

/// The same check for what an admin uploads, where an image may also be a
/// layout directory, or absent.
#[test]
fn an_uploaded_image_must_match_its_digest() {
    let w = World::new();
    let dir = w.data.join("pkg");
    std::fs::create_dir_all(&dir).unwrap();
    let digest = sha("theirs");
    let blob = format!("blobs/sha256/{digest}");
    std::fs::write(dir.join(MANIFEST), manifest("notes", "1", "")).unwrap();
    releases::verify_upload(&dir).unwrap();

    std::fs::write(dir.join("img.tar"), image("theirs")).unwrap();
    releases::verify_upload(&dir).unwrap();
    let forged = archive(&digest, &[entry(&blob, b'0', b"mine")]);
    std::fs::write(dir.join("img.tar"), forged).unwrap();
    refused(releases::verify_upload(&dir), "don't match");

    std::fs::remove_file(dir.join("img.tar")).unwrap();
    let layout = dir.join("img.tar");
    std::fs::create_dir_all(layout.join("blobs/sha256")).unwrap();
    let index = format!(r#"{{"manifests":[{{"digest":"sha256:{digest}"}}]}}"#);
    std::fs::write(layout.join("index.json"), index).unwrap();
    refused(releases::verify_upload(&dir), "doesn't contain");
    std::fs::write(layout.join(&blob), "theirs").unwrap();
    releases::verify_upload(&dir).unwrap();
    std::fs::write(layout.join(&blob), "mine").unwrap();
    refused(releases::verify_upload(&dir), "don't match");
}

#[tokio::test]
async fn a_grain_can_only_queue_so_much() {
    let w = World::new();
    let open = w.draft().unwrap();
    refused(w.draft(), "still under way");
    drop(open);
    let mut d = w.draft().unwrap();
    for n in 0..MAX_FILES {
        d.write(&format!("f{n}"), b"x").await.unwrap();
    }
    refused(d.write("one-more", b"x").await, "at most");
    drop(d);
    for n in 0..MAX_OPEN {
        w.submit(&manifest(&format!("app{n}"), "1", ""), ONE).await.unwrap();
    }
    refused(w.draft(), "already waiting");
}

#[tokio::test]
async fn decisions_happen_once_and_survive_a_restart() {
    let w = World::new();
    let (id, _) = w.submit(&manifest("notes", "1", ""), ONE).await.unwrap();
    claim(&w.db, &id).unwrap();
    refused(claim(&w.db, &id), "no longer waiting");
    assert_eq!(status(&w.db, "me", &id).unwrap(), "pending");
    // Died half-way through deciding, with an upload under way too.
    std::fs::create_dir_all(w.data.join("submissions/draft-me")).unwrap();
    recover(&w.db, &w.data).unwrap();
    assert_eq!(w.files(), std::slice::from_ref(&id));
    claim(&w.db, &id).unwrap();
    resolve(&w.db, &id, "denied", "admin").unwrap();
    assert_eq!(status(&w.db, "me", &id).unwrap(), "denied");
    recover(&w.db, &w.data).unwrap();
    assert!(w.files().is_empty());
}
