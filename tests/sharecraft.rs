//! The ShareCraft connector, against a stand-in server (tests/common/sharecraft_standin.rs).

mod common;

use common::sharecraft_standin::{FakeShareCraft, KEY, LIBRARY};
use drivecraft::catalog::{Catalog, Mode};
use drivecraft::engine::{Engine, Options, Report};
use drivecraft::pipe::Holds;
use drivecraft::remote::*;
use drivecraft::sharecraft::ShareCraftRemote;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

fn sha(b: &[u8]) -> String {
    Sha256::digest(b).iter().map(|x| format!("{x:02x}")).collect()
}

fn remote(fake: &FakeShareCraft) -> ShareCraftRemote {
    ShareCraftRemote::new(fake.url(), KEY.to_string())
}

/// Read a whole listing or change list the way the engine does.
async fn read_all(r: &ShareCraftRemote, mut link: Option<String>) -> (Vec<RemoteItem>, String) {
    let mut items = Vec::new();
    loop {
        let page = r.delta(LIBRARY, link.as_deref()).await.expect("page");
        items.extend(page.items);
        if let Some(d) = page.delta_link {
            return (items, d);
        }
        link = Some(page.next_link.expect("next or bookmark"));
    }
}

fn by_name<'a>(items: &'a [RemoteItem], name: &str) -> &'a RemoteItem {
    items.iter().find(|i| i.name == name).unwrap_or_else(|| panic!("no {name} in {items:?}"))
}

// ------------------------------------------------------------ the connector --

#[tokio::test]
async fn first_listing_then_changes() {
    let fake = FakeShareCraft::start().await;
    for n in ["a.txt", "b.txt", "docs/c.txt", "docs/d.txt"] {
        fake.put(n, n.as_bytes());
    }
    fake.set_page_size(2);
    let r = remote(&fake);

    // The first read has no bookmark, and comes in pages.
    let first = r.delta(LIBRARY, None).await.unwrap();
    assert!(first.next_link.is_some() && first.delta_link.is_none());
    let (items, bookmark) = read_all(&r, None).await;
    // The library's root is among them, since the server does not list it.
    let root = items.iter().find(|i| i.is_root).expect("root");
    assert_eq!(root.id, LIBRARY);
    assert_eq!(root.parent_id, None);
    assert_eq!(items.iter().filter(|i| !i.is_root).count(), 5, "{items:?}");
    let a = by_name(&items, "a.txt");
    assert_eq!(a.kind, ItemKind::File);
    assert_eq!(a.hash.as_deref(), Some(sha(b"a.txt").as_str()));
    assert_eq!(a.parent_id.as_deref(), Some(LIBRARY));
    assert!(a.etag.is_some() && a.mtime_ns.is_some());
    assert_eq!(by_name(&items, "docs").kind, ItemKind::Folder);
    assert_eq!(fake.listing_starts(), 2);

    // Later: what changed, read again until nothing more comes (two at a time here).
    fake.set_change_cap(2);
    fake.put("e.txt", b"new");
    fake.put("a.txt", b"a changed");
    fake.remove("b.txt");
    fake.lose_access("docs/d.txt");
    fake.set_live("docs/c.txt", true);
    fake.relist_root();
    let before = fake.count_requests("after=");
    let (changes, _next) = read_all(&r, Some(bookmark)).await;
    assert!(fake.count_requests("after=") - before >= 3, "kept asking until empty");
    assert_eq!(by_name(&changes, "e.txt").size, 3);
    assert_eq!(by_name(&changes, "a.txt").hash.as_deref(), Some(sha(b"a changed").as_str()));
    assert!(by_name(&changes, "c.txt").live);
    let gone: Vec<&RemoteItem> = changes.iter().filter(|i| i.deleted).collect();
    assert_eq!(gone.len(), 2, "{changes:?}");
    assert!(gone.iter().any(|g| !g.no_access));
    assert!(gone.iter().any(|g| g.no_access));
    let root = changes.iter().find(|i| i.is_root).expect("root relist");
    assert!(root.relist);
    // Nothing more: an empty read is the bookmark again.
    let (none, _) = read_all(&r, Some(_next)).await;
    assert!(none.is_empty());
}

#[tokio::test]
async fn start_again_mid_run_relists_without_deleting() {
    let fake = FakeShareCraft::start().await;
    for n in ["a.txt", "b.txt", "c.txt", "d.txt", "e.txt"] {
        fake.put(n, n.as_bytes());
    }
    fake.set_page_size(2);
    let rig = Rig::sharecraft(&fake);
    let r1 = rig.run().await.unwrap();
    assert_eq!(r1.downloaded, 5);

    // The bookmark ages out (the server answers 410 start_again to the bookmark read),
    // c.txt goes without a word in the change list, and the new listing fails on its
    // second page.
    fake.expire_bookmarks();
    fake.remove_silently("c.txt");
    fake.fault("page=", 0, 1, 422, json!({"error": "invalid_request"}));
    let starts = fake.listing_starts();
    let err = rig.run().await.expect_err("the listing was cut off");
    assert_eq!(
        format!("{err:#}"),
        "reading changes from the server: server error 422 (invalid_request)"
    );
    assert_eq!(fake.listing_starts() - starts, 1, "one fresh listing");
    // Nothing was deleted on the strength of a listing that was never finished.
    for n in ["a.txt", "b.txt", "c.txt", "d.txt", "e.txt"] {
        assert!(rig.path(n).exists(), "{n} was deleted from a half-read list");
    }

    // The next run goes on with that listing, reads the rest, and only then judges.
    rig.run().await.unwrap();
    assert_eq!(fake.listing_starts() - starts, 1, "still one fresh listing");
    assert!(!rig.path("c.txt").exists(), "gone from the complete listing, unchanged here");
    for n in ["a.txt", "b.txt", "d.txt", "e.txt"] {
        assert!(rig.path(n).exists(), "{n}");
    }

    // A 410 on a later read of one run's change list (the floor passed while reading):
    // one fresh listing, and the edits already read are not lost.
    fake.set_change_cap(1);
    fake.put("d.txt", b"d two");
    fake.put("e.txt", b"e two");
    fake.fault("after=", 1, 1, 410, json!({"error": "start_again"}));
    let starts = fake.listing_starts();
    rig.run().await.unwrap();
    assert_eq!(fake.listing_starts() - starts, 1, "one fresh listing");
    assert_eq!(rig.read("d.txt").as_deref(), Some("d two"));
    assert_eq!(rig.read("e.txt").as_deref(), Some("e two"));
    assert!(rig.path("a.txt").exists() && rig.path("b.txt").exists());
}

