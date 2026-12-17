mod common;

use common::FakeRemote;
use drivecraft::catalog::{Catalog, Mode};
use drivecraft::engine::{Engine, Options, Report};
use drivecraft::problems::Kind;
use std::path::Path;
use std::time::{Duration, SystemTime};

struct Rig {
    cat: Catalog,
    remote: FakeRemote,
    dir: tempfile::TempDir,
}

impl Rig {
    fn new(mode: Mode) -> Self {
        Self::on(mode, drivecraft::site::Service::SharePoint)
    }

    /// A ShareCraft library. The stand-in server checksums with QuickXorHash, so that is
    /// what the connection uses here; the engine does not care which checksum it is.
    fn sharecraft(mode: Mode) -> Self {
        Self::on(mode, drivecraft::site::Service::ShareCraft)
    }

    fn on(mode: Mode, service: drivecraft::site::Service) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let cat = Catalog::open_in_memory().unwrap();
        cat.add_connection("lib", "drive", "https://contoso.sharepoint.com/sites/Team/Docs", &dir.path().join("local"), mode, service, drivecraft::remote::HashKind::QuickXor)
            .unwrap();
        if mode == Mode::Ingest {
            std::fs::create_dir_all(dir.path().join("local")).unwrap();
        }
        Self {
            cat,
            remote: FakeRemote::new(),
            dir,
        }
    }

    fn local(&self) -> std::path::PathBuf {
        self.dir.path().join("local")
    }

    fn path(&self, rel: &str) -> std::path::PathBuf {
        let mut p = self.local();
        for s in rel.split('/') {
            p.push(s);
        }
        p
    }

    fn read(&self, rel: &str) -> Option<String> {
        std::fs::read_to_string(self.path(rel)).ok()
    }

    /// Write a local file and make sure its timestamp differs from any earlier one.
    fn write(&self, rel: &str, content: &str) {
        let p = self.path(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, content).unwrap();
        bump_mtime(&p);
    }

    async fn run(&self) -> Report {
        self.run_with(Options::default()).await
    }

    async fn run_with(&self, opts: Options) -> Report {
        let conn = self.cat.connection("lib").unwrap().unwrap();
        Engine::new(&self.cat, &self.remote, conn, opts).run().await.unwrap()
    }
}

fn bump_mtime(p: &Path) {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(10);
    let secs = NEXT.fetch_add(10, std::sync::atomic::Ordering::SeqCst);
    let t = SystemTime::now() + Duration::from_secs(secs);
    std::fs::File::options().write(true).open(p).unwrap().set_modified(t).unwrap();
}

fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
        .collect();
    v.sort();
    v
}

// ---------------------------------------------------------------- Archive --

#[tokio::test]
async fn archive_downloads_then_follows_changes() {
    let rig = Rig::new(Mode::Archive);
    rig.remote.put("a.txt", b"alpha");
    rig.remote.put("docs/b.txt", b"bravo");
    rig.remote.put("docs/deep/c.txt", b"charlie");

    let r = rig.run().await;
    assert_eq!(r.downloaded, 3);
    assert_eq!(rig.read("a.txt").as_deref(), Some("alpha"));
    assert_eq!(rig.read("docs/deep/c.txt").as_deref(), Some("charlie"));

    rig.remote.put("docs/b.txt", b"bravo two");
    rig.remote.put("d.txt", b"delta");
    rig.remote.remove("a.txt");
    rig.remote.rename("docs/deep", "docs/renamed");

    let r = rig.run().await;
    assert_eq!(r.failed, 0, "{:?}", r.warnings);
    assert_eq!(rig.read("docs/b.txt").as_deref(), Some("bravo two"));
    assert_eq!(rig.read("d.txt").as_deref(), Some("delta"));
    assert!(!rig.path("a.txt").exists(), "deleted on the server, removed from the archive");
    assert!(!rig.path("docs/deep").exists());
    assert_eq!(rig.read("docs/renamed/c.txt").as_deref(), Some("charlie"));
    assert_eq!(r.downloaded, 2, "a rename must not download again");

    let r = rig.run().await;
    assert_eq!(r.changes(), 0, "nothing changed, nothing to do");
    assert_eq!(rig.remote.writes(), 0, "archive never changes the server");
}

#[tokio::test]
async fn archive_never_uploads_local_changes() {
    let rig = Rig::new(Mode::Archive);
    rig.remote.put("a.txt", b"alpha");
    rig.run().await;
    rig.write("a.txt", "edited here");
    rig.write("extra.txt", "only here");
    std::fs::remove_file(rig.path("a.txt")).ok();
    rig.write("another.txt", "x");
    rig.run().await;
    assert_eq!(rig.remote.writes(), 0);
    assert_eq!(rig.remote.file_count(), 1);
}

#[tokio::test]
async fn scan_is_paged_and_survives_a_lost_bookmark() {
    let rig = Rig::new(Mode::Archive);
    for i in 0..7 {
        rig.remote.put(&format!("f{i}.txt"), format!("file {i}").as_bytes());
    }
    rig.remote.set_page_size(2);
    let r = rig.run().await;
    assert_eq!(r.downloaded, 7);

    // The bookmark expires and a file vanished without the feed mentioning it.
    rig.remote.remove_silently("f3.txt");
    rig.remote.put("f0.txt", b"changed");
    rig.remote.expire_bookmarks();
    let r = rig.run().await;
    assert_eq!(r.failed, 0, "{:?}", r.warnings);
    assert!(!rig.path("f3.txt").exists(), "the rescan noticed the missing file");
    assert_eq!(rig.read("f0.txt").as_deref(), Some("changed"));
    assert_eq!(rig.read("f6.txt").as_deref(), Some("file 6"));
    assert_eq!(r.downloaded, 1, "a rescan must not download unchanged files again");
}

