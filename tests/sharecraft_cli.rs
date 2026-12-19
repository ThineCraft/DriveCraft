//! Connecting ShareCraft libraries from the command line, against the stand-in server.
//! The real `drivecraft` program is run, with its own data folder.

mod common;

use common::sharecraft_standin::{FakeShareCraft, KEY, LIBRARY};
use drivecraft::catalog::{Catalog, Mode};
use drivecraft::remote::{HashKind, Identity};
use drivecraft::sharecraft_auth::{save, ShareCraftSignIn};
use drivecraft::site::Service;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const ID1: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1";
const ID2: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbb2";

fn lib(id: &str, site: &str, name: &str, read_only: bool, on_demand: bool, size: u64) -> Value {
    json!({"id": id, "site": {"id": site, "name": site}, "name": name, "kind": "sharecraft",
        "read_only": read_only, "on_demand": on_demand, "size": size, "files": 2, "role": "editor"})
}

struct Pc {
    home: tempfile::TempDir,
    work: tempfile::TempDir,
}

impl Pc {
    fn signed_in_to(fake: &FakeShareCraft) -> Self {
        let pc = Pc { home: tempfile::tempdir().unwrap(), work: tempfile::tempdir().unwrap() };
        save(
            &pc.home.path().join("sharecraft-signins.bin"),
            &ShareCraftSignIn {
                server: fake.url(),
                key: KEY.to_string(),
                key_id: "key-1".into(),
                person: Identity { user_id: "u1".into(), name: "Tester".into(), groups: None },
            },
        )
        .unwrap();
        pc
    }

    fn catalog(&self) -> Catalog {
        Catalog::open(&self.home.path().join("catalog.db")).unwrap()
    }

    /// Runs `drivecraft` with no terminal on its input. Returns (exit code, output, errors).
    fn run(&self, args: &[&str]) -> (i32, String, String) {
        let out = Command::new(env!("CARGO_BIN_EXE_drivecraft"))
            .args(args)
            .current_dir(self.work.path())
            .env("DRIVECRAFT_HOME", self.home.path())
            .env("DRIVECRAFT_LOCK_WAIT_MS", "300")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).to_string(),
            String::from_utf8_lossy(&out.stderr).to_string(),
        )
    }

    fn folder(&self, name: &str) -> PathBuf {
        self.work.path().join(name)
    }
}

fn same_path(a: &Path, b: &Path) -> bool {
    a.to_string_lossy().trim_end_matches(['\\', '/']).eq_ignore_ascii_case(b.to_string_lossy().trim_end_matches(['\\', '/']))
}

#[tokio::test(flavor = "multi_thread")]
async fn connect_finds_library_and_records_service() {
    let fake = FakeShareCraft::start().await;
    fake.set_libraries(vec![
        lib(ID1, "Main", "Documents", false, false, 10),
        lib(ID2, "Main", "Archive", true, false, 10),
    ]);
    let pc = Pc::signed_in_to(&fake);
    let server = fake.server.uri();
    let folder = pc.folder("arch");

    let (code, out, err) = pc.run(&["connect", &server, "--library", "Main/Archive", "--folder", folder.to_str().unwrap()]);
    assert_eq!(code, 0, "{out}\n{err}");

    let cat = pc.catalog();
    let all = cat.connections().unwrap();
    assert_eq!(all.len(), 1);
    let c = &all[0];
    assert_eq!((c.service, c.hash_kind), (Service::ShareCraft, HashKind::Sha256));
    assert_eq!(c.drive_id, ID2);
    assert!(c.read_only, "the library is read-only on the server");
    assert_eq!(c.mode, Mode::Archive);
    assert!(same_path(&c.local_path, &folder), "{:?}", c.local_path);
    assert!(!c.web_url.contains(KEY), "the key never goes in the catalog");

    // A library that is not there is refused, with what can be chosen.
    let (code, _, err) = pc.run(&["connect", &server, "--library", "Main/Nope", "--folder", pc.folder("n").to_str().unwrap()]);
    assert_eq!(code, 2);
    assert!(err.contains("Nope") && err.contains("Main/Documents"), "{err}");
    assert_eq!(pc.catalog().connections().unwrap().len(), 1);

    // The first one is not connected twice.
    let (code, _, err) = pc.run(&["connect", &server, "--library", "Main/Archive", "--folder", pc.folder("again").to_str().unwrap()]);
    assert_eq!(code, 2);
    assert!(err.contains("already connected"), "{err}");

    // Without a sign-in for the server, the command says how to get one.
    let other = Pc { home: tempfile::tempdir().unwrap(), work: tempfile::tempdir().unwrap() };
    let (code, _, err) = other.run(&["connect", &server, "--library", "Main/Archive", "--folder", other.folder("x").to_str().unwrap()]);
    assert_eq!(code, 2);
    assert!(err.contains("Not signed in to") && err.contains("drivecraft login"), "{err}");
}

#[tokio::test(flavor = "multi_thread")]
async fn same_library_name_two_sites() {
    let fake = FakeShareCraft::start().await;
    fake.set_libraries(vec![
        lib(ID1, "Main", "Docs", false, false, 10),
        lib(ID2, "Branch", "Docs", false, false, 10),
    ]);
    let pc = Pc::signed_in_to(&fake);
    let server = fake.server.uri();

    // No folder given: the library's name, and when this PC already has that, the site too.
    let (code, out, err) = pc.run(&["connect", &server, "--library", "Main/Docs"]);
    assert_eq!(code, 0, "{out}\n{err}");
    let (code, out, err) = pc.run(&["connect", &server, "--library", "Branch/Docs"]);
    assert_eq!(code, 0, "{out}\n{err}");

    let all = pc.catalog().connections().unwrap();
    assert_eq!(all.len(), 2);
    let main = all.iter().find(|c| c.drive_id == ID1).unwrap();
    let branch = all.iter().find(|c| c.drive_id == ID2).unwrap();
    assert!(same_path(&main.local_path, &pc.folder("Docs")), "{:?}", main.local_path);
    assert!(same_path(&branch.local_path, &pc.folder("Docs (Branch)")), "{:?}", branch.local_path);
    assert_ne!(main.name, branch.name);
}