#[tokio::test]
async fn upload_resumes_after_cut() {
    let fake = FakeShareCraft::start().await;
    let mut r = remote(&fake);
    r.chunk_size = 1000;
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("big.bin");
    let data: Vec<u8> = (0..2500u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(&src, &data).unwrap();

    // The first chunk is cut off after 400 bytes and the server answers 500.
    fake.cut_next_chunk(400, 500);
    let item = r
        .upload(LIBRARY, UploadTarget::New { parent_id: LIBRARY, name: "big.bin" }, &src, Some(1_700_000_000_123_456_789))
        .await
        .unwrap();
    assert_eq!(fake.read("big.bin").unwrap(), data);
    assert_eq!(fake.put_offsets(), vec![0, 400, 1400, 2400], "resumed from what arrived");
    assert!(fake.count_requests("GET /api/uploads/") >= 1);
    assert_eq!(item.hash.as_deref(), Some(sha(&data).as_str()));
    assert_eq!(item.size, 2500);
    assert_eq!(item.mtime_ns, Some(1_700_000_000_123_456_789));

    // A new file is sent with no base at all; a new version names the one it was made from.
    let starts = fake.upload_starts();
    assert!(starts[0].get("base").is_none(), "{}", starts[0]);
    assert_eq!(starts[0]["parent"], LIBRARY);
    assert_eq!(starts[0]["name"], "big.bin");
    assert_eq!(starts[0]["sha256"], sha(&data));
    assert_eq!(starts[0]["size"], 2500);
    let data2: Vec<u8> = data.iter().rev().cloned().collect();
    std::fs::write(&src, &data2).unwrap();
    let again = r
        .upload(LIBRARY, UploadTarget::Replace { item_id: &item.id, etag: item.etag.as_deref() }, &src, None)
        .await
        .unwrap();
    assert_eq!(fake.read("big.bin").unwrap(), data2);
    assert_eq!(again.id, item.id);
    assert_ne!(again.etag, item.etag);
    let starts = fake.upload_starts();
    assert_eq!(starts[1]["doc"], item.id.as_str());
    assert_eq!(starts[1]["base"], item.etag.as_deref().unwrap());
    // No etag known: no base is sent, never "" (the server then sees a stale one).
    let none = r.upload(LIBRARY, UploadTarget::Replace { item_id: &item.id, etag: None }, &src, None).await;
    assert!(matches!(none, Err(RemoteError::Conflict(_))), "{none:?}");
    assert!(fake.upload_starts()[2].get("base").is_none());

    // Someone else changed it meanwhile: a conflict, nothing overwritten.
    fake.put("big.bin", b"theirs");
    let stale = r
        .upload(LIBRARY, UploadTarget::Replace { item_id: &item.id, etag: again.etag.as_deref() }, &src, None)
        .await;
    assert!(matches!(stale, Err(RemoteError::Conflict(_))), "{stale:?}");
    assert_eq!(fake.read("big.bin").unwrap(), b"theirs");
}

#[tokio::test]
async fn download_resumes_and_checks_sha() {
    let fake = FakeShareCraft::start().await;
    let data: Vec<u8> = (0..3000u32).map(|i| (i % 253) as u8).collect();
    let id = fake.put("f.bin", &data);
    let r = remote(&fake);
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("f.part");

    // Part of the file is already here from a download that was cut off.
    std::fs::write(&dest, &data[..1200]).unwrap();
    let got = r.download(LIBRARY, &id, &dest).await.unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), data);
    assert_eq!(got, Downloaded { size: 3000, hash: sha(&data) });
    assert_eq!(fake.ranges(), vec!["bytes=1200-".to_string()]);

    // What is there is not the start of this version: the whole file is fetched instead.
    std::fs::write(&dest, vec![7u8; 500]).unwrap();
    let got = r.download(LIBRARY, &id, &dest).await.unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), data);
    assert_eq!(got.hash, sha(&data));
    assert_eq!(fake.ranges().len(), 2, "tried the resume, then went back to the start");

    // No partial file: no range at all.
    let _ = std::fs::remove_file(&dest);
    r.download(LIBRARY, &id, &dest).await.unwrap();
    assert_eq!(fake.ranges().len(), 2);

    // A server whose checksum header does not match its bytes is not believed.
    fake.tamper_sha(true);
    let _ = std::fs::remove_file(&dest);
    let bad = r.download(LIBRARY, &id, &dest).await;
    assert!(matches!(bad, Err(RemoteError::Other(ref m)) if m.contains("checksum")), "{bad:?}");
}

#[tokio::test]
async fn errors_map_to_remote_errors() {
    let fake = FakeShareCraft::start().await;
    let id = fake.put("a.txt", b"a");
    let r = remote(&fake);
    let item_route = format!("GET /api/sync/v1/libraries/{LIBRARY}/items/{id}");

    let cases: Vec<(u16, serde_json::Value, &str)> = vec![
        (401, json!({"error": "not_signed_in"}), "Unauthorized"),
        (403, json!({"error": "forbidden"}), "Forbidden"),
        (404, json!({"error": "not_found"}), "NotFound"),
        (409, json!({"error": "name_taken", "suggested": "x"}), "Conflict"),
        (409, json!({"error": "stale_version"}), "Conflict"),
        (409, json!({"current": "r5"}), "Conflict"),
        (409, json!({"error": "being_edited"}), "BeingEdited"),
        (409, json!({"error": "source_read_only"}), "Forbidden"),
        (403, json!({"error": "sync_off"}), "Other"),
        (410, json!({"error": "start_again"}), "ResyncRequired"),
        (422, json!({"error": "invalid_request"}), "Other"),
    ];
    for (status, body, want) in cases {
        fake.fault(&item_route, 0, 1, status, body.clone());
        let got = r.item(LIBRARY, &id).await.expect_err("refused");
        let name = match &got {
            RemoteError::Unauthorized(_) => "Unauthorized",
            RemoteError::Forbidden(_) => "Forbidden",
            RemoteError::NotFound(_) => "NotFound",
            RemoteError::Conflict(_) => "Conflict",
            RemoteError::BeingEdited(_) => "BeingEdited",
            RemoteError::ResyncRequired => "ResyncRequired",
            RemoteError::NotLive => "NotLive",
            RemoteError::Offline(_) => "Offline",
            RemoteError::Other(_) => "Other",
        };
        assert_eq!(name, want, "{status} {body}: {got:?}");
    }
    // A key that is refused says plainly that the person is signed out.
    fake.fault(&item_route, 0, 1, 401, json!({"error": "not_signed_in"}));
    let e = r.item(LIBRARY, &id).await.unwrap_err();
    assert!(e.to_string().contains("signed out"), "{e}");

    // 429: wait as told, then the request goes through.
    fake.throttle_once(&item_route, 1);
    let t = Instant::now();
    let it = r.item(LIBRARY, &id).await.unwrap();
    assert_eq!(it.name, "a.txt");
    assert!(t.elapsed() >= Duration::from_millis(900), "{:?}", t.elapsed());

    // A write that is refused as a conflict.
    fake.fault("POST", 0, 1, 409, json!({"error": "name_taken"}));
    let c = r.create_folder(LIBRARY, LIBRARY, "x").await;
    assert!(matches!(c, Err(RemoteError::Conflict(_))), "{c:?}");
}

#[tokio::test]
async fn run_end_is_sent() {
    let fake = FakeShareCraft::start().await;
    let r = remote(&fake);
    let f = r.create_folder(LIBRARY, LIBRARY, "docs").await.unwrap();
    assert_eq!(f.name, "docs");
    assert_eq!(f.kind, ItemKind::Folder);
    // A second ask for the same folder returns the one that is there.
    assert_eq!(r.create_folder(LIBRARY, LIBRARY, "docs").await.unwrap().id, f.id);
    let moved = r.move_item(LIBRARY, &f.id, None, Some("papers")).await.unwrap();
    assert_eq!(moved.name, "papers");
    r.delete(LIBRARY, &f.id, None).await.unwrap();
    assert!(!fake.exists("papers"));

    let runs = fake.write_runs();
    assert!(runs.len() >= 4);
    let run = runs[0].clone();
    assert!(!run.is_empty() && runs.iter().all(|x| *x == run), "every write carries one run id: {runs:?}");
    assert!(fake.ended_runs().is_empty());
    <ShareCraftRemote as Remote>::end_run(&r).await.unwrap();
    assert_eq!(fake.ended_runs(), vec![run.clone()]);

    // The next run is a different one.
    r.create_folder(LIBRARY, LIBRARY, "more").await.unwrap();
    let next = fake.write_runs().last().unwrap().clone();
    assert_ne!(next, run);
    r.end_run().await.unwrap();
    assert_eq!(fake.ended_runs()[1], next);
}

