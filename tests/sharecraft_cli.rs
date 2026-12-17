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