#[tokio::test]
async fn existing_identical_files_are_adopted_not_downloaded() {
    let rig = Rig::new(Mode::Archive);
    rig.remote.put("same.txt", b"identical");
    rig.remote.put("differs.txt", b"server version");
    rig.write("same.txt", "identical");
    rig.write("differs.txt", "local version");

    let r = rig.run().await;
    assert_eq!(r.adopted, 1);
    assert_eq!(r.downloaded, 1);
    assert_eq!(rig.read("differs.txt").as_deref(), Some("server version"));
    assert_eq!(rig.read("differs (local copy).txt").as_deref(), Some("local version"));
}

#[tokio::test]
async fn server_delete_keeps_a_file_changed_here() {
    let rig = Rig::new(Mode::Archive);
    rig.remote.put("keep.txt", b"one");
    rig.remote.put("folder/inside.txt", b"two");
    rig.run().await;
    rig.write("keep.txt", "edited locally");
    rig.write("folder/mine.txt", "not from the server");
    rig.remote.remove("keep.txt");
    rig.remote.remove("folder");
    let r = rig.run().await;
    assert_eq!(rig.read("keep.txt").as_deref(), Some("edited locally"));
    assert!(!rig.path("folder/inside.txt").exists());
    assert_eq!(rig.read("folder/mine.txt").as_deref(), Some("not from the server"));
    assert!(r.warnings.len() >= 2);
}

#[tokio::test]
async fn folder_renamed_and_its_old_name_reused() {
    let rig = Rig::new(Mode::Archive);
    rig.remote.put("A/old.txt", b"old");
    rig.run().await;
    rig.remote.rename("A", "B");
    rig.remote.put("A/new.txt", b"new");
    let r = rig.run().await;
    assert_eq!(r.failed, 0, "{:?}", r.warnings);
    assert_eq!(rig.read("B/old.txt").as_deref(), Some("old"));
    assert_eq!(rig.read("A/new.txt").as_deref(), Some("new"));
    assert_eq!(names(&rig.local()), vec!["A", "B"]);
    assert_eq!(names(&rig.path("A")), vec!["new.txt"]);
}

#[tokio::test]
async fn dry_run_changes_nothing() {
    let rig = Rig::new(Mode::Sync);
    rig.remote.put("a.txt", b"alpha");
    let r = rig
        .run_with(Options {
            dry_run: true,
            ..Default::default()
        })
        .await;
    assert_eq!(r.downloaded, 1, "reported as planned");
    assert!(!rig.local().exists() || names(&rig.local()).is_empty());

    rig.run().await;
    rig.write("new.txt", "local");
    std::fs::remove_file(rig.path("a.txt")).unwrap();
    let r = rig
        .run_with(Options {
            dry_run: true,
            ..Default::default()
        })
        .await;
    assert_eq!(r.uploaded, 1);
    assert_eq!(r.deleted_remote, 1);
    assert_eq!(rig.remote.writes(), 0);
    assert!(rig.remote.exists("a.txt"));
}

// ------------------------------------------------------------------- Sync --

#[tokio::test]
async fn sync_sends_new_and_changed_files() {
    let rig = Rig::new(Mode::Sync);
    rig.remote.put("a.txt", b"alpha");
    rig.run().await;

    rig.write("a.txt", "alpha edited");
    rig.write("new/sub/n.txt", "new file");
    rig.write("~$lock.docx", "office lock file");
    rig.write("my_vti_notes.txt", "x");
    let r = rig.run().await;
    assert_eq!(r.failed, 0, "{:?}", r.warnings);
    assert_eq!(r.uploaded, 2);
    assert_eq!(rig.remote.read("a.txt").unwrap(), b"alpha edited");
    assert_eq!(rig.remote.read("new/sub/n.txt").unwrap(), b"new file");
    assert!(!rig.remote.exists("~$lock.docx"));

    let writes = rig.remote.writes();
    let r = rig.run().await;
    assert_eq!(r.changes(), 0, "second run is a no-op: {:?}", r);
    assert_eq!(rig.remote.writes(), writes);
    assert_eq!(rig.remote.downloads(), 1, "our own uploads are not downloaded back");
}

#[tokio::test]
async fn sync_conflict_keeps_both_versions() {
    let rig = Rig::new(Mode::Sync);
    rig.remote.put("report.txt", b"original");
    rig.run().await;

    rig.write("report.txt", "my edit");
    rig.remote.put("report.txt", b"their edit");
    let r = rig.run().await;
    assert_eq!(r.failed, 0, "{:?}", r.warnings);
    assert_eq!(r.conflicts, 1);
    assert_eq!(rig.read("report.txt").as_deref(), Some("their edit"));
    assert_eq!(rig.read("report (local copy).txt").as_deref(), Some("my edit"));
    assert_eq!(rig.remote.read("report.txt").unwrap(), b"their edit", "nothing overwritten");
    assert_eq!(rig.remote.read("report (local copy).txt").unwrap(), b"my edit");
}

#[tokio::test]
async fn sync_local_delete_reaches_the_server() {
    let rig = Rig::new(Mode::Sync);
    rig.remote.put("a.txt", b"alpha");
    rig.remote.put("dir/b.txt", b"bravo");
    rig.remote.put("dir/c.txt", b"charlie");
    rig.remote.put("keep.txt", b"keep");
    rig.run().await;

    std::fs::remove_file(rig.path("a.txt")).unwrap();
    std::fs::remove_dir_all(rig.path("dir")).unwrap();
    let r = rig.run().await;
    assert_eq!(r.deleted_remote, 2, "one file and one folder: {:?}", r.warnings);
    assert!(!rig.remote.exists("a.txt"));
    assert!(!rig.remote.exists("dir"));
    assert!(rig.remote.exists("keep.txt"));

    let r = rig.run().await;
    assert_eq!(r.changes(), 0, "{:?}", r);
    assert_eq!(rig.read("keep.txt").as_deref(), Some("keep"));
}