#[tokio::test]
async fn libraries_and_server_are_read() {
    let fake = FakeShareCraft::start().await;
    let info = ShareCraftRemote::server(&fake.url()).await.unwrap();
    assert_eq!(info.name, "ShareCraft");
    assert!(info.sync && info.versions == vec!["v1".to_string()]);
    let libs = remote(&fake).libraries().await.unwrap();
    assert_eq!(libs.len(), 2, "both pages");
    assert_eq!(libs[0].id, LIBRARY);
    assert_eq!((libs[0].site.as_str(), libs[0].name.as_str(), libs[0].kind.as_str()), ("Main", "Documents", "sharecraft"));
    assert!(!libs[0].read_only && libs[1].read_only);
    assert_eq!((libs[0].size, libs[0].files), (10, 2));
    let me = remote(&fake).identity().await.unwrap();
    assert_eq!(me.user_id, "u1");
}

// ------------------------------------------------------- with the engine --

struct Rig<'a> {
    cat: Catalog,
    remote: ShareCraftRemote,
    dir: tempfile::TempDir,
    _fake: std::marker::PhantomData<&'a FakeShareCraft>,
}

impl<'a> Rig<'a> {
    fn sharecraft(fake: &'a FakeShareCraft) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let cat = Catalog::open_in_memory().unwrap();
        cat.add_connection(
            "lib",
            LIBRARY,
            &fake.server.uri(),
            &dir.path().join("local"),
            Mode::Sync,
            drivecraft::site::Service::ShareCraft,
            HashKind::Sha256,
        )
        .unwrap();
        Self { cat, remote: remote(fake), dir, _fake: std::marker::PhantomData }
    }

    fn path(&self, rel: &str) -> std::path::PathBuf {
        let mut p = self.dir.path().join("local");
        for s in rel.split('/') {
            p.push(s);
        }
        p
    }

    fn read(&self, rel: &str) -> Option<String> {
        std::fs::read_to_string(self.path(rel)).ok()
    }

    fn write(&self, rel: &str, content: &str) {
        let p = self.path(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, content).unwrap();
        bump_mtime(&p);
    }

    async fn run(&self) -> anyhow::Result<Report> {
        let conn = self.cat.connection("lib").unwrap().unwrap();
        Engine::new(&self.cat, &self.remote, conn, Options::default()).run().await
    }
}

fn bump_mtime(p: &Path) {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(10);
    let secs = NEXT.fetch_add(10, std::sync::atomic::Ordering::SeqCst);
    let t = SystemTime::now() + Duration::from_secs(secs);
    std::fs::File::options().write(true).open(p).unwrap().set_modified(t).unwrap();
}

#[tokio::test]
async fn key_removed_mid_run_stops_cleanly() {
    let fake = FakeShareCraft::start().await;
    fake.put("a.txt", b"alpha");
    fake.put("b.txt", b"bravo");
    fake.put("docs/c.txt", b"charlie");
    let rig = Rig::sharecraft(&fake);
    assert_eq!(rig.run().await.unwrap().downloaded, 3);

    // The server has changes to give, and the key is removed in ShareCraft just as the
    // first file is being fetched.
    fake.put("a.txt", b"alpha two");
    fake.remove("b.txt");
    fake.put("docs/c.txt", b"charlie two");
    fake.revoke_key_on_content();
    let err = rig.run().await.expect_err("signed out");
    let said = format!("{err:#}");
    assert!(said.starts_with("Signed out of http"), "{said}");
    assert!(said.contains("Run: drivecraft login http"), "names the command: {said}");
    assert_eq!(said.matches("signed out").count() + said.matches("Signed out").count(), 1, "said once: {said}");
    assert!(!said.contains("reading changes"), "{said}");

    // Nothing local was deleted or half-changed.
    assert_eq!(rig.read("a.txt").as_deref(), Some("alpha"));
    assert_eq!(rig.read("b.txt").as_deref(), Some("bravo"));
    assert_eq!(rig.read("docs/c.txt").as_deref(), Some("charlie"));
    let leftovers: Vec<_> = std::fs::read_dir(rig.path("docs")).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(leftovers.len(), 1, "{leftovers:?}");

    // And with the key refused from the start, the run stops at the first read.
    let err = rig.run().await.expect_err("signed out");
    let said = format!("{err:#}");
    assert!(said.starts_with("Signed out of http") && said.contains("Run: drivecraft login http"), "{said}");
    assert!(!said.contains("reading changes"), "{said}");
    assert_eq!(rig.read("b.txt").as_deref(), Some("bravo"));
}

#[tokio::test]
async fn library_gone_keeps_local_files() {
    let fake = FakeShareCraft::start().await;
    fake.put("a.txt", b"alpha");
    fake.put("docs/c.txt", b"charlie");
    let rig = Rig::sharecraft(&fake);
    assert_eq!(rig.run().await.unwrap().downloaded, 2);
    rig.write("mine.txt", "only here");

    // The whole library answers "not found" (removed, or access to all of it lost).
    fake.fault("/changes", 0, 1, 404, json!({"error": "not_found"}));
    let err = rig.run().await.expect_err("the run stops");
    let said = "This library is no longer available to you in ShareCraft. Your files here are kept.";
    assert_eq!(format!("{err:#}"), said);
    for (p, c) in [("a.txt", "alpha"), ("docs/c.txt", "charlie"), ("mine.txt", "only here")] {
        assert_eq!(rig.read(p).as_deref(), Some(c), "{p} must stay");
    }
    let id = rig.cat.connection("lib").unwrap().unwrap().id;
    let listed = rig.cat.problems(id).unwrap();
    assert!(listed.iter().any(|p| p.message == said), "{:?}", listed.iter().map(|p| &p.message).collect::<Vec<_>>());

    // The next run that gets through clears it.
    rig.run().await.unwrap();
    assert!(rig.cat.problems(id).unwrap().iter().all(|p| p.message != said));
    assert_eq!(rig.read("a.txt").as_deref(), Some("alpha"));
}

#[tokio::test]
async fn unknown_parent_fetched_by_id() {
    let fake = FakeShareCraft::start().await;
    fake.put("y.txt", b"y");
    let rig = Rig::sharecraft(&fake);
    rig.run().await.unwrap();

    // Later the person is given a file two folders down. A full listing names the folders
    // above it as ordinary folders, but a bookmark read names only the file, whose parent
    // is then unknown: it is read by its id, and so is the one above that.
    fake.put("top/mid/x.txt", b"deep");
    fake.hide_from_feed("top");
    fake.hide_from_feed("top/mid");
    let rep = rig.run().await.unwrap();
    assert_eq!(rig.read("top/mid/x.txt").as_deref(), Some("deep"));
    assert_eq!(rep.downloaded, 1);
    let mid = fake.id_of("top/mid").unwrap();
    let top = fake.id_of("top").unwrap();
    assert_eq!(fake.count_requests(&format!("/items/{mid}")), 1, "mid read once");
    assert_eq!(fake.count_requests(&format!("/items/{top}")), 1, "then the one above it");

    // A later full listing has those folders as ordinary folders: nothing is judged missing.
    fake.expire_bookmarks();
    let starts = fake.listing_starts();
    let rep = rig.run().await.unwrap();
    assert_eq!(fake.listing_starts() - starts, 1);
    assert_eq!(rep.deleted_local, 0);
    assert_eq!(rig.read("top/mid/x.txt").as_deref(), Some("deep"));
    assert_eq!(rig.read("y.txt").as_deref(), Some("y"));
}