#[tokio::test(flavor = "multi_thread")]
async fn same_site_and_name_asks_for_the_id() {
    let fake = FakeShareCraft::start().await;
    fake.set_libraries(vec![
        lib(ID1, "Main", "Docs", false, false, 10),
        lib(ID2, "Main", "Docs", false, false, 10),
    ]);
    let pc = Pc::signed_in_to(&fake);
    let server = fake.server.uri();

    let (code, _, err) = pc.run(&["connect", &server, "--library", "Main/Docs", "--folder", pc.folder("d").to_str().unwrap()]);
    assert_eq!(code, 2);
    assert!(err.contains(ID1) && err.contains(ID2), "{err}");
    assert!(pc.catalog().connections().unwrap().is_empty());

    let (code, out, err) = pc.run(&["connect", &server, "--library", ID2, "--folder", pc.folder("d").to_str().unwrap()]);
    assert_eq!(code, 0, "{out}\n{err}");
    assert_eq!(pc.catalog().connections().unwrap()[0].drive_id, ID2);
}

#[tokio::test(flavor = "multi_thread")]
async fn on_demand_library_needs_yes_without_a_terminal() {
    let fake = FakeShareCraft::start().await;
    fake.set_libraries(vec![lib(ID1, "Main", "Big", false, true, 5 * 1024 * 1024)]);
    let pc = Pc::signed_in_to(&fake);
    let server = fake.server.uri();
    let folder = pc.folder("big");

    let (code, _, err) = pc.run(&["connect", &server, "--library", "Main/Big", "--folder", folder.to_str().unwrap()]);
    assert_eq!(code, 2);
    assert!(err.contains("--yes"), "{err}");
    assert!(err.contains("5.0 MB"), "the size is shown: {err}");
    assert!(pc.catalog().connections().unwrap().is_empty());

    let (code, out, err) = pc.run(&["connect", &server, "--library", "Main/Big", "--folder", folder.to_str().unwrap(), "--yes"]);
    assert_eq!(code, 0, "{out}\n{err}");
    assert_eq!(pc.catalog().connections().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn microsoft_only_commands_refuse_sharecraft() {
    let fake = FakeShareCraft::start().await;
    let pc = Pc::signed_in_to(&fake);
    let local = pc.folder("docs");
    std::fs::create_dir_all(&local).unwrap();
    std::fs::write(local.join("a.txt"), "a").unwrap();
    pc.catalog()
        .add_connection(
            "docs",
            ID1,
            fake.server.uri().trim_end_matches('/'),
            &local,
            Mode::Archive,
            Service::ShareCraft,
            HashKind::Sha256,
        )
        .unwrap();
    let file = local.join("a.txt");
    let file = file.to_str().unwrap();

    let commands: Vec<Vec<&str>> = vec![
        vec!["seed", "docs"],
        vec!["permissions", "docs"],
        vec!["permissions", "docs", "--probe"],
        vec!["checkouts", "docs"],
        vec!["checkout", file],
        vec!["checkin", file],
        vec!["recycle-bin", "docs"],
        vec!["details", file],
    ];
    for args in commands {
        let (code, out, err) = pc.run(&args);
        assert_eq!(code, 2, "{args:?}: {out}\n{err}");
        assert!(err.contains("Not available for ShareCraft libraries yet."), "{args:?}: {err}");
    }

    // The commands that do work for it do not refuse.
    let (code, out, err) = pc.run(&["status", "docs"]);
    assert_eq!(code, 0, "{out}\n{err}");
    let (code, out, err) = pc.run(&["problems", "docs"]);
    assert_eq!(code, 0, "{out}\n{err}");
}

#[tokio::test(flavor = "multi_thread")]
async fn bare_sync_continues_past_a_missing_sharecraft_sign_in() {
    let good = FakeShareCraft::start().await;
    good.put("a.txt", b"alpha");
    let signed_out = FakeShareCraft::start().await;
    let pc = Pc::signed_in_to(&good);

    // "aaa" sorts before "zzz": the connection with no sign-in is met first, and a
    // Microsoft connection with no sign-in either is in the list too.
    let (a, z, m) = (pc.folder("a"), pc.folder("z"), pc.folder("m"));
    for f in [&a, &z, &m] {
        std::fs::create_dir_all(f).unwrap();
    }
    let cat = pc.catalog();
    cat.add_connection("aaa", ID2, signed_out.server.uri().trim_end_matches('/'), &a, Mode::Archive, Service::ShareCraft, HashKind::Sha256)
        .unwrap();
    cat.add_connection("mmm", "drive", "https://contoso.sharepoint.com/sites/Team/Docs", &m, Mode::Archive, Service::SharePoint, HashKind::QuickXor)
        .unwrap();
    cat.add_connection("zzz", LIBRARY, good.server.uri().trim_end_matches('/'), &z, Mode::Archive, Service::ShareCraft, HashKind::Sha256)
        .unwrap();
    drop(cat);

    let (code, out, err) = pc.run(&["sync", "--no-seed"]);
    assert_eq!(code, 1, "one or more connections stopped: {out}\n{err}");
    assert!(out.contains("aaa: stopped: Not signed in to"), "{out}");
    assert!(out.contains("Run: drivecraft login"), "{out}");
    assert!(out.contains("mmm: stopped:"), "{out}");
    assert!(out.contains("zzz"), "{out}\n{err}");
    assert_eq!(std::fs::read_to_string(z.join("a.txt")).unwrap(), "alpha", "the signed-in library still synchronized: {out}\n{err}");
    let stopped = pc.catalog().problems(pc.catalog().connection("aaa").unwrap().unwrap().id).unwrap();
    assert!(!stopped.is_empty(), "the stop is recorded like any other");

    // Named explicitly, the connection without a sign-in still fails.
    let (code, out, _) = pc.run(&["sync", "aaa", "--no-seed"]);
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("aaa: stopped:"), "{out}");
}

// ---- open-link ----------------------------------------------------------------

fn open_link_arg(server: &str, library: &str, item: &str, name: &str) -> String {
    format!("drivecraft:open?server={server}&library={library}&item={item}&name={name}")
}

/// Runs `open-link` and returns (exit code, output, errors, the path printed).
fn open_it(pc: &Pc, link: &str) -> (i32, String, String, Option<PathBuf>) {
    let (code, out, err) = pc.run(&["open-link", link, "--no-launch"]);
    let path = out.lines().find_map(|l| l.strip_prefix("path: ")).map(PathBuf::from);
    (code, out, err, path)
}

fn opened_root(pc: &Pc) -> PathBuf {
    pc.home.path().join("opened files")
}

#[tokio::test(flavor = "multi_thread")]
async fn open_link_downloads_into_opened_files() {
    let fake = FakeShareCraft::start().await;
    let id = fake.put("docs/q.txt", b"quarterly");
    let pc = Pc::signed_in_to(&fake);
    let link = open_link_arg(fake.server.uri().trim_end_matches('/'), LIBRARY, &id, "q.txt");

    let (code, out, err, path) = open_it(&pc, &link);
    assert_eq!(code, 0, "{out}\n{err}");
    let path = path.expect("a path is printed");
    assert!(path.starts_with(opened_root(&pc)), "{path:?}");
    let rel: Vec<_> = path.strip_prefix(opened_root(&pc)).unwrap().components().map(|c| c.as_os_str().to_string_lossy().to_string()).collect();
    assert_eq!(&rel[1..], ["Main", "Documents", "docs", "q.txt"], "{rel:?}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "quarterly");
    assert!(out.contains("launch: default") && out.contains("read-only: no"), "{out}");

    // Only the one file came down.
    fake.put("docs/other.txt", b"other");
    assert!(!path.parent().unwrap().join("other.txt").exists());
    let all = pc.catalog().connections().unwrap();
    assert_eq!(all.len(), 1);
    assert!(all[0].opened_only);
}

#[tokio::test(flavor = "multi_thread")]
async fn open_link_uses_synced_copy() {
    let fake = FakeShareCraft::start().await;
    let id = fake.put("docs/q.txt", b"quarterly");
    let pc = Pc::signed_in_to(&fake);
    let server = fake.server.uri();
    let folder = pc.folder("docs-sync");
    let (code, out, err) = pc.run(&["connect", &server, "--library", "Main/Documents", "--folder", folder.to_str().unwrap()]);
    assert_eq!(code, 0, "{out}\n{err}");

    let link = open_link_arg(server.trim_end_matches('/'), LIBRARY, &id, "q.txt");
    let (code, out, err, path) = open_it(&pc, &link);
    assert_eq!(code, 0, "{out}\n{err}");
    let path = path.unwrap();
    assert!(path.starts_with(&folder), "{path:?}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "quarterly");
    assert!(!opened_root(&pc).exists(), "no second copy");
    assert_eq!(pc.catalog().connections().unwrap().len(), 1);

    // Already on disk: opened without asking the server for anything more.
    let before = fake.requests().len();
    let (code, _, err, again) = open_it(&pc, &link);
    assert_eq!(code, 0, "{err}");
    assert_eq!(again.unwrap(), path);
    assert_eq!(fake.requests().len(), before + 1, "only the item itself is asked for: {:?}", fake.requests());
}

#[tokio::test(flavor = "multi_thread")]
async fn open_link_second_time_keeps_edits() {
    let fake = FakeShareCraft::start().await;
    let id = fake.put("q.txt", b"quarterly");
    let pc = Pc::signed_in_to(&fake);
    let link = open_link_arg(fake.server.uri().trim_end_matches('/'), LIBRARY, &id, "q.txt");

    let (code, out, err, path) = open_it(&pc, &link);
    assert_eq!(code, 0, "{out}\n{err}");
    let path = path.unwrap();
    std::fs::write(&path, "my edit, longer than before").unwrap();

    let (code, out, err, again) = open_it(&pc, &link);
    assert_eq!(code, 0, "{out}\n{err}");
    assert_eq!(again.unwrap(), path);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "my edit, longer than before");
    assert_eq!(pc.catalog().connections().unwrap().len(), 1, "the same connection is reused");
}

#[tokio::test(flavor = "multi_thread")]
async fn open_link_unknown_server_asks_first() {
    let known = FakeShareCraft::start().await;
    let stranger = FakeShareCraft::start().await;
    let id = stranger.put("q.txt", b"x");
    let pc = Pc::signed_in_to(&known);
    let stranger_url = stranger.server.uri();
    let link = open_link_arg(stranger_url.trim_end_matches('/'), LIBRARY, &id, "q.txt");

    let (code, out, err, _) = open_it(&pc, &link);
    assert_ne!(code, 0, "{out}");
    assert!(err.contains(stranger_url.trim_end_matches('/')), "the server's address is named: {err}");
    assert!(err.contains("drivecraft login"), "{err}");
    assert!(stranger.requests().is_empty(), "nothing reached the server: {:?}", stranger.requests());
    assert!(known.requests().is_empty());
    assert!(pc.catalog().connections().unwrap().is_empty());
    assert!(!opened_root(&pc).exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn open_link_folder_refused() {
    let fake = FakeShareCraft::start().await;
    let id = fake.mkdir("docs");
    let pc = Pc::signed_in_to(&fake);
    let link = open_link_arg(fake.server.uri().trim_end_matches('/'), LIBRARY, &id, "docs");
    let (code, _, err, _) = open_it(&pc, &link);
    assert_ne!(code, 0);
    assert!(err.contains("Only files open on the desktop."), "{err}");
    assert!(pc.catalog().connections().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn open_link_gone() {
    let fake = FakeShareCraft::start().await;
    let id = fake.put("q.txt", b"x");
    fake.remove("q.txt");
    let pc = Pc::signed_in_to(&fake);
    let link = open_link_arg(fake.server.uri().trim_end_matches('/'), LIBRARY, &id, "q.txt");
    let (code, _, err, _) = open_it(&pc, &link);
    assert_ne!(code, 0);
    assert!(err.contains("This file is no longer in ShareCraft."), "{err}");
    assert!(pc.catalog().connections().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn open_link_read_only() {
    let fake = FakeShareCraft::start().await;
    fake.set_libraries(vec![lib(LIBRARY, "Main", "Documents", true, false, 10)]);
    let id = fake.put("q.txt", b"x");
    let pc = Pc::signed_in_to(&fake);
    let link = open_link_arg(fake.server.uri().trim_end_matches('/'), LIBRARY, &id, "q.txt");
    let (code, out, err, path) = open_it(&pc, &link);
    assert_eq!(code, 0, "{out}\n{err}");
    assert!(out.contains("read-only: yes"), "{out}");
    assert!(path.unwrap().is_file());
}

#[tokio::test(flavor = "multi_thread")]
async fn open_link_executable_revealed() {
    let fake = FakeShareCraft::start().await;
    let id = fake.put("run.exe", b"MZ");
    let xlsx = fake.put("sheet.xlsx", b"PK");
    let pc = Pc::signed_in_to(&fake);
    let server = fake.server.uri();
    let server = server.trim_end_matches('/');

    // The name in the link is only for show: the server's name decides.
    let (code, out, err, path) = open_it(&pc, &open_link_arg(server, LIBRARY, &id, "notes.txt"));
    assert_eq!(code, 0, "{out}\n{err}");
    assert!(out.contains("launch: reveal"), "{out}");
    assert!(path.unwrap().is_file());

    // No Craft app is installed beside the test program, so it falls back.
    let (code, out, err, _) = open_it(&pc, &open_link_arg(server, LIBRARY, &xlsx, "sheet.xlsx"));
    assert_eq!(code, 0, "{out}\n{err}");
    assert!(out.contains("launch: default"), "{out}");
}

#[tokio::test(flavor = "multi_thread")]
async fn open_link_unknown_verb() {
    let fake = FakeShareCraft::start().await;
    let pc = Pc::signed_in_to(&fake);
    let (code, _, err, _) = open_it(&pc, "drivecraft:join?server=https%3A%2F%2Fexample.com&room=1");
    assert_ne!(code, 0);
    assert!(err.contains("Update DriveCraft"), "{err}");
    assert!(fake.requests().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn open_link_renamed_on_server_reveals() {
    let fake = FakeShareCraft::start().await;
    let id = fake.put("a.exe", b"MZ");
    let pc = Pc::signed_in_to(&fake);
    let server = fake.server.uri();
    let folder = pc.folder("sync");
    let (code, out, err) = pc.run(&["connect", &server, "--library", "Main/Documents", "--folder", folder.to_str().unwrap()]);
    assert_eq!(code, 0, "{out}\n{err}");
    let (code, out, err) = pc.run(&["sync", "--no-seed"]);
    assert_eq!(code, 0, "{out}\n{err}");
    assert!(folder.join("a.exe").is_file());
    // Renamed on the server; the synced copy on this PC is still a.exe.
    fake.rename("a.exe", "a.txt");
    let (code, out, err, path) = open_it(&pc, &open_link_arg(server.trim_end_matches('/'), LIBRARY, &id, "a.txt"));
    assert_eq!(code, 0, "{out}\n{err}");
    assert!(path.unwrap().ends_with("a.exe"));
    assert!(out.contains("launch: reveal"), "{out}");
}

#[tokio::test(flavor = "multi_thread")]
async fn open_then_connect() {
    let fake = FakeShareCraft::start().await;
    let id = fake.put("q.txt", b"quarterly");
    let pc = Pc::signed_in_to(&fake);
    let server = fake.server.uri();
    let link = open_link_arg(server.trim_end_matches('/'), LIBRARY, &id, "q.txt");
    let (code, out, err, opened) = open_it(&pc, &link);
    assert_eq!(code, 0, "{out}\n{err}");
    let opened = opened.unwrap();

    // Unsent changes in an opened file: connect refuses, in plain words, and changes nothing.
    std::fs::write(&opened, "my edit, longer than before").unwrap();
    let folder = pc.folder("sync");
    let args = ["connect", server.as_str(), "--library", "Main/Documents", "--folder", folder.to_str().unwrap()];
    let (code, _, err) = pc.run(&args);
    assert_eq!(code, 2);
    assert!(err.contains("not been sent") || err.contains("unsent"), "{err}");
    assert_eq!(pc.catalog().connections().unwrap().len(), 1);

    // Sent (by opening again), then connect works and the opened-only one is gone.
    let (code, out, err, _) = open_it(&pc, &link);
    assert_eq!(code, 0, "{out}\n{err}");
    let (code, out, err) = pc.run(&args);
    assert_eq!(code, 0, "{out}\n{err}");
    let all = pc.catalog().connections().unwrap();
    assert_eq!(all.len(), 1);
    assert!(!all[0].opened_only);
    assert!(opened.is_file(), "the opened file is left on disk");
    assert!(out.contains("no longer kept in step"), "{out}");
    assert!(out.contains(opened_root(&pc).to_str().unwrap()), "names the folder of the old copies: {out}");

    // Later links use the synced copy.
    let (code, out, err, path) = open_it(&pc, &link);
    assert_eq!(code, 0, "{out}\n{err}");
    assert!(path.unwrap().starts_with(&folder));
}

#[tokio::test(flavor = "multi_thread")]
async fn open_link_matches_library_id_ignoring_case() {
    let fake = FakeShareCraft::start().await;
    let id = fake.put("q.txt", b"quarterly");
    let pc = Pc::signed_in_to(&fake);
    let server = fake.server.uri();
    let folder = pc.folder("sync");
    let (code, out, err) = pc.run(&["connect", &server, "--library", "Main/Documents", "--folder", folder.to_str().unwrap()]);
    assert_eq!(code, 0, "{out}\n{err}");
    let (code, out, err) = pc.run(&["sync", "--no-seed"]);
    assert_eq!(code, 0, "{out}\n{err}");
    let upper = "AAAAAAAA-AAAA-4AAA-8AAA-AAAAAAAAAAA1";
    let db = rusqlite::Connection::open(pc.home.path().join("catalog.db")).unwrap();
    db.execute("UPDATE connections SET drive_id = ?", [upper]).unwrap();
    drop(db);

    let (code, out, err, path) = open_it(&pc, &open_link_arg(server.trim_end_matches('/'), &upper.to_lowercase(), &id, "q.txt"));
    assert_eq!(code, 0, "{out}\n{err}");
    assert!(path.unwrap().starts_with(&folder));
    assert_eq!(pc.catalog().connections().unwrap().len(), 1);
    assert!(!opened_root(&pc).exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn open_link_server_variant_matches_sign_in() {
    let fake = FakeShareCraft::start().await;
    let id = fake.put("q.txt", b"x");
    let pc = Pc::signed_in_to(&fake);
    // A trailing slash and an upper-case scheme still name the signed-in server.
    let server = format!("{}/", fake.server.uri().replacen("http://", "HTTP://", 1));
    let (code, out, err, path) = open_it(&pc, &open_link_arg(&server, LIBRARY, &id, "q.txt"));
    assert_eq!(code, 0, "{out}\n{err}");
    assert!(path.unwrap().is_file());
}

#[tokio::test(flavor = "multi_thread")]
async fn open_link_waits_for_a_running_sync() {
    let fake = FakeShareCraft::start().await;
    let id = fake.put("q.txt", b"x");
    let pc = Pc::signed_in_to(&fake);
    let held = std::fs::File::create(pc.home.path().join("sync.lock")).unwrap();
    held.try_lock().unwrap();
    let (code, _, err, _) = open_it(&pc, &open_link_arg(fake.server.uri().trim_end_matches('/'), LIBRARY, &id, "q.txt"));
    assert_ne!(code, 0);
    assert!(err.contains("try opening the file again in a moment") || err.contains("in a moment"), "{err}");
    assert!(pc.catalog().connections().unwrap().is_empty());
}
#[tokio::test(flavor = "multi_thread")]
async fn connect_waits_for_a_running_sync() {
    let fake = FakeShareCraft::start().await;
    let pc = Pc::signed_in_to(&fake);
    let held = std::fs::File::create(pc.home.path().join("sync.lock")).unwrap();
    held.try_lock().unwrap();
    let server = fake.server.uri();
    let folder = pc.folder("sync");
    let args = ["connect", server.as_str(), "--library", "Main/Documents", "--folder", folder.to_str().unwrap()];
    let (code, _, err) = pc.run(&args);
    assert_eq!(code, 2);
    assert!(err.contains("in a moment"), "{err}");
    assert!(pc.catalog().connections().unwrap().is_empty());
    drop(held);
    let (code, out, err) = pc.run(&args);
    assert_eq!(code, 0, "{out}\n{err}");
}

// ---- tidying and listing opened files -------------------------------------------

const DAY: i64 = 86_400;

fn opened_at_days_ago(pc: &Pc, days: i64) {
    let db = rusqlite::Connection::open(pc.home.path().join("catalog.db")).unwrap();
    let then = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64 - days * DAY;
    db.execute("UPDATE opened_files SET opened_at = ?", [then]).unwrap();
}

/// Makes a synchronized file look last changed `days` ago, as the catalog also records it.
fn file_changed_days_ago(pc: &Pc, path: &Path, days: i64) {
    let t = std::time::SystemTime::now() - std::time::Duration::from_secs((days * DAY) as u64);
    std::fs::File::options().write(true).open(path).unwrap().set_modified(t).unwrap();
    let ns = std::fs::metadata(path).unwrap().modified().unwrap().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() as i64;
    let db = rusqlite::Connection::open(pc.home.path().join("catalog.db")).unwrap();
    db.execute("UPDATE local_items SET mtime_ns = ? WHERE kind = 'file'", [ns]).unwrap();
}

fn open_one(fake: &FakeShareCraft, pc: &Pc, path: &str, content: &[u8]) -> PathBuf {
    let id = fake.put(path, content);
    let name = path.rsplit('/').next().unwrap();
    let (code, out, err, p) = open_it(pc, &open_link_arg(fake.server.uri().trim_end_matches('/'), LIBRARY, &id, name));
    assert_eq!(code, 0, "{out}\n{err}");
    p.unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn tidy_removes_after_30_days() {
    let fake = FakeShareCraft::start().await;
    let pc = Pc::signed_in_to(&fake);
    let path = open_one(&fake, &pc, "docs/deep/q.txt", b"quarterly");
    opened_at_days_ago(&pc, 31);
    file_changed_days_ago(&pc, &path, 31);

    let (code, out, err) = pc.run(&["sync", "--no-seed"]);
    assert_eq!(code, 0, "{out}\n{err}");
    assert!(!path.exists(), "the old opened file is tidied away");
    assert!(!path.parent().unwrap().exists(), "its now-empty folder goes too");
    assert!(opened_root(&pc).exists(), "the root itself stays");
    assert!(fake.exists("docs/deep/q.txt"), "the server is untouched");
    let conn = &pc.catalog().connections().unwrap()[0];
    assert!(pc.catalog().opened_files(conn.id).unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn tidy_keeps_recent() {
    let fake = FakeShareCraft::start().await;
    let pc = Pc::signed_in_to(&fake);
    let path = open_one(&fake, &pc, "q.txt", b"quarterly");
    opened_at_days_ago(&pc, 29);
    file_changed_days_ago(&pc, &path, 29);
    let (code, out, err) = pc.run(&["sync", "--no-seed"]);
    assert_eq!(code, 0, "{out}\n{err}");
    assert!(path.is_file());
    let conn = &pc.catalog().connections().unwrap()[0];
    assert_eq!(pc.catalog().opened_files(conn.id).unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn tidy_keeps_unsent() {
    let fake = FakeShareCraft::start().await;
    let pc = Pc::signed_in_to(&fake);
    let path = open_one(&fake, &pc, "q.txt", b"quarterly");
    // An edit that is not sent: the library lost the file, so the copy here is the only one.
    std::fs::write(&path, "an edit that is longer than the original").unwrap();
    fake.remove("q.txt");
    opened_at_days_ago(&pc, 31);
    let (code, out, err) = pc.run(&["sync", "--no-seed"]);
    assert_eq!(code, 0, "{out}\n{err}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "an edit that is longer than the original");
    let conn = &pc.catalog().connections().unwrap()[0];
    let kept = pc.catalog().opened_files(conn.id).unwrap();
    assert_eq!(kept.len(), 1);
    assert!(kept[0].unsent);
}
#[tokio::test(flavor = "multi_thread")]
async fn disconnect_opened_only_refused_while_unsent() {
    let fake = FakeShareCraft::start().await;
    let pc = Pc::signed_in_to(&fake);
    let path = open_one(&fake, &pc, "q.txt", b"quarterly");
    std::fs::write(&path, "an edit that is longer than the original").unwrap();
    let name = pc.catalog().connections().unwrap()[0].name.clone();
    let (code, _, err) = pc.run(&["disconnect", &name]);
    assert_ne!(code, 0);
    assert!(err.contains("not been sent") || err.contains("unsent"), "{err}");
    assert_eq!(pc.catalog().connections().unwrap().len(), 1);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "an edit that is longer than the original");
}

#[tokio::test(flavor = "multi_thread")]
async fn disconnect_opened_only_leaves_files_when_sent() {
    let fake = FakeShareCraft::start().await;
    let pc = Pc::signed_in_to(&fake);
    let path = open_one(&fake, &pc, "q.txt", b"quarterly");
    let name = pc.catalog().connections().unwrap()[0].name.clone();
    let (code, out, err) = pc.run(&["disconnect", &name]);
    assert_eq!(code, 0, "{out}\n{err}");
    assert!(pc.catalog().connections().unwrap().is_empty());
    assert!(path.is_file(), "the file stays on disk");
    assert!(fake.exists("q.txt"), "the server is untouched");
}

#[tokio::test(flavor = "multi_thread")]
async fn mode_change_refused_for_opened_only() {
    let fake = FakeShareCraft::start().await;
    let pc = Pc::signed_in_to(&fake);
    open_one(&fake, &pc, "q.txt", b"quarterly");
    let c = pc.catalog().connections().unwrap()[0].clone();
    for m in ["sync", "archive", "ingest"] {
        let (code, _, err) = pc.run(&["mode", &c.name, m]);
        assert_ne!(code, 0, "{m}");
        assert!(err.contains("opened"), "{m}: {err}");
    }
    assert_eq!(pc.catalog().connection(&c.name).unwrap().unwrap().mode, c.mode);
}

#[tokio::test(flavor = "multi_thread")]
async fn remove_refused_while_unsent() {
    let fake = FakeShareCraft::start().await;
    let pc = Pc::signed_in_to(&fake);
    let path = open_one(&fake, &pc, "q.txt", b"quarterly");
    std::fs::write(&path, "an edit that is longer than the original").unwrap();
    let (code, _, err) = pc.run(&["opened", "--remove", path.to_str().unwrap()]);
    assert_ne!(code, 0);
    assert!(err.contains("unsent"), "{err}");
    assert!(path.is_file());
    let conn = &pc.catalog().connections().unwrap()[0];
    assert_eq!(pc.catalog().opened_files(conn.id).unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn remove_deletes_a_tracked_file_only() {
    let fake = FakeShareCraft::start().await;
    let pc = Pc::signed_in_to(&fake);
    let path = open_one(&fake, &pc, "docs/q.txt", b"quarterly");
    // Something that is not a tracked opened file is refused, wherever it is.
    let stray = pc.work.path().join("stray.txt");
    std::fs::write(&stray, "x").unwrap();
    let (code, _, err) = pc.run(&["opened", "--remove", stray.to_str().unwrap()]);
    assert_ne!(code, 0, "{err}");
    assert!(stray.is_file());
    let untracked = path.parent().unwrap().join("untracked.txt");
    std::fs::write(&untracked, "x").unwrap();
    let (code, _, _) = pc.run(&["opened", "--remove", untracked.to_str().unwrap()]);
    assert_ne!(code, 0);
    assert!(untracked.is_file());

    // The tracked one goes, with different capitals in the path (Windows).
    let arg = if cfg!(windows) { path.to_str().unwrap().to_uppercase() } else { path.to_str().unwrap().to_string() };
    let (code, out, err) = pc.run(&["opened", "--remove", &arg]);
    assert_eq!(code, 0, "{out}\n{err}");
    assert!(!path.exists());
    assert!(fake.exists("docs/q.txt"), "the server keeps it");
    let conn = &pc.catalog().connections().unwrap()[0];
    assert!(pc.catalog().opened_files(conn.id).unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn opened_lists_files() {
    let fake = FakeShareCraft::start().await;
    let pc = Pc::signed_in_to(&fake);
    let (code, out, _) = pc.run(&["opened"]);
    assert_eq!(code, 0);
    assert!(out.contains("No opened files"), "{out}");
    let a = open_one(&fake, &pc, "docs/a.txt", b"a");
    let b = open_one(&fake, &pc, "b.txt", b"b");
    std::fs::write(&b, "edited, and longer").unwrap();
    let (code, out, err) = pc.run(&["opened"]);
    assert_eq!(code, 0, "{out}\n{err}");
    let la = out.lines().find(|l| l.contains(a.to_str().unwrap())).unwrap_or_else(|| panic!("{out}"));
    let lb = out.lines().find(|l| l.contains(b.to_str().unwrap())).unwrap_or_else(|| panic!("{out}"));
    assert!(!la.contains("unsent") && lb.contains("unsent"), "{out}");
}

#[tokio::test(flavor = "multi_thread")]
async fn open_link_waits_for_the_sync_to_finish() {
    let fake = FakeShareCraft::start().await;
    let id = fake.put("q.txt", b"x");
    let pc = Pc::signed_in_to(&fake);
    let held = std::fs::File::create(pc.home.path().join("sync.lock")).unwrap();
    held.try_lock().unwrap();
    let link = open_link_arg(fake.server.uri().trim_end_matches('/'), LIBRARY, &id, "q.txt");
    let child = Command::new(env!("CARGO_BIN_EXE_drivecraft"))
        .args(["open-link", &link, "--no-launch"])
        .current_dir(pc.work.path())
        .env("DRIVECRAFT_HOME", pc.home.path())
        .env("DRIVECRAFT_LOCK_WAIT_MS", "20000")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1200));
    drop(held);
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
}
#[tokio::test(flavor = "multi_thread")]
async fn tidy_keeps_resaved() {
    let fake = FakeShareCraft::start().await;
    let pc = Pc::signed_in_to(&fake);
    let path = open_one(&fake, &pc, "q.txt", b"quarterly");
    // Opened a long time ago, but saved (and sent) two days ago: still in use.
    std::fs::write(&path, "saved again, longer than before").unwrap();
    let (code, out, err) = pc.run(&["sync", "--no-seed"]);
    assert_eq!(code, 0, "{out}\n{err}");
    file_changed_days_ago(&pc, &path, 2);
    opened_at_days_ago(&pc, 31);
    let (code, out, err) = pc.run(&["sync", "--no-seed"]);
    assert_eq!(code, 0, "{out}\n{err}");
    assert!(path.is_file(), "recently saved files stay");
    let conn = &pc.catalog().connections().unwrap()[0];
    let kept = pc.catalog().opened_files(conn.id).unwrap();
    assert_eq!(kept.len(), 1);
    assert!(!kept[0].unsent, "{kept:?}");
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn tidy_skips_a_file_it_cannot_delete() {
    use std::os::windows::fs::OpenOptionsExt;
    let fake = FakeShareCraft::start().await;
    let pc = Pc::signed_in_to(&fake);
    let stuck = open_one(&fake, &pc, "a.txt", b"stuck");
    let other = open_one(&fake, &pc, "b.txt", b"other");
    opened_at_days_ago(&pc, 31);
    file_changed_days_ago(&pc, &stuck, 31);
    file_changed_days_ago(&pc, &other, 31);
    // An app has the file open for reading and lets nobody delete it (share read only).
    let _held = std::fs::OpenOptions::new().read(true).share_mode(1).open(&stuck).unwrap();
    // The file can be read, so the sync is fine; only deleting it fails, and tidying goes on.
    let (code, out, err) = pc.run(&["sync", "--no-seed"]);
    assert_eq!(code, 0, "{out}\n{err}");
    let said = format!("{out}\n{err}");
    assert!(said.contains("could not tidy") && said.contains("a.txt"), "{said}");
    assert!(stuck.exists(), "the file in use stays");
    assert!(!other.exists(), "the others are still tidied");
    let conn = &pc.catalog().connections().unwrap()[0];
    let kept = pc.catalog().opened_files(conn.id).unwrap();
    assert_eq!(kept.len(), 1, "the stuck file is still tracked");
    assert!(kept[0].rel_path.ends_with("a.txt"));
}
#[tokio::test(flavor = "multi_thread")]
async fn logout_removes_key_on_server() {
    let fake = FakeShareCraft::start().await;
    fake.set_sync(false); // removing a key works while sync is off
    let pc = Pc::signed_in_to(&fake);
    let server = fake.server.uri();

    let (code, out, err) = pc.run(&["logout", &server]);
    assert_eq!(code, 0, "{out}\n{err}");
    assert_eq!(fake.count_requests("DELETE /api/sync/v1/keys/current"), 1, "{:?}", fake.requests());
    assert!(!out.contains("Computers page"), "{out}");
    assert!(!out.contains(KEY) && !err.contains(KEY));
    let store = pc.home.path().join("sharecraft-signins.bin");
    assert!(drivecraft::sharecraft_auth::load(&store).unwrap().is_empty(), "forgotten here too");
    // The server now refuses the key.
    let r = drivecraft::sharecraft::ShareCraftRemote::new(fake.url(), KEY.to_string());
    assert!(r.libraries().await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn logout_offline_still_forgets() {
    let pc = Pc { home: tempfile::tempdir().unwrap(), work: tempfile::tempdir().unwrap() };
    let store = pc.home.path().join("sharecraft-signins.bin");
    save(
        &store,
        &ShareCraftSignIn {
            server: url::Url::parse("http://127.0.0.1:9/").unwrap(),
            key: KEY.to_string(),
            key_id: "key-1".into(),
            person: Identity { user_id: "u1".into(), name: "Tester".into(), groups: None },
        },
    )
    .unwrap();
    let (code, out, err) = pc.run(&["logout", "http://127.0.0.1:9"]);
    assert_eq!(code, 0, "{out}\n{err}");
    assert!(out.contains("Computers page"), "{out}");
    assert!(!out.contains(KEY) && !err.contains(KEY));
    assert!(drivecraft::sharecraft_auth::load(&store).unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn logout_forgets_whatever_the_server_answers() {
    // Already gone (401): success, no warning.
    let fake = FakeShareCraft::start().await;
    fake.revoke_key();
    let pc = Pc::signed_in_to(&fake);
    let (code, out, _) = pc.run(&["logout", &fake.server.uri()]);
    assert_eq!(code, 0);
    assert!(!out.contains("Computers page"), "{out}");
    assert!(drivecraft::sharecraft_auth::load(&pc.home.path().join("sharecraft-signins.bin")).unwrap().is_empty());

    // A server error: forgotten, with the warning, and no second try.
    let fake = FakeShareCraft::start().await;
    fake.fault("keys/current", 0, 5, 500, json!({"error": "boom"}));
    let pc = Pc::signed_in_to(&fake);
    let (code, out, err) = pc.run(&["logout", &fake.server.uri()]);
    assert_eq!(code, 0, "{out}\n{err}");
    assert!(out.contains("Computers page") && !out.contains(KEY) && !err.contains(KEY), "{out}");
    assert_eq!(fake.count_requests("DELETE /api/sync/v1/keys/current"), 1);
    assert!(drivecraft::sharecraft_auth::load(&pc.home.path().join("sharecraft-signins.bin")).unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn logout_of_everything_removes_keys_too() {
    let fake = FakeShareCraft::start().await;
    let pc = Pc::signed_in_to(&fake);
    let (code, out, err) = pc.run(&["logout"]);
    assert_eq!(code, 0, "{out}\n{err}");
    assert_eq!(fake.count_requests("DELETE /api/sync/v1/keys/current"), 1, "{:?}", fake.requests());
    assert!(!pc.home.path().join("sharecraft-signins.bin").exists());
}

impl Pc {
    fn run_env(&self, args: &[&str], env: &[(&str, &str)]) -> (i32, String, String) {
        let out = Command::new(env!("CARGO_BIN_EXE_drivecraft"))
            .args(args)
            .current_dir(self.work.path())
            .env("DRIVECRAFT_HOME", self.home.path())
            .envs(env.iter().copied())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).to_string(),
            String::from_utf8_lossy(&out.stderr).to_string(),
        )
    }
}

fn sign_in_for(server: url::Url) -> ShareCraftSignIn {
    ShareCraftSignIn {
        server,
        key: KEY.to_string(),
        key_id: "key-1".into(),
        person: Identity { user_id: "u1".into(), name: "Tester".into(), groups: None },
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn logout_slow_server_still_forgets() {
    let fake = FakeShareCraft::start().await;
    fake.delay_key_removal(std::time::Duration::from_secs(4));
    let pc = Pc::signed_in_to(&fake);
    let t = std::time::Instant::now();
    let (code, out, err) = pc.run_env(&["logout", &fake.server.uri()], &[("DRIVECRAFT_KEY_REMOVE_TIMEOUT_MS", "300")]);
    assert_eq!(code, 0, "{out}\n{err}");
    assert!(t.elapsed() < std::time::Duration::from_secs(3), "{:?}", t.elapsed());
    assert!(out.contains("Computers page") && !out.contains(KEY) && !err.contains(KEY), "{out}");
    assert!(drivecraft::sharecraft_auth::load(&pc.home.path().join("sharecraft-signins.bin")).unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn logout_with_corrupt_signins_file() {
    let fake = FakeShareCraft::start().await;
    let pc = Pc::signed_in_to(&fake);
    let store = pc.home.path().join("sharecraft-signins.bin");
    std::fs::write(&store, b"this is not a sign-in file").unwrap();
    let (code, out, err) = pc.run(&["logout", &fake.server.uri()]);
    assert_eq!(code, 0, "{out}\n{err}");
    assert!(!store.exists(), "the unreadable file is removed");
    assert!(out.contains("all ShareCraft sign-ins on this computer were cleared"), "{out}");
}

#[tokio::test(flavor = "multi_thread")]
async fn logout_of_everything_with_one_server_failing() {
    let good = FakeShareCraft::start().await;
    let bad = FakeShareCraft::start().await;
    bad.fault("keys/current", 0, 5, 500, json!({"error": "boom"}));
    let pc = Pc { home: tempfile::tempdir().unwrap(), work: tempfile::tempdir().unwrap() };
    let store = pc.home.path().join("sharecraft-signins.bin");
    save(&store, &sign_in_for(good.url())).unwrap();
    save(&store, &sign_in_for(bad.url())).unwrap();
    let (code, out, err) = pc.run(&["logout"]);
    assert_eq!(code, 0, "{out}\n{err}");
    assert_eq!(good.count_requests("DELETE /api/sync/v1/keys/current"), 1);
    assert_eq!(bad.count_requests("DELETE /api/sync/v1/keys/current"), 1);
    assert_eq!(out.matches("Computers page").count(), 1, "one warning: {out}");
    assert!(!out.contains(KEY) && !err.contains(KEY));
    assert!(!store.exists());
}