#[tokio::test]
async fn sync_holds_back_mass_deletion() {
    let rig = Rig::new(Mode::Sync);
    for i in 0..30 {
        rig.remote.put(&format!("f{i:02}.txt"), b"x");
    }
    rig.remote.put("stay.txt", b"stay");
    rig.run().await;
    for i in 0..30 {
        std::fs::remove_file(rig.path(&format!("f{i:02}.txt"))).unwrap();
    }
    let r = rig.run().await;
    assert_eq!(r.held_deletes, 30);
    assert_eq!(r.deleted_remote, 0);
    assert_eq!(rig.remote.file_count(), 31);

    let r = rig
        .run_with(Options {
            confirm_deletes: true,
            ..Default::default()
        })
        .await;
    assert_eq!(r.deleted_remote, 30);
    assert_eq!(rig.remote.file_count(), 1);
}

#[tokio::test]
async fn sync_refuses_when_the_local_folder_vanishes() {
    let rig = Rig::new(Mode::Sync);
    rig.remote.put("a.txt", b"alpha");
    rig.remote.put("b.txt", b"bravo");
    rig.run().await;

    // Emptied folder: held back even though it is under the usual limit.
    std::fs::remove_file(rig.path("a.txt")).unwrap();
    std::fs::remove_file(rig.path("b.txt")).unwrap();
    let r = rig.run().await;
    assert_eq!(r.held_deletes, 2);
    assert_eq!(rig.remote.file_count(), 2);

    // Missing folder (an unplugged drive, say): the run stops outright.
    std::fs::remove_dir_all(rig.local()).unwrap();
    let conn = rig.cat.connection("lib").unwrap().unwrap();
    let err = Engine::new(&rig.cat, &rig.remote, conn, Options::default()).run().await;
    assert!(err.is_err());
    assert_eq!(rig.remote.file_count(), 2);
}

#[tokio::test]
async fn sync_local_rename_is_a_move_not_a_reupload() {
    let rig = Rig::new(Mode::Sync);
    let id = rig.remote.put("docs/plan.txt", b"the plan");
    rig.run().await;
    std::fs::create_dir_all(rig.path("archive")).unwrap();
    std::fs::rename(rig.path("docs/plan.txt"), rig.path("archive/plan-2026.txt")).unwrap();
    let r = rig.run().await;
    assert_eq!(r.failed, 0, "{:?}", r.warnings);
    assert_eq!(r.moved_remote, 1);
    assert_eq!(r.uploaded, 0);
    assert_eq!(r.deleted_remote, 0);
    assert_eq!(rig.remote.id_of("archive/plan-2026.txt"), Some(id), "same item, so history is kept");
    assert!(!rig.remote.exists("docs/plan.txt"));
}

#[tokio::test]
async fn sync_delete_here_but_changed_there_restores_the_file() {
    let rig = Rig::new(Mode::Sync);
    rig.remote.put("a.txt", b"one");
    rig.remote.put("other.txt", b"other");
    rig.run().await;
    std::fs::remove_file(rig.path("a.txt")).unwrap();
    rig.remote.put("a.txt", b"two");
    let r = rig.run().await;
    assert_eq!(r.deleted_remote, 0);
    assert_eq!(rig.read("a.txt").as_deref(), Some("two"));
    assert!(rig.remote.exists("a.txt"));
}

// ----------------------------------------------------------------- Ingest --

fn snapshot(dir: &Path) -> Vec<(String, u64, SystemTime)> {
    let mut out = Vec::new();
    for e in walkdir::WalkDir::new(dir).sort_by_file_name() {
        let e = e.unwrap();
        let m = e.metadata().unwrap();
        // Directory timestamps settle lazily on NTFS, so only files are compared by time.
        let when = if m.is_dir() { SystemTime::UNIX_EPOCH } else { m.modified().unwrap() };
        out.push((e.path().display().to_string(), m.len(), when));
    }
    out
}

#[tokio::test]
async fn ingest_uploads_and_never_touches_the_source() {
    let rig = Rig::new(Mode::Ingest);
    rig.write("top.txt", "top");
    rig.write("Projects/2024/plan.txt", "plan");
    rig.write("Projects/my_vti_notes.txt", "rejected by the server");
    rig.write("Projects/Thumbs.db", "clutter");
    rig.remote.put("already.txt", b"same content");
    rig.write("already.txt", "same content");
    rig.remote.put("clash.txt", b"server content");
    rig.write("clash.txt", "source content");
    let before = snapshot(&rig.local());

    let r = rig.run().await;
    assert_eq!(r.failed, 0, "{:?}", r.warnings);
    assert_eq!(r.uploaded, 2);
    assert_eq!(r.adopted, 1);
    assert_eq!(r.conflicts, 1);
    assert_eq!(rig.remote.read("Projects/2024/plan.txt").unwrap(), b"plan");
    assert_eq!(rig.remote.read("clash.txt").unwrap(), b"server content", "never overwritten");
    assert!(!rig.remote.exists("Projects/Thumbs.db"));
    assert_eq!(snapshot(&rig.local()), before, "the source is untouched");

    // Server-side changes are never pulled into the source.
    rig.remote.put("from-server.txt", b"x");
    rig.remote.remove("top.txt");
    let r = rig.run().await;
    assert_eq!(r.uploaded, 0, "already ingested: {:?}", r.warnings);
    assert_eq!(r.unchanged, 3);
    assert_eq!(snapshot(&rig.local()), before);
    assert!(!rig.remote.exists("top.txt"), "ingest does not re-upload what was removed later");
}

#[tokio::test]
async fn ingest_reuploads_changed_source_only_when_asked() {
    let rig = Rig::new(Mode::Ingest);
    rig.write("a.txt", "one");
    rig.run().await;
    rig.write("a.txt", "two!");
    let r = rig.run().await;
    assert_eq!(r.uploaded, 0);
    assert_eq!(rig.remote.read("a.txt").unwrap(), b"one");
    let r = rig
        .run_with(Options {
            ingest_update: true,
            ..Default::default()
        })
        .await;
    assert_eq!(r.uploaded, 1);
    assert_eq!(rig.remote.read("a.txt").unwrap(), b"two!");
}