#[tokio::test]
async fn run_end_not_sent_when_nothing_written() {
    let fake = FakeShareCraft::start().await;
    let rig = Rig::sharecraft(&fake);
    fake.put("a.txt", b"alpha");
    // A run that only reads says nothing to the server about ending.
    rig.run().await.unwrap();
    assert_eq!(fake.count_requests("/runs/"), 0);
    <ShareCraftRemote as Remote>::end_run(&rig.remote).await.unwrap();
    assert_eq!(fake.count_requests("/runs/"), 0);
}

#[tokio::test]
async fn end_run_failure_does_not_delay_or_fail_the_run() {
    let fake = FakeShareCraft::start().await;
    let rig = Rig::sharecraft(&fake);
    rig.run().await.unwrap();
    rig.write("new.txt", "fresh");
    // The server fails the end call: one try, no waiting, and the run still succeeds.
    fake.fault("/runs/", 0, 5, 500, json!({"error": "unavailable"}));
    let t = Instant::now();
    let r = rig.run().await.unwrap();
    assert_eq!(r.uploaded, 1);
    assert_eq!(fake.count_requests("/runs/"), 1, "one try");
    assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
    assert_eq!(fake.read("new.txt").unwrap(), b"fresh");
}

#[tokio::test]
async fn upload_start_is_not_tried_again_after_a_server_error() {
    let fake = FakeShareCraft::start().await;
    let r = remote(&fake);
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("f.bin");
    std::fs::write(&src, b"some bytes").unwrap();
    fake.fault("POST /api/uploads", 0, 3, 500, json!({"error": "unavailable"}));
    let t = Instant::now();
    let res = r.upload(LIBRARY, UploadTarget::New { parent_id: LIBRARY, name: "f.bin" }, &src, None).await;
    assert!(res.is_err());
    assert_eq!(fake.count_requests("POST /api/uploads"), 1, "the start was sent once");
    assert!(t.elapsed() < Duration::from_secs(1));
}

#[tokio::test]
async fn delete_of_a_revisionless_file_succeeds() {
    let fake = FakeShareCraft::start().await;
    let id = fake.put("empty.txt", b"");
    let r = remote(&fake);
    r.delete(LIBRARY, &id, None).await.unwrap();
    assert!(!fake.exists("empty.txt"));
    assert_eq!(fake.count_requests("DELETE"), 1);
    assert!(fake.requests().iter().any(|l| l.ends_with("?version=")), "{:?}", fake.requests());
}
#[tokio::test]
async fn sync_round_trip_through_engine() {
    let fake = FakeShareCraft::start().await;
    fake.put("a.txt", b"alpha");
    fake.put("docs/b.txt", b"bravo");
    fake.set_page_size(2);
    let rig = Rig::sharecraft(&fake);

    // First sync: the whole library, the root being made up by the connector.
    let r = rig.run().await.unwrap();
    assert_eq!((r.downloaded, r.failed), (2, 0), "{:?}", r.warnings);
    assert_eq!(rig.read("a.txt").as_deref(), Some("alpha"));
    assert_eq!(rig.read("docs/b.txt").as_deref(), Some("bravo"));
    assert!(fake.ended_runs().is_empty(), "a run that wrote nothing is not ended");

    // The server asks for the top level to be listed again, as after an access change.
    fake.relist_root();
    let r = rig.run().await.unwrap();
    assert_eq!(r.failed, 0, "{:?}", r.warnings);
    assert_eq!(rig.read("a.txt").as_deref(), Some("alpha"));
    assert_eq!(rig.read("docs/b.txt").as_deref(), Some("bravo"));

    // Create, edit on this PC.
    rig.write("new.txt", "fresh");
    rig.write("a.txt", "alpha edited here");
    rig.write("made/inner.txt", "inside");
    let r = rig.run().await.unwrap();
    assert_eq!((r.uploaded, r.failed), (3, 0), "{:?}", r.warnings);
    assert_eq!(fake.read("new.txt").unwrap(), b"fresh");
    assert_eq!(fake.read("a.txt").unwrap(), b"alpha edited here");
    assert_eq!(fake.read("made/inner.txt").unwrap(), b"inside");
    assert!(fake.upload_starts().iter().all(|s| s["sha256"].as_str().is_some_and(|h| h.len() == 64)));
    let runs = fake.write_runs();
    assert!(!runs.is_empty() && runs.iter().all(|x| !x.is_empty()));
    assert_eq!(fake.ended_runs(), vec![runs[0].clone()], "the run that wrote was ended");

    // Create, edit, rename, delete on the server.
    fake.put("docs/b.txt", b"bravo edited there");
    fake.put("c.txt", b"charlie");
    fake.rename("docs", "papers");
    fake.remove("new.txt");
    let r = rig.run().await.unwrap();
    assert_eq!(r.failed, 0, "{:?}", r.warnings);
    assert_eq!(rig.read("papers/b.txt").as_deref(), Some("bravo edited there"));
    assert_eq!(rig.read("c.txt").as_deref(), Some("charlie"));
    assert!(!rig.path("docs").exists() && !rig.path("new.txt").exists());

    // Rename and delete on this PC.
    std::fs::rename(rig.path("c.txt"), rig.path("c2.txt")).unwrap();
    std::fs::remove_file(rig.path("made/inner.txt")).unwrap();
    let r = rig.run().await.unwrap();
    assert_eq!(r.failed, 0, "{:?}", r.warnings);
    assert!(fake.exists("c2.txt") && !fake.exists("c.txt"));
    assert!(!fake.exists("made/inner.txt"));
    assert_eq!(fake.read("c2.txt").unwrap(), b"charlie");

    // Quiet again.
    let r = rig.run().await.unwrap();
    assert_eq!((r.uploaded, r.downloaded, r.deleted_local, r.deleted_remote), (0, 0, 0, 0));
}

#[tokio::test]
async fn upload_with_no_stored_version_never_overwrites_a_server_revision() {
    let fake = FakeShareCraft::start().await;
    fake.put("a.txt", b"server v1");
    let rig = Rig::sharecraft(&fake);
    rig.run().await.unwrap();

    // The catalog has lost the version tag of a file that has revisions on the server.
    let conn = rig.cat.connection("lib").unwrap().unwrap();
    let local = rig.cat.local_by_path(conn.id, "a.txt").unwrap().unwrap();
    let mut row = rig.cat.remote_get(conn.id, &local.id).unwrap().unwrap();
    row.etag = None;
    rig.cat.upsert_remote_clean(&conn, &row).unwrap();

    // A change made here is sent with no base. The server answers 409 for that (a missing
    // base is only right for a file with no revision), so nothing is overwritten.
    rig.write("a.txt", "PC edit");
    let before = fake.upload_starts().len();
    let r = rig.run().await.unwrap();
    let starts = fake.upload_starts();
    assert!(starts.len() > before && starts[before].get("base").is_none(), "{starts:?}");
    assert_eq!(fake.read("a.txt").unwrap(), b"server v1", "the server's version stands");
    assert_eq!((r.uploaded, r.failed), (0, 0), "{:?}", r.warnings);
    assert!(r.conflicts >= 1, "kept as a conflict, not sent over the top");
}

// ------------------------------------------------- an opened-files connection --

impl<'a> Rig<'a> {
    /// A connection that keeps only opened files, with `tracked` (a name at the top of
    /// the library) opened.
    async fn opened(fake: &'a FakeShareCraft, tracked: &str) -> Self {
        Self::opened_in(fake, tracked, Mode::Sync).await
    }

    async fn opened_in(fake: &'a FakeShareCraft, tracked: &str, mode: Mode) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let cat = Catalog::open_in_memory().unwrap();
        let conn = cat
            .add_connection_with(
                "lib",
                LIBRARY,
                &fake.server.uri(),
                &dir.path().join("local"),
                mode,
                drivecraft::site::Service::ShareCraft,
                HashKind::Sha256,
                false,
                true,
            )
            .unwrap();
        assert!(conn.opened_only);
        let rig = Self { cat, remote: remote(fake), dir, _fake: std::marker::PhantomData };
        let (items, _) = read_all(&rig.remote, None).await;
        // The file and every folder above it, as the server describes them.
        let file = by_name(&items, tracked.rsplit('/').next().unwrap()).clone();
        let mut above = Vec::new();
        let mut up = file.parent_id.clone();
        while let Some(id) = up {
            let folder = items.iter().find(|i| i.id == id).unwrap().clone();
            up = folder.parent_id.clone().filter(|_| !folder.is_root);
            above.push(folder);
        }
        rig.cat.track_opened(conn.id, &file, &above, 1_000).unwrap();
        rig
    }

    fn conn_id(&self) -> i64 {
        self.cat.connection("lib").unwrap().unwrap().id
    }
}

async fn library_of_three(fake: &FakeShareCraft) {
    fake.put("a.txt", b"alpha");
    fake.put("b.txt", b"bravo");
    fake.put("docs/c.txt", b"charlie");
}

#[tokio::test]
async fn opened_only_pulls_only_tracked_items() {
    let fake = FakeShareCraft::start().await;
    library_of_three(&fake).await;
    let rig = Rig::opened(&fake, "b.txt").await;
    let r = rig.run().await.unwrap();
    assert_eq!((r.downloaded, r.failed), (1, 0), "{:?}", r.warnings);
    assert_eq!(rig.read("b.txt").as_deref(), Some("bravo"));
    assert!(!rig.path("a.txt").exists() && !rig.path("docs").exists());
    // New things appearing in the library are not brought in either.
    fake.put("e.txt", b"echo");
    fake.put("docs/f.txt", b"foxtrot");
    rig.run().await.unwrap();
    assert!(!rig.path("e.txt").exists() && !rig.path("docs").exists());
    let listed = rig.cat.opened_files(rig.conn_id()).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!((listed[0].rel_path.as_str(), listed[0].opened_at, listed[0].unsent), ("b.txt", 1_000, false));
}

#[tokio::test]
async fn opened_only_edit_uploads_with_base() {
    let fake = FakeShareCraft::start().await;
    library_of_three(&fake).await;
    let rig = Rig::opened(&fake, "b.txt").await;
    rig.run().await.unwrap();
    let etag = rig.cat.remote_get(rig.conn_id(), &fake.id_of("b.txt").unwrap()).unwrap().unwrap().etag.unwrap();

    rig.write("b.txt", "bravo edited here");
    assert!(rig.cat.opened_files(rig.conn_id()).unwrap()[0].unsent);
    let before = fake.upload_starts().len();
    let r = rig.run().await.unwrap();
    assert_eq!((r.uploaded, r.failed), (1, 0), "{:?}", r.warnings);
    assert_eq!(fake.read("b.txt").unwrap(), b"bravo edited here");
    let starts = fake.upload_starts();
    assert_eq!(starts.len(), before + 1);
    assert_eq!(starts[before]["base"], etag.as_str());
    assert!(!rig.cat.opened_files(rig.conn_id()).unwrap()[0].unsent);
    assert_eq!(fake.read("a.txt").unwrap(), b"alpha");
}

#[tokio::test]
async fn opened_only_newer_server_version_comes_down() {
    let fake = FakeShareCraft::start().await;
    library_of_three(&fake).await;
    let rig = Rig::opened(&fake, "b.txt").await;
    rig.run().await.unwrap();
    fake.put("b.txt", b"bravo from the server");
    fake.put("a.txt", b"alpha changed too");
    let r = rig.run().await.unwrap();
    assert_eq!((r.downloaded, r.uploaded), (1, 0));
    assert_eq!(rig.read("b.txt").as_deref(), Some("bravo from the server"));
    assert!(!rig.path("a.txt").exists());
}

#[tokio::test]
async fn opened_only_conflict_keeps_both() {
    let fake = FakeShareCraft::start().await;
    library_of_three(&fake).await;
    let rig = Rig::opened(&fake, "b.txt").await;
    rig.run().await.unwrap();
    rig.write("b.txt", "bravo mine");
    fake.put("b.txt", b"bravo theirs");
    let r = rig.run().await.unwrap();
    assert!(r.conflicts >= 1, "{:?}", r.warnings);
    assert_eq!(rig.read("b.txt").as_deref(), Some("bravo theirs"));
    assert_eq!(rig.read("b (local copy).txt").as_deref(), Some("bravo mine"));
    // The kept copy is not sent anywhere, now or later.
    rig.run().await.unwrap();
    assert!(!fake.exists("b (local copy).txt"));
    assert_eq!(fake.read("b.txt").unwrap(), b"bravo theirs");
}

#[tokio::test]
async fn opened_only_ignores_untracked_local_files() {
    let fake = FakeShareCraft::start().await;
    library_of_three(&fake).await;
    let rig = Rig::opened(&fake, "b.txt").await;
    rig.run().await.unwrap();
    let starts = fake.upload_starts().len();
    rig.write("dropped.txt", "put here by the person");
    rig.write("newdir/inner.txt", "inside");
    std::fs::rename(rig.path("dropped.txt"), rig.path("dropped2.txt")).unwrap();
    // The tracked file is deleted here: that is not a deletion in the library either.
    std::fs::remove_file(rig.path("b.txt")).unwrap();
    let r = rig.run().await.unwrap();
    assert_eq!((r.uploaded, r.deleted_remote, r.remote_folders_created, r.failed), (0, 0, 0, 0), "{:?}", r.warnings);
    assert_eq!(fake.upload_starts().len(), starts);
    assert!(!fake.exists("dropped.txt") && !fake.exists("dropped2.txt") && !fake.exists("newdir/inner.txt"));
    assert!(fake.exists("b.txt") && fake.exists("a.txt") && fake.exists("docs/c.txt"));
    assert!(rig.path("dropped2.txt").exists() && rig.path("newdir/inner.txt").exists());
    assert!(rig.cat.problems(rig.conn_id()).unwrap().is_empty());
}

#[tokio::test]
async fn opened_only_full_relist_deletes_nothing() {
    let fake = FakeShareCraft::start().await;
    library_of_three(&fake).await;
    fake.set_page_size(2);
    let rig = Rig::opened(&fake, "b.txt").await;
    rig.run().await.unwrap();
    rig.write("mine.txt", "only here");

    // The bookmark ages out, and a whole new listing is read; things the server no longer
    // mentions, and files it never told this connection about, are left exactly as they are.
    fake.expire_bookmarks();
    fake.remove_silently("a.txt");
    fake.put("g.txt", b"golf");
    let starts = fake.listing_starts();
    let r = rig.run().await.unwrap();
    assert_eq!(fake.listing_starts() - starts, 1, "a fresh listing was read");
    assert_eq!((r.deleted_local, r.deleted_remote, r.uploaded, r.failed), (0, 0, 0, 0), "{:?}", r.warnings);
    assert_eq!(rig.read("b.txt").as_deref(), Some("bravo"));
    assert!(!rig.path("a.txt").exists() && !rig.path("g.txt").exists() && !rig.path("docs").exists());
    assert_eq!(rig.read("mine.txt").as_deref(), Some("only here"));
    assert!(!fake.exists("mine.txt") && fake.exists("docs/c.txt") && fake.exists("b.txt"));

    // The tracked file itself missing from a complete listing is not judged either.
    fake.expire_bookmarks();
    fake.remove_silently("b.txt");
    rig.run().await.unwrap();
    assert_eq!(rig.read("b.txt").as_deref(), Some("bravo"));
    assert_eq!(rig.cat.opened_files(rig.conn_id()).unwrap().len(), 1);
}