#[tokio::test]
async fn ingest_follows_symbolic_links() {
    let rig = Rig::new(Mode::Ingest);
    let outside = rig.dir.path().join("elsewhere");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("linked.txt"), "via link").unwrap();
    rig.write("real.txt", "real");
    let link = rig.path("shortcut");
    #[cfg(windows)]
    let made = std::os::windows::fs::symlink_dir(&outside, &link);
    #[cfg(unix)]
    let made = std::os::unix::fs::symlink(&outside, &link);
    if made.is_err() {
        eprintln!("skipped: this account cannot create symbolic links");
        return;
    }
    let r = rig.run().await;
    assert_eq!(r.failed, 0, "{:?}", r.warnings);
    assert_eq!(rig.remote.read("shortcut/linked.txt").unwrap(), b"via link");
    assert_eq!(std::fs::read_to_string(outside.join("linked.txt")).unwrap(), "via link");
}

#[tokio::test]
async fn paths_longer_than_the_windows_limit_still_sync() {
    let rig = Rig::new(Mode::Sync);
    let deep: Vec<String> = (0..12).map(|i| format!("a-rather-long-folder-name-{i:02}")).collect();
    let rel = format!("{}/final document.txt", deep.join("/"));
    assert!(rig.path(&rel).as_os_str().len() > 300);
    rig.remote.put(&rel, b"deep content");
    let r = rig.run().await;
    assert_eq!(r.failed, 0, "{:?}", r.warnings);
    assert_eq!(rig.read(&rel).as_deref(), Some("deep content"));
    if cfg!(windows) {
        assert_eq!(r.long_paths, 1, "the long path is reported");
    }
    rig.write(&rel, "deep content, edited");
    let r = rig.run().await;
    assert_eq!(r.uploaded, 1, "{:?}", r.warnings);
    assert_eq!(rig.remote.read(&rel).unwrap(), b"deep content, edited");
}

#[tokio::test]
async fn ingest_preview_counts_every_folder_and_changes_nothing() {
    let rig = Rig::new(Mode::Ingest);
    rig.write("a/b/c/deep.txt", "deep");
    rig.write("a/top.txt", "top");
    let r = rig
        .run_with(Options {
            dry_run: true,
            ..Default::default()
        })
        .await;
    assert_eq!(r.remote_folders_created, 3, "a, a/b and a/b/c");
    assert_eq!(r.uploaded, 2);
    assert_eq!(rig.remote.writes(), 0);
}

// --------------------------------------------------------------- Problems --

#[tokio::test]
async fn problems_are_kept_until_they_are_no_longer_true() {
    use drivecraft::problems::Kind;
    let rig = Rig::new(Mode::Sync);
    let id = rig.cat.connection("lib").unwrap().unwrap().id;
    let listed = || -> Vec<(Kind, String)> {
        rig.cat.problems(id).unwrap().into_iter().map(|p| (p.kind, p.path)).collect()
    };
    rig.remote.put("report.txt", b"server version");
    rig.write("report.txt", "my version");
    rig.write("my_vti_notes.txt", "a name the server refuses");

    let r = rig.run().await;
    assert_eq!(r.failed, 0, "{:?}", r.warnings);
    assert_eq!(
        listed(),
        vec![(Kind::CopyKept, "report.txt".to_string()), (Kind::NotUploaded, "my_vti_notes.txt".to_string())]
    );

    // A preview records nothing and clears nothing.
    std::fs::rename(rig.path("my_vti_notes.txt"), rig.path("notes.txt")).unwrap();
    rig.run_with(Options { dry_run: true, ..Default::default() }).await;
    assert_eq!(listed().len(), 2);

    // The renamed file goes up, so that problem is over. The kept copy is still there.
    let r = rig.run().await;
    assert_eq!(r.uploaded, 1, "{:?}", r.warnings);
    assert_eq!(listed(), vec![(Kind::CopyKept, "report.txt".to_string())]);

    // Dealing with the copy ends the last one.
    std::fs::remove_file(rig.path("report (local copy).txt")).unwrap();
    rig.run().await;
    assert_eq!(listed(), vec![]);

    // A run that cannot start is itself a problem, until one finishes.
    std::fs::remove_dir_all(rig.local()).unwrap();
    let conn = rig.cat.connection("lib").unwrap().unwrap();
    assert!(Engine::new(&rig.cat, &rig.remote, conn, Options::default()).run().await.is_err());
    assert_eq!(listed(), vec![(Kind::Stopped, String::new())]);
    assert!(rig.cat.problems(id).unwrap()[0].message.contains("is missing"));
}

// --------------------------------------------------------------- Progress --

#[tokio::test]
async fn transfers_report_how_far_along_they_are() {
    let rig = Rig::new(Mode::Archive);
    for i in 0..6 {
        rig.remote.put(&format!("f{i}.txt"), format!("file number {i}").as_bytes());
    }
    let seen = std::cell::RefCell::new(Vec::new());
    let conn = rig.cat.connection("lib").unwrap().unwrap();
    let r = Engine::new(&rig.cat, &rig.remote, conn, Options::default())
        .with_progress(|m| seen.borrow_mut().push(m.clone()))
        .run()
        .await
        .unwrap();
    assert_eq!(r.downloaded, 6);
    let seen = seen.into_inner();
    let last = seen.last().expect("at least the final report");
    assert_eq!((last.verb, last.done, last.total), ("downloaded", 6, 6), "the last report says it is finished");
    assert_eq!(last.total_bytes, 6 * "file number 0".len() as u64);
    assert!(seen.windows(2).all(|w| w[0].done <= w[1].done), "it never goes backwards");
}

// ------------------------------------------------- ShareCraft: engine rules --