#[tokio::test]
async fn opened_only_tracked_file_deleted_on_server_kept_if_unsent() {
    let fake = FakeShareCraft::start().await;
    library_of_three(&fake).await;
    let rig = Rig::opened(&fake, "b.txt").await;
    rig.run().await.unwrap();
    rig.write("b.txt", "bravo with my edits");
    fake.remove("b.txt");
    let r = rig.run().await.unwrap();
    assert_eq!(r.failed, 0, "{:?}", r.warnings);
    assert_eq!(rig.read("b.txt").as_deref(), Some("bravo with my edits"), "kept");
    assert!(!fake.exists("b.txt"), "and not put back");
    let listed = rig.cat.opened_files(rig.conn_id()).unwrap();
    assert_eq!((listed[0].rel_path.as_str(), listed[0].unsent), ("b.txt", true), "{listed:?}");
    // Later runs leave it alone on both sides.
    let r = rig.run().await.unwrap();
    assert_eq!((r.uploaded, r.deleted_local), (0, 0));
    assert_eq!(rig.read("b.txt").as_deref(), Some("bravo with my edits"));
    assert!(!fake.exists("b.txt"));

    // An unchanged copy goes when the library's goes.
    let fake2 = FakeShareCraft::start().await;
    library_of_three(&fake2).await;
    let rig2 = Rig::opened(&fake2, "b.txt").await;
    rig2.run().await.unwrap();
    fake2.remove("b.txt");
    rig2.run().await.unwrap();
    assert!(!rig2.path("b.txt").exists());
}
#[tokio::test]
async fn opened_only_refuses_ingest() {
    let fake = FakeShareCraft::start().await;
    library_of_three(&fake).await;
    let rig = Rig::opened_in(&fake, "b.txt", Mode::Ingest).await;
    std::fs::create_dir_all(rig.path("")).unwrap();
    rig.write("mine.txt", "would be ingested");
    let err = rig.run().await.expect_err("never ingests");
    assert!(format!("{err:#}").contains("opened files"), "{err:#}");
    assert!(!fake.exists("mine.txt"));
    // And the mode cannot be changed to Ingest afterwards.
    let rig = Rig::opened(&fake, "b.txt").await;
    assert!(rig.cat.set_mode(rig.conn_id(), Mode::Ingest).is_err());
    assert_eq!(rig.cat.connection("lib").unwrap().unwrap().mode, Mode::Sync);
}

#[tokio::test]
async fn opened_only_root_relist_brings_nothing_else() {
    let fake = FakeShareCraft::start().await;
    library_of_three(&fake).await;
    fake.put("docs/x.txt", b"xray");
    let rig = Rig::opened(&fake, "b.txt").await;
    rig.run().await.unwrap();
    let starts = fake.upload_starts().len();
    // The server asks for the whole library to be listed again.
    fake.relist_root();
    let r = rig.run().await.unwrap();
    assert_eq!((r.uploaded, r.deleted_local, r.deleted_remote, r.failed), (0, 0, 0, 0), "{:?}", r.warnings);
    assert_eq!(rig.read("b.txt").as_deref(), Some("bravo"));
    assert!(!rig.path("a.txt").exists() && !rig.path("docs").exists());

    // The same for a folder above a tracked file.
    let rig2 = Rig::opened(&fake, "c.txt").await;
    rig2.run().await.unwrap();
    assert_eq!(rig2.read("docs/c.txt").as_deref(), Some("charlie"));
    fake.relist_folder("docs");
    fake.relist_root();
    let r = rig2.run().await.unwrap();
    assert_eq!((r.uploaded, r.deleted_local, r.deleted_remote, r.failed), (0, 0, 0, 0), "{:?}", r.warnings);
    assert!(!rig2.path("a.txt").exists() && !rig2.path("b.txt").exists() && !rig2.path("docs/x.txt").exists());
    assert_eq!(rig2.read("docs/c.txt").as_deref(), Some("charlie"));
    assert_eq!(fake.upload_starts().len(), starts);
}

#[tokio::test]
async fn forget_refused_while_unsent() {
    let fake = FakeShareCraft::start().await;
    library_of_three(&fake).await;
    let rig = Rig::opened(&fake, "b.txt").await;
    rig.run().await.unwrap();
    let (id, item) = (rig.conn_id(), fake.id_of("b.txt").unwrap());
    rig.write("b.txt", "edits not sent yet");
    let err = rig.cat.forget_opened(id, &item).expect_err("unsent edits");
    assert!(err.to_string().contains("unsent"), "{err}");
    assert_eq!(rig.cat.opened_files(id).unwrap().len(), 1);
    // Once sent, it can be forgotten; the file stays on disk and is left alone after.
    rig.run().await.unwrap();
    rig.cat.forget_opened(id, &item).unwrap();
    assert!(rig.cat.opened_files(id).unwrap().is_empty());
    assert!(rig.path("b.txt").exists());
    fake.put("b.txt", b"changed after forgetting");
    rig.run().await.unwrap();
    assert_eq!(rig.read("b.txt").as_deref(), Some("edits not sent yet"));
}

#[tokio::test]
async fn opened_only_nested_file_leaves_its_folder_alone() {
    let fake = FakeShareCraft::start().await;
    library_of_three(&fake).await;
    let rig = Rig::opened(&fake, "c.txt").await;
    rig.run().await.unwrap();
    assert_eq!(rig.read("docs/c.txt").as_deref(), Some("charlie"));
    rig.write("docs/x.txt", "dropped next to it");
    rig.write("docs/sub/y.txt", "deeper");
    let starts = fake.upload_starts().len();
    let r = rig.run().await.unwrap();
    assert_eq!((r.uploaded, r.deleted_remote, r.remote_folders_created, r.failed), (0, 0, 0, 0), "{:?}", r.warnings);
    assert_eq!(fake.upload_starts().len(), starts);
    assert!(fake.exists("docs/c.txt") && !fake.exists("docs/x.txt") && !fake.exists("docs/sub/y.txt"));
    assert!(rig.path("docs/x.txt").exists() && rig.path("docs/sub/y.txt").exists());
    // Edits to the nested tracked file still go up.
    rig.write("docs/c.txt", "charlie edited");
    rig.run().await.unwrap();
    assert_eq!(fake.read("docs/c.txt").unwrap(), b"charlie edited");
    assert!(!fake.exists("docs/x.txt"));
}

#[tokio::test]
async fn opened_local_delete_forgets() {
    let fake = FakeShareCraft::start().await;
    library_of_three(&fake).await;
    let rig = Rig::opened(&fake, "b.txt").await;
    rig.run().await.unwrap();
    std::fs::remove_file(rig.path("b.txt")).unwrap();
    let r = rig.run().await.unwrap();
    assert_eq!((r.deleted_remote, r.failed), (0, 0));
    assert!(fake.exists("b.txt"), "never deleted from the library");
    assert!(rig.cat.opened_files(rig.conn_id()).unwrap().is_empty(), "no longer an opened file");
    // So a later change on the server does not bring it back.
    fake.put("b.txt", b"bravo again");
    rig.run().await.unwrap();
    assert!(!rig.path("b.txt").exists());
}

#[tokio::test]
async fn opened_local_rename_is_told_to_the_person() {
    let fake = FakeShareCraft::start().await;
    library_of_three(&fake).await;
    let rig = Rig::opened(&fake, "b.txt").await;
    rig.run().await.unwrap();
    std::fs::rename(rig.path("b.txt"), rig.path("b renamed.txt")).unwrap();
    rig.run().await.unwrap();
    let id = rig.conn_id();
    assert!(rig.cat.opened_files(id).unwrap().is_empty(), "the renamed file is no longer kept");
    let listed = rig.cat.problems(id).unwrap();
    let said: Vec<&str> = listed.iter().map(|p| p.message.as_str()).collect();
    assert!(
        listed.iter().any(|p| p.path == "b renamed.txt" && p.message.contains("not sent to ShareCraft")),
        "{said:?}"
    );
    assert!(fake.exists("b.txt") && !fake.exists("b renamed.txt"), "nothing is sent or deleted");

    // A plain delete, with nothing new beside it, says nothing.
    let rig = Rig::opened(&fake, "a.txt").await;
    rig.run().await.unwrap();
    std::fs::remove_file(rig.path("a.txt")).unwrap();
    rig.run().await.unwrap();
    assert!(rig.cat.problems(rig.conn_id()).unwrap().is_empty());
}

#[tokio::test]
async fn track_opened_refuses_an_ordinary_connection_and_refreshes_a_deleted_row() {
    let fake = FakeShareCraft::start().await;
    library_of_three(&fake).await;
    let ordinary = Rig::sharecraft(&fake);
    let (items, _) = read_all(&ordinary.remote, None).await;
    let id = ordinary.conn_id();
    assert!(ordinary.cat.track_opened(id, by_name(&items, "b.txt"), &[], 5).is_err());

    // A row left marked deleted (the library lost the file earlier) is live again when re-opened.
    let rig = Rig::opened(&fake, "b.txt").await;
    let cid = rig.conn_id();
    rig.run().await.unwrap();
    let (items, _) = read_all(&rig.remote, None).await;
    let b = by_name(&items, "b.txt").clone();
    let mut gone = b.clone();
    gone.deleted = true;
    rig.cat.apply_delta_page(&rig.cat.connection_by_id(cid).unwrap(), &[gone], None, None).unwrap();
    assert!(rig.cat.remote_get(cid, &b.id).unwrap().unwrap().deleted);
    rig.cat.track_opened(cid, &b, &[], 2_000).unwrap();
    assert!(rig.cat.remote_get(cid, &b.id).unwrap().is_some_and(|r| !r.deleted));
    assert_eq!(rig.cat.opened_files(cid).unwrap()[0].opened_at, 2_000);
}
#[tokio::test]
async fn zero_byte_local_file_is_uploaded() {
    let fake = FakeShareCraft::start().await;
    fake.put("a.txt", b"alpha");
    let rig = Rig::sharecraft(&fake);
    rig.run().await.unwrap();

    rig.write("empty.txt", "");
    let r = rig.run().await.unwrap();
    assert_eq!((r.uploaded, r.failed), (1, 0), "{:?}", r.warnings);
    assert_eq!(fake.read("empty.txt").unwrap(), b"");
    assert_eq!(fake.upload_starts().last().unwrap()["size"], 0);

    // And it stays quiet afterwards.
    let r = rig.run().await.unwrap();
    assert_eq!((r.uploaded, r.downloaded, r.failed), (0, 0, 0), "{:?}", r.warnings);
}

#[tokio::test]
async fn remove_own_key_is_one_try_and_never_shows_the_key() {
    let fake = FakeShareCraft::start().await;
    let r = remote(&fake);
    r.remove_own_key().await.unwrap();
    assert_eq!(fake.count_requests("DELETE /api/sync/v1/keys/current"), 1);
    // The key is gone now; 401 counts as already gone.
    r.remove_own_key().await.unwrap();

    let fresh = FakeShareCraft::start().await;
    fresh.fault("keys/current", 0, 5, 500, json!({"error": "boom"}));
    let e = remote(&fresh).remove_own_key().await.unwrap_err();
    assert_eq!(fresh.count_requests("keys/current"), 1, "one try only");
    assert!(!format!("{e:#}").contains(KEY), "{e:#}");
}

// ------------------------------------------ files held by live desktop editing --

/// The server's copy and this computer's copy of `a.txt`, and whatever was kept aside.
fn versions(fake: &FakeShareCraft, rig: &Rig) -> (String, Option<String>, Option<String>) {
    (String::from_utf8(fake.read("a.txt").unwrap()).unwrap(), rig.read("a.txt"), rig.read("a (local copy).txt"))
}

async fn run_held(rig: &Rig<'_>, holds: &Holds) -> Report {
    let conn = rig.cat.connection("lib").unwrap().unwrap();
    Engine::new(&rig.cat, &rig.remote, conn, Options::default()).with_holds(holds.clone()).run().await.unwrap()
}

#[tokio::test]
async fn held_file_is_not_uploaded() {
    let fake = FakeShareCraft::start().await;
    let item = fake.put("a.txt", b"server v1");
    for opened in [false, true] {
        let rig = if opened { Rig::opened(&fake, "a.txt").await } else { Rig::sharecraft(&fake) };
        rig.run().await.unwrap();
        let conn_id = rig.cat.connection("lib").unwrap().unwrap().id;
        let holds = Holds::default();
        let guard = holds.hold(conn_id, &item);
        rig.write("a.txt", "local change");
        let r = run_held(&rig, &holds).await;
        assert_eq!((r.uploaded, r.downloaded, r.failed), (0, 0, 0), "{:?}", r.warnings);
        assert_eq!(fake.upload_starts().len(), 0);
        assert_eq!(rig.read("a.txt").as_deref(), Some("local change"));

        // Deleting the held file here deletes nothing in the library either.
        std::fs::remove_file(rig.path("a.txt")).unwrap();
        let r = run_held(&rig, &holds).await;
        assert_eq!(r.deleted_remote, 0, "{:?}", r.warnings);
        assert!(fake.exists("a.txt"));
        if opened {
            assert_eq!(rig.cat.opened_files(conn_id).unwrap().len(), 1, "and it is still kept");
        }
        drop(guard);
        run_held(&rig, &holds).await;
        assert_eq!(versions(&fake, &rig), ("server v1".into(), Some("server v1".into()), None), "brought back");
    }
}