fn problems_of(rig: &Rig) -> Vec<(Kind, String, String)> {
    let id = rig.cat.connection("lib").unwrap().unwrap().id;
    rig.cat.problems(id).unwrap().into_iter().map(|p| (p.kind, p.path, p.message)).collect()
}

const LOST: &str = "You no longer have access to this file in the library. Your changes are kept here.";
const HELD: &str = "Being edited in ShareCraft. Your change will be sent when the editing ends.";
const READ_ONLY: &str = "This library is read-only. Your change is kept here and was not sent.";

#[tokio::test]
async fn relist_finds_new_and_lost_items() {
    let rig = Rig::sharecraft(Mode::Sync);
    rig.remote.put("docs/keep.txt", b"keep");
    rig.remote.put("docs/gone.txt", b"gone");
    rig.remote.put("docs/sub/deep.txt", b"deep");
    rig.remote.put("other/x.txt", b"x");
    assert_eq!(rig.run().await.downloaded, 4);

    // The feed was not told about any of this; only the folder is marked for a relist.
    rig.remote.put_silently("docs/new.txt", b"new");
    rig.remote.put_silently("docs/sub/newer.txt", b"newer");
    rig.remote.remove_silently("docs/gone.txt");
    rig.remote.remove_silently("docs/sub/deep.txt");
    rig.remote.remove_silently("other/x.txt");
    rig.remote.relist("docs");

    let r = rig.run().await;
    assert_eq!(r.failed, 0, "{:?}", r.warnings);
    assert_eq!(rig.read("docs/new.txt").as_deref(), Some("new"));
    assert_eq!(rig.read("docs/sub/newer.txt").as_deref(), Some("newer"));
    assert_eq!(rig.read("docs/keep.txt").as_deref(), Some("keep"));
    assert!(!rig.path("docs/gone.txt").exists(), "missing from the relist: lost, unchanged, removed");
    assert!(!rig.path("docs/sub/deep.txt").exists());
    assert!(rig.path("other/x.txt").exists(), "outside the relisted folder nothing is judged");
    assert_eq!(rig.remote.full_scans(), 1, "a relist is not a rescan");
    assert_eq!(problems_of(&rig), vec![]);
    assert_eq!(rig.remote.writes(), 0);

    // The relist is done: nothing more to do.
    assert_eq!(rig.run().await.changes(), 0);
}

#[tokio::test]
async fn relisting_the_root_never_deletes_it() {
    let rig = Rig::sharecraft(Mode::Sync);
    rig.remote.put("a.txt", b"a");
    rig.remote.put("b/c.txt", b"c");
    rig.run().await;

    rig.remote.remove_silently("a.txt");
    rig.remote.put_silently("d.txt", b"d");
    rig.remote.relist("");
    let r = rig.run().await;
    assert_eq!(r.failed, 0, "{:?}", r.warnings);
    assert!(rig.local().is_dir(), "the local sync folder stays");
    assert!(!rig.path("a.txt").exists());
    assert_eq!(rig.read("d.txt").as_deref(), Some("d"));
    assert_eq!(rig.read("b/c.txt").as_deref(), Some("c"));
    assert_eq!(rig.remote.writes(), 0);

    // And the run after it still works: the root is still known.
    rig.remote.put("e.txt", b"e");
    assert_eq!(rig.run().await.downloaded, 1);
}

#[tokio::test]
async fn lost_access_keeps_only_changed_files() {
    let rig = Rig::sharecraft(Mode::Sync);
    let id = rig.cat.connection("lib").unwrap().unwrap().id;
    let one = rig.remote.put("dir/one.txt", b"one");
    rig.remote.put("dir/two.txt", b"two");
    rig.remote.put("dir/three.txt", b"three");
    rig.run().await;
    rig.write("dir/two.txt", "two, edited here");

    rig.remote.lose_access("dir");
    let r = rig.run().await;
    assert_eq!(r.failed, 0, "{:?}", r.warnings);
    assert!(!rig.path("dir/one.txt").exists());
    assert!(!rig.path("dir/three.txt").exists());
    assert_eq!(rig.read("dir/two.txt").as_deref(), Some("two, edited here"));
    assert_eq!(
        problems_of(&rig),
        vec![(Kind::NoAccess, "dir/two.txt".to_string(), LOST.to_string())]
    );
    assert!(rig.cat.remote_get(id, &one).unwrap().is_none(), "no longer tracked");
    assert_eq!(rig.remote.writes(), 0, "nothing is sent to a library the person lost");

    // It stays kept, listed and unsent for as long as it is there.
    let r = rig.run().await;
    assert_eq!(r.failed, 0, "{:?}", r.warnings);
    assert_eq!(rig.remote.writes(), 0);
    assert_eq!(rig.read("dir/two.txt").as_deref(), Some("two, edited here"));
    assert_eq!(problems_of(&rig).len(), 1, "stays until dismissed or the file is gone");

    std::fs::remove_file(rig.path("dir/two.txt")).unwrap();
    rig.run().await;
    assert_eq!(problems_of(&rig), vec![], "the file is gone, so is the problem");
}

#[tokio::test]
async fn a_server_deletion_still_says_kept() {
    let rig = Rig::sharecraft(Mode::Sync);
    rig.remote.put("a.txt", b"a");
    rig.run().await;
    rig.write("a.txt", "edited here");
    rig.remote.remove("a.txt");
    rig.run().await;
    let listed = problems_of(&rig);
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].0, Kind::Kept);
}

#[tokio::test]
async fn full_relist_after_a_day_treats_missing_items_as_lost() {
    let rig = Rig::sharecraft(Mode::Sync);
    let id = rig.cat.connection("lib").unwrap().unwrap().id;
    rig.remote.put("a.txt", b"a");
    rig.remote.put("b.txt", b"b");
    rig.run().await;
    assert_eq!(rig.remote.full_scans(), 1);
    assert!(rig.cat.connection("lib").unwrap().unwrap().last_full.is_some(), "the full listing is dated");

    // Within a day nothing is listed again, so a silent removal goes unnoticed.
    rig.remote.remove_silently("a.txt");
    rig.remote.remove_silently("b.txt");
    rig.run().await;
    assert_eq!(rig.remote.full_scans(), 1);
    assert!(rig.path("a.txt").exists());
    rig.write("b.txt", "b, edited here");

    // A day and an hour later the whole library is listed from scratch.
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
    rig.cat.set_last_full(id, now - 25 * 3600).unwrap();
    let r = rig.run().await;
    assert_eq!(r.failed, 0, "{:?}", r.warnings);
    assert_eq!(rig.remote.full_scans(), 2);
    assert!(!rig.path("a.txt").exists(), "unchanged and missing: removed");
    assert_eq!(rig.read("b.txt").as_deref(), Some("b, edited here"), "changed and missing: kept");
    assert_eq!(problems_of(&rig), vec![(Kind::NoAccess, "b.txt".to_string(), LOST.to_string())]);
    assert_eq!(rig.remote.writes(), 0);
    assert!(rig.cat.connection("lib").unwrap().unwrap().last_full.unwrap() >= now, "dated again");

    rig.run().await;
    assert_eq!(rig.remote.full_scans(), 2, "once a day, not every run");
}

#[tokio::test]
async fn microsoft_libraries_are_never_listed_in_full_again() {
    let rig = Rig::new(Mode::Sync);
    let id = rig.cat.connection("lib").unwrap().unwrap().id;
    rig.remote.put("a.txt", b"a");
    rig.run().await;
    rig.cat.set_last_full(id, 0).unwrap();
    rig.run().await;
    assert_eq!(rig.remote.full_scans(), 1);
}

#[tokio::test]
async fn held_upload_waits_and_is_sent_after_live_ends() {
    let rig = Rig::sharecraft(Mode::Sync);
    rig.remote.put("a.txt", b"v1");
    rig.run().await;
    rig.remote.set_live("a.txt", true);
    rig.run().await;

    rig.write("a.txt", "v2 from the PC");
    for _ in 0..2 {
        let r = rig.run().await;
        assert_eq!(r.uploaded, 0);
        assert_eq!(r.conflicts, 0);
        assert_eq!(r.failed, 0, "{:?}", r.warnings);
        assert_eq!(rig.remote.read("a.txt").unwrap(), b"v1");
        assert_eq!(names(&rig.local()), vec!["a.txt"], "no conflict copy");
        assert_eq!(problems_of(&rig), vec![(Kind::BeingEdited, "a.txt".to_string(), HELD.to_string())]);
    }

    // The session ends. The change feed never says so; the next run's upload finds out.
    rig.remote.set_live("a.txt", false);
    let r = rig.run().await;
    assert_eq!(r.uploaded, 1);
    assert_eq!(rig.remote.read("a.txt").unwrap(), b"v2 from the PC");
    assert_eq!(names(&rig.local()), vec!["a.txt"]);
    assert_eq!(problems_of(&rig), vec![], "cleared by the run that sent it");
}

#[tokio::test]
async fn a_refused_upload_is_held_the_same_way() {
    let rig = Rig::sharecraft(Mode::Sync);
    rig.remote.put("a.txt", b"v1");
    rig.run().await;
    // Nothing in the feed says it is live: only the upload finds out.
    rig.remote.set_live_silently("a.txt", true);
    rig.write("a.txt", "v2");
    let r = rig.run().await;
    assert_eq!((r.uploaded, r.conflicts, r.failed), (0, 0, 0));
    assert_eq!(rig.remote.read("a.txt").unwrap(), b"v1");
    assert_eq!(names(&rig.local()), vec!["a.txt"]);
    assert_eq!(problems_of(&rig), vec![(Kind::BeingEdited, "a.txt".to_string(), HELD.to_string())]);

    rig.remote.set_live_silently("a.txt", false);
    assert_eq!(rig.run().await.uploaded, 1);
    assert_eq!(problems_of(&rig), vec![]);
}

#[tokio::test]
async fn held_upload_then_newer_version_keeps_both() {
    let rig = Rig::sharecraft(Mode::Sync);
    rig.remote.put("a.txt", b"v1");
    rig.run().await;
    rig.remote.set_live("a.txt", true);
    rig.run().await;
    rig.write("a.txt", "v2 from the PC");
    rig.run().await;
    assert_eq!(rig.remote.read("a.txt").unwrap(), b"v1");

    // The live session saves, then ends (the feed shows the save, not the end).
    rig.remote.put("a.txt", b"v3 from the live session");
    rig.remote.set_live("a.txt", false);
    let r = rig.run().await;
    assert_eq!(r.failed, 0, "{:?}", r.warnings);
    assert_eq!(
        rig.remote.read("a.txt").unwrap(),
        b"v3 from the live session",
        "the live session's version is never overwritten"
    );
    assert_eq!(rig.read("a.txt").as_deref(), Some("v3 from the live session"));
    assert_eq!(rig.read("a (local copy).txt").as_deref(), Some("v2 from the PC"), "the PC's version is kept");
    assert_eq!(rig.remote.read("a (local copy).txt").unwrap(), b"v2 from the PC", "and sent as its own file");
    assert!(r.conflicts >= 1);
}

#[tokio::test]
async fn held_upload_retried_when_live_end_not_reported() {
    let rig = Rig::sharecraft(Mode::Sync);
    rig.remote.put("a.txt", b"v1");
    rig.remote.put("b.txt", b"b1");
    rig.run().await;
    rig.remote.set_live("a.txt", true);
    rig.run().await;
    rig.write("a.txt", "v2 from the PC");
    assert_eq!(rig.run().await.uploaded, 0);

    // The session ends, which the feed never reports. Unrelated changes keep arriving.
    rig.remote.set_live("a.txt", false);
    rig.remote.put("b.txt", b"b2");
    let r = rig.run().await;
    assert_eq!((r.uploaded, r.conflicts, r.failed), (1, 0, 0), "{:?}", r.warnings);
    assert_eq!(rig.remote.read("a.txt").unwrap(), b"v2 from the PC");
    assert_eq!(rig.read("b.txt").as_deref(), Some("b2"));
    assert_eq!(problems_of(&rig), vec![]);
}