#[tokio::test]
async fn released_hold_downloads_before_any_upload() {
    // The room saved a new version, and the copy here was changed too (or not).
    for (room_saved, changed_here) in [(true, true), (false, true), (true, false)] {
        for opened in [false, true] {
            let fake = FakeShareCraft::start().await;
            let item = fake.put("a.txt", b"server v1");
            let rig = if opened { Rig::opened(&fake, "a.txt").await } else { Rig::sharecraft(&fake) };
            rig.run().await.unwrap();
            let conn_id = rig.cat.connection("lib").unwrap().unwrap().id;
            let holds = Holds::default();
            drop(holds.hold(conn_id, &item));
            if room_saved {
                fake.put("a.txt", b"room v2");
                // The change feed has not said so yet: DriveCraft asks about the file itself.
                fake.hide_from_feed("a.txt");
            }
            if changed_here {
                rig.write("a.txt", "local change");
            }
            let at = fake.requests().len();
            let r = run_held(&rig, &holds).await;
            let case = format!("room_saved={room_saved} changed_here={changed_here} opened={opened}: {:?}", r.warnings);
            let server = if room_saved { "room v2" } else { "server v1" };
            assert_eq!(fake.read("a.txt").unwrap(), server.as_bytes(), "{case}");
            assert_eq!(rig.read("a.txt").as_deref(), Some(server), "{case}");
            assert_eq!(rig.read("a (local copy).txt").as_deref(), changed_here.then_some("local change"), "{case}");
            let sent = &fake.requests()[at..];
            let downloaded = sent.iter().position(|l| l.contains("/content")).expect(&case);
            if let Some(upload) = sent.iter().position(|l| l.starts_with("POST /api/uploads")) {
                assert!(downloaded < upload, "{case}: {sent:?}");
            }
            assert!(fake.upload_starts().iter().all(|u| u.get("doc").is_none()), "{case}: nothing sent over the document");
            // Refreshed once; from then on the file is synchronized as before.
            rig.write("a.txt", "after");
            run_held(&rig, &holds).await;
            assert_eq!(fake.read("a.txt").unwrap(), b"after", "{case}");
        }
    }
}

#[tokio::test]
async fn release_with_auto_sync_off_uploads_nothing_else() {
    let fake = FakeShareCraft::start().await;
    let item = fake.put("a.txt", b"server v1");
    fake.put("b.txt", b"bravo");
    fake.put("d.txt", b"delta");
    let rig = Rig::sharecraft(&fake);
    rig.run().await.unwrap();
    let conn_id = rig.cat.connection("lib").unwrap().unwrap().id;
    let holds = Holds::default();
    drop(holds.hold(conn_id, &item));
    fake.put("a.txt", b"room v2");
    fake.hide_from_feed("a.txt");
    fake.put("z.txt", b"new in the library");
    rig.write("a.txt", "local change");
    rig.write("b.txt", "bravo changed here");
    rig.write("c.txt", "new here");
    std::fs::remove_file(rig.path("d.txt")).unwrap();

    let conn = rig.cat.connection("lib").unwrap().unwrap();
    let opts = Options { refresh_only: true, ..Options::default() };
    let r = Engine::new(&rig.cat, &rig.remote, conn, opts).with_holds(holds.clone()).run().await.unwrap();
    assert_eq!((r.uploaded, r.deleted_remote, r.remote_folders_created, r.failed), (0, 0, 0, 0), "{:?}", r.warnings);
    assert_eq!(fake.upload_starts().len(), 0);
    assert_eq!(fake.read("b.txt").unwrap(), b"bravo");
    assert!(fake.exists("d.txt") && !fake.exists("c.txt"));
    assert!(!rig.path("z.txt").exists() && !rig.path("d.txt").exists(), "nothing but the released file is touched");
    assert_eq!(versions(&fake, &rig), ("room v2".into(), Some("room v2".into()), Some("local change".into())));
    assert!(rig.cat.refresh_due(conn_id).unwrap().is_empty());

    // The next ordinary run sends what was waiting.
    run_held(&rig, &holds).await;
    assert_eq!(fake.read("b.txt").unwrap(), b"bravo changed here");
    assert_eq!(rig.read("z.txt").as_deref(), Some("new in the library"));
}

#[tokio::test]
async fn refresh_that_fails_keeps_the_file_back_and_survives_a_restart() {
    let fake = FakeShareCraft::start().await;
    let item = fake.put("a.txt", b"server v1");
    let rig = Rig::sharecraft(&fake);
    rig.run().await.unwrap();
    let conn_id = rig.cat.connection("lib").unwrap().unwrap().id;
    // What the pipe records; DriveCraft then stops, and nothing is held in memory.
    rig.cat.mark_refresh_due(conn_id, &item).unwrap();
    fake.put("a.txt", b"room v2");
    fake.hide_from_feed("a.txt");
    rig.write("a.txt", "local change");
    fake.fault(&format!("/items/{item}"), 0, 1, 422, json!({"error": "invalid_request"}));
    rig.run().await.unwrap();
    assert_eq!(versions(&fake, &rig), ("room v2".into(), Some("local change".into()), None));
    assert!(fake.upload_starts().is_empty(), "not sent while it cannot be refreshed");
    rig.run().await.unwrap();
    assert_eq!(versions(&fake, &rig), ("room v2".into(), Some("room v2".into()), Some("local change".into())));
    assert!(rig.cat.refresh_due(conn_id).unwrap().is_empty());
}

#[tokio::test]
async fn room_pass_returns_pass_from_server() {
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/sync/v1/libraries/lib-1/items/item-1/room-pass"))
        .and(header("authorization", "Bearer scd_key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "pass": "rp_abc", "room_url": "wss://s/ws/docs/d", "base_url": "https://s/api/docs/d/live-base",
            "checkpoint_url": "https://s/api/docs/d/live-checkpoint", "expires_at": "2026-12-21T12:05:00Z", "can_edit": false
        })))
        .expect(1)
        .mount(&server)
        .await;
    let r = ShareCraftRemote::new(url::Url::parse(&server.uri()).unwrap(), "scd_key".into());
    let p = r.room_pass("lib-1", "item-1").await.unwrap();
    assert_eq!((p.pass.as_str(), p.can_edit), ("rp_abc", false));
    assert_eq!(p.room_url, "wss://s/ws/docs/d");
    assert_eq!(p.base_url, "https://s/api/docs/d/live-base");
    assert_eq!(p.checkpoint_url, "https://s/api/docs/d/live-checkpoint");
    assert_eq!(p.expires_at.as_deref(), Some("2026-12-21T12:05:00Z"));

    let fake = FakeShareCraft::start().await;
    fake.fault("room-pass", 0, 1, 409, json!({"error": "not_live"}));
    assert!(matches!(remote(&fake).room_pass(LIBRARY, "x").await, Err(RemoteError::NotLive)));
}

#[tokio::test]
async fn room_pass_server_errors_are_offline() {
    use wiremock::{Mock, MockServer, ResponseTemplate};
    for status in [500, 502, 503, 524, 429] {
        let server = MockServer::start().await;
        Mock::given(wiremock::matchers::method("POST")).respond_with(ResponseTemplate::new(status)).mount(&server).await;
        let mut r = ShareCraftRemote::new(url::Url::parse(&server.uri()).unwrap(), "scd_key".into());
        r.max_attempts = 2;
        let got = r.room_pass("lib-1", "item-1").await;
        assert!(matches!(got, Err(RemoteError::Offline(_))), "{status}: {got:?}");
    }
}

/// Desktop GridCraft waits ten seconds for DriveCraft's answer and ends its session without one.
#[tokio::test]
async fn room_pass_from_a_silent_server_is_offline_before_gridcraft_gives_up() {
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let server = MockServer::start().await;
    let slow = ResponseTemplate::new(429).insert_header("retry-after", "30");
    Mock::given(wiremock::matchers::method("POST")).respond_with(slow).mount(&server).await;
    let mut r = ShareCraftRemote::new(url::Url::parse(&server.uri()).unwrap(), "scd_key".into());
    r.max_attempts = 2;
    let started = std::time::Instant::now();
    let got = r.room_pass("lib-1", "item-1").await;
    assert!(matches!(got, Err(RemoteError::Offline(_))), "{got:?}");
    assert!(started.elapsed() < std::time::Duration::from_secs(10), "answered after {:?}", started.elapsed());
}