#[tokio::test]
async fn held_upload_never_overwrites_a_version_the_feed_did_not_show() {
    let rig = Rig::sharecraft(Mode::Sync);
    rig.remote.put("a.txt", b"v1");
    rig.run().await;
    rig.remote.set_live("a.txt", true);
    rig.run().await;
    rig.write("a.txt", "v2 from the PC");
    rig.run().await;

    // The session saves and ends, and nothing in the feed shows either: the upload goes
    // out with the old version tag and the server refuses it.
    rig.remote.put_silently("a.txt", b"v3 from the live session");
    rig.remote.set_live("a.txt", false);
    let r = rig.run().await;
    assert_eq!(rig.remote.read("a.txt").unwrap(), b"v3 from the live session");
    assert!(r.conflicts >= 1, "{:?}", r.warnings);
    assert_eq!(r.uploaded, 0);
}

#[tokio::test]
async fn unavailable_keeps_local_copy() {
    let rig = Rig::sharecraft(Mode::Sync);
    rig.remote.put("a.txt", b"v1");
    rig.remote.put("b.txt", b"b");
    rig.run().await;

    // A new version that cannot be had now: the old copy stays and nothing is fetched.
    rig.remote.put("a.txt", b"v2");
    rig.remote.set_unavailable("a.txt", Some("still being scanned"));
    let downloads = rig.remote.downloads();
    let r = rig.run().await;
    assert_eq!(r.failed, 0, "{:?}", r.warnings);
    assert_eq!(rig.read("a.txt").as_deref(), Some("v1"), "the local copy is kept");
    assert_eq!(rig.remote.downloads(), downloads, "not downloaded");
    assert_eq!(
        problems_of(&rig),
        vec![(Kind::Unavailable, "a.txt".to_string(), "still being scanned".to_string())]
    );
    assert_eq!(rig.remote.writes(), 0);

    // Still unavailable and then gone from the server: not deleted here either way.
    let r = rig.run().await;
    assert_eq!(r.deleted_local, 0);
    assert_eq!(rig.read("a.txt").as_deref(), Some("v1"));
    assert_eq!(problems_of(&rig).len(), 1, "listed again by the next run");

    // Available again: it comes down and the problem goes.
    rig.remote.set_unavailable("a.txt", None);
    let r = rig.run().await;
    assert_eq!(r.downloaded, 1);
    assert_eq!(rig.read("a.txt").as_deref(), Some("v2"));
    assert_eq!(problems_of(&rig), vec![]);
}

#[tokio::test]
async fn an_unavailable_new_file_is_not_downloaded() {
    let rig = Rig::sharecraft(Mode::Sync);
    rig.remote.put("new.txt", b"n");
    rig.remote.set_unavailable("new.txt", Some("quarantined"));
    let r = rig.run().await;
    assert_eq!(r.downloaded, 0);
    assert!(!rig.path("new.txt").exists());
    assert_eq!(problems_of(&rig), vec![(Kind::Unavailable, "new.txt".to_string(), "quarantined".to_string())]);
}

#[tokio::test]
async fn read_only_never_uploads() {
    let rig = Rig::sharecraft(Mode::Sync);
    let id = rig.cat.connection("lib").unwrap().unwrap().id;
    rig.remote.put("a.txt", b"a");
    rig.remote.put("gone.txt", b"g");
    rig.run().await;
    rig.cat.set_read_only(id, true).unwrap();

    rig.write("a.txt", "edited");
    rig.write("new.txt", "brand new");
    rig.write("folder/inner.txt", "in a new folder");
    std::fs::remove_file(rig.path("gone.txt")).unwrap();
    let r = rig.run().await;
    assert_eq!(r.failed, 0, "{:?}", r.warnings);
    assert_eq!((r.uploaded, r.remote_folders_created, r.deleted_remote), (0, 0, 0));
    assert_eq!(rig.remote.writes(), 0);
    assert_eq!(rig.remote.read("a.txt").unwrap(), b"a");
    assert!(rig.remote.exists("gone.txt"), "a deletion here is not sent either");
    assert!(!rig.remote.exists("new.txt"));
    assert!(!rig.remote.exists("folder"));
    let listed = problems_of(&rig);
    for path in ["a.txt", "new.txt", "folder"] {
        assert!(
            listed.contains(&(Kind::ReadOnly, path.to_string(), READ_ONLY.to_string())),
            "{path} should be listed: {listed:?}"
        );
    }
    // Kept here, exactly as they were.
    assert_eq!(rig.read("a.txt").as_deref(), Some("edited"));
    assert_eq!(rig.read("new.txt").as_deref(), Some("brand new"));

    // Run again: still nothing sent.
    rig.run().await;
    assert_eq!(rig.remote.writes(), 0);
}
#[tokio::test]
async fn lost_access_kept_file_not_uploaded_after_failed_run() {
    let rig = Rig::sharecraft(Mode::Sync);
    let id = rig.cat.connection("lib").unwrap().unwrap().id;
    rig.remote.put("dir/two.txt", b"two");
    rig.run().await;
    rig.write("dir/two.txt", "two, edited here");
    rig.remote.lose_access("dir");
    rig.run().await;
    // As if the run had stopped before its problems were stored: no problem rows at all.
    rig.cat.record_stopped(id, "stopped", 1).unwrap();
    rig.cat.dismiss_lasting(id).unwrap();
    assert!(problems_of(&rig).iter().all(|p| p.0 != Kind::NoAccess));
    rig.run().await;
    assert_eq!(rig.remote.writes(), 0);
    assert!(!rig.remote.exists("dir"));
    assert_eq!(rig.read("dir/two.txt").as_deref(), Some("two, edited here"));
}

#[tokio::test]
async fn lost_access_kept_file_not_uploaded_after_dismiss() {
    let rig = Rig::sharecraft(Mode::Sync);
    let id = rig.cat.connection("lib").unwrap().unwrap().id;
    rig.remote.put("dir/two.txt", b"two");
    rig.run().await;
    rig.write("dir/two.txt", "two, edited here");
    rig.remote.lose_access("dir");
    rig.run().await;
    assert!(rig.cat.dismiss_problem(id, Kind::NoAccess, "dir/two.txt").unwrap());
    rig.run().await;
    assert_eq!(rig.remote.writes(), 0);
    assert!(!rig.remote.exists("dir/two.txt"));

    // Once the file is gone from the path the block goes with it.
    std::fs::remove_file(rig.path("dir/two.txt")).unwrap();
    rig.run().await;
    rig.write("dir/two.txt", "a new file at the same path");
    rig.remote.mkdir("dir");
    rig.run().await;
    assert!(rig.remote.exists("dir/two.txt"), "an ordinary new file again");
}

#[tokio::test]
async fn nested_lost_folder_keeps_changed_file() {
    let rig = Rig::sharecraft(Mode::Sync);
    rig.remote.put("top/mid/deep/a.txt", b"a");
    rig.remote.put("top/mid/b.txt", b"b");
    rig.remote.put("top/c.txt", b"c");
    rig.remote.put("empty/d.txt", b"d");
    rig.run().await;
    rig.write("top/mid/deep/a.txt", "a, edited here");
    rig.remote.lose_access("top");
    rig.remote.lose_access("empty");
    let r = rig.run().await;
    assert_eq!(r.failed, 0, "{:?}", r.warnings);
    assert_eq!(rig.read("top/mid/deep/a.txt").as_deref(), Some("a, edited here"));
    assert!(!rig.path("top/mid/b.txt").exists());
    assert!(!rig.path("top/c.txt").exists());
    assert!(rig.path("top/mid/deep").is_dir(), "the parents of the kept file stay");
    assert!(!rig.path("empty").exists(), "a folder with nothing kept is removed");
    assert_eq!(
        problems_of(&rig),
        vec![(Kind::NoAccess, "top/mid/deep/a.txt".to_string(), LOST.to_string())]
    );
    rig.run().await;
    assert_eq!(rig.remote.writes(), 0);
    assert!(!rig.remote.exists("top"));
}

#[tokio::test]
async fn relist_children_failure_deletes_nothing() {
    let rig = Rig::sharecraft(Mode::Sync);
    rig.remote.put("docs/a.txt", b"a");
    rig.remote.put("docs/sub/b.txt", b"b");
    rig.run().await;
    rig.remote.remove_silently("docs/a.txt");
    rig.remote.remove_silently("docs/sub/b.txt");
    rig.remote.relist("docs");
    // The top folder lists fine; the sub-folder does not.
    rig.remote.fail_children("docs/sub", true);
    let r = rig.run().await;
    assert_eq!(r.failed, 0);
    assert!(rig.path("docs/a.txt").exists(), "a listing that did not finish judges nothing");
    assert!(rig.path("docs/sub/b.txt").exists());

    rig.remote.fail_children("docs/sub", false);
    rig.run().await;
    assert!(!rig.path("docs/a.txt").exists());
    assert!(!rig.path("docs/sub/b.txt").exists());
}

#[tokio::test]
async fn incomplete_full_relist_deletes_nothing() {
    let rig = Rig::sharecraft(Mode::Sync);
    let id = rig.cat.connection("lib").unwrap().unwrap().id;
    rig.remote.put("a.txt", b"a");
    rig.remote.put("b.txt", b"b");
    rig.run().await;
    rig.remote.remove_silently("a.txt");
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
    rig.cat.set_last_full(id, now - 25 * 3600).unwrap();
    rig.remote.set_page_size(1);
    rig.remote.fail_scan(true);
    let conn = rig.cat.connection("lib").unwrap().unwrap();
    assert!(Engine::new(&rig.cat, &rig.remote, conn, Options::default()).run().await.is_err());
    assert!(rig.path("a.txt").exists(), "half a listing deletes nothing");
    assert!(rig.path("b.txt").exists());

    rig.remote.fail_scan(false);
    rig.run().await;
    assert!(!rig.path("a.txt").exists(), "judged once the listing completed");
    assert!(rig.path("b.txt").exists());
}

#[tokio::test]
async fn sharecraft_resync_after_410_applies_lost_access_only_after_complete_listing() {
    let rig = Rig::sharecraft(Mode::Sync);
    rig.remote.put("a.txt", b"a");
    rig.remote.put("b.txt", b"b");
    rig.remote.put("c.txt", b"c");
    rig.run().await;
    rig.write("b.txt", "b, edited here");
    rig.remote.remove_silently("a.txt");
    rig.remote.remove_silently("b.txt");
    rig.remote.expire_bookmarks();
    rig.remote.set_page_size(1);
    rig.remote.fail_scan(true);
    let conn = rig.cat.connection("lib").unwrap().unwrap();
    assert!(Engine::new(&rig.cat, &rig.remote, conn, Options::default()).run().await.is_err());
    assert!(rig.path("a.txt").exists() && rig.path("b.txt").exists(), "nothing judged from half a listing");

    rig.remote.fail_scan(false);
    let r = rig.run().await;
    assert_eq!(r.failed, 0, "{:?}", r.warnings);
    assert!(!rig.path("a.txt").exists());
    assert_eq!(rig.read("b.txt").as_deref(), Some("b, edited here"));
    assert!(rig.path("c.txt").exists());
    assert_eq!(problems_of(&rig), vec![(Kind::NoAccess, "b.txt".to_string(), LOST.to_string())]);
    assert_eq!(rig.remote.writes(), 0);
}