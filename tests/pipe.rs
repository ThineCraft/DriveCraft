//! The local pipe that hands desktop GridCraft a room pass (protocol, holds and, on
//! Windows, the named pipe itself). The ShareCraft server is the wiremock stand-in.

mod common;

/// The Windows pipe server belongs to the desktop app; it is compiled here as well so
/// that it can be tried without starting the app.
#[cfg(windows)]
#[path = "../app/src/pipe_server.rs"]
mod pipe_server;

use common::sharecraft_standin::{FakeShareCraft, KEY, LIBRARY};
use drivecraft::apptable::CraftApp;
use drivecraft::catalog::{Catalog, Mode};
use drivecraft::engine::{Engine, Options};
use drivecraft::home::Home;
use drivecraft::opener::launch_args;
use drivecraft::pipe::{self, Holds, Session};
use drivecraft::remote::HashKind;
use drivecraft::sharecraft::ShareCraftRemote;
use drivecraft::sharecraft_auth::{ShareCraftSignIn, save};
use serde_json::{Value, json};
use std::ffi::OsString;
use std::path::Path;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const PASS: &str = "rp_secret_room_pass_0123456789";

struct Pc {
    _dir: tempfile::TempDir,
    home: Home,
    conn_id: i64,
    item: String,
    address: String,
}

/// A computer signed in to the stand-in, with `a.xlsx` synchronized.
async fn pc(fake: &FakeShareCraft) -> Pc {
    let item = fake.put("a.xlsx", b"sheet one");
    let dir = tempfile::tempdir().unwrap();
    let home = Home { dir: dir.path().join("home") };
    std::fs::create_dir_all(&home.dir).unwrap();
    save(
        &home.sharecraft_store(),
        &ShareCraftSignIn {
            server: fake.url(),
            key: KEY.to_string(),
            key_id: "key-1".into(),
            person: drivecraft::remote::Identity { user_id: "u1".into(), name: "Tester".into(), groups: None },
        },
    )
    .unwrap();
    let server = fake.url().as_str().trim_end_matches('/').to_string();
    let cat = home.catalog().unwrap();
    let conn = cat
        .add_connection(
            "lib",
            LIBRARY,
            &server,
            &dir.path().join("local"),
            Mode::Sync,
            drivecraft::site::Service::ShareCraft,
            HashKind::Sha256,
        )
        .unwrap();
    run(fake, &cat, None).await;
    let address = format!("{server}/{LIBRARY}/{item}");
    Pc { _dir: dir, home, conn_id: conn.id, item, address }
}

async fn run(fake: &FakeShareCraft, cat: &Catalog, holds: Option<&Holds>) {
    let conn = cat.connection("lib").unwrap().unwrap();
    let remote = ShareCraftRemote::new(fake.url(), KEY.to_string());
    let mut engine = Engine::new(cat, &remote, conn, Options::default());
    if let Some(h) = holds {
        engine = engine.with_holds(h.clone());
    }
    engine.run().await.unwrap();
}

fn answer_with_pass(fake: &FakeShareCraft) {
    fake.fault(
        "room-pass",
        0,
        100,
        200,
        json!({"pass": PASS, "room_url": "wss://x/ws/docs/1", "base_url": "https://x/api/docs/1/live-base",
               "checkpoint_url": "https://x/api/docs/1/live-checkpoint", "expires_at": "2026-12-21T12:05:00Z", "can_edit": true}),
    );
}

fn request(address: &str) -> Vec<u8> {
    serde_json::to_vec(&json!({"room_pass": {"address": address}})).unwrap()
}

async fn ask(session: &mut Session, home: &Home, address: &str) -> Value {
    serde_json::from_str(&session.answer(home, &request(address)).await).unwrap()
}

#[test]
fn launch_args_add_sharecraft_address_for_gridcraft_only() {
    let p = Path::new("C:\\x\\a.xlsx");
    let os = |v: &[&str]| v.iter().map(OsString::from).collect::<Vec<_>>();
    let address = Some("https://s.example/lib/item");
    assert_eq!(
        launch_args(CraftApp::GridCraft, p, false, address),
        os(&["--sharecraft", "https://s.example/lib/item", "--", "C:\\x\\a.xlsx"])
    );
    assert_eq!(
        launch_args(CraftApp::GridCraft, p, true, address),
        os(&["--sharecraft", "https://s.example/lib/item", "--", "C:\\x\\a.xlsx"])
    );
    assert_eq!(launch_args(CraftApp::GridCraft, p, false, None), os(&["--", "C:\\x\\a.xlsx"]));
    assert_eq!(launch_args(CraftApp::WordCraft, p, false, address), os(&["--", "C:\\x\\a.xlsx"]));
    assert_eq!(launch_args(CraftApp::PdfCraft, p, false, address), os(&["--", "C:\\x\\a.xlsx"]));
    assert_eq!(launch_args(CraftApp::SolidCraft, p, true, address), os(&["--read-only", "--", "C:\\x\\a.xlsx"]));
}

#[tokio::test]
async fn room_pass_request_for_unknown_address_is_unknown_file() {
    let fake = FakeShareCraft::start().await;
    let pc = pc(&fake).await;
    answer_with_pass(&fake);
    let server = fake.url().as_str().trim_end_matches('/').to_string();
    let holds = Holds::default();
    let mut s = Session::new(holds.clone());
    for address in [
        format!("{server}/{LIBRARY}/00000000-0000-4000-8000-999999999999"),
        format!("{server}/another-library/{}", pc.item),
        format!("https://elsewhere.example/{LIBRARY}/{}", pc.item),
        format!("{server}/{LIBRARY}"),
        format!("{server}/x/{LIBRARY}/{}", pc.item),
        format!("{}?q=1", pc.address),
        "not an address".to_string(),
    ] {
        let a = ask(&mut s, &pc.home, &address).await;
        assert_eq!(a["error"]["reason"], "unknown_file", "{address}: {a}");
    }
    assert_eq!(fake.count_requests("room-pass"), 0, "nothing was asked of any server");
    assert!(!holds.is_held(pc.conn_id, &pc.item));
}

#[tokio::test]
async fn pass_is_handed_over_and_the_file_held_until_the_last_connection_closes() {
    let fake = FakeShareCraft::start().await;
    let pc = pc(&fake).await;
    answer_with_pass(&fake);
    let holds = Holds::default();
    let mut one = Session::new(holds.clone());
    let mut two = Session::new(holds.clone());
    let a = ask(&mut one, &pc.home, &pc.address).await;
    assert_eq!(a["ok"]["pass"], PASS, "{a}");
    assert_eq!(a["ok"]["can_edit"], true);
    assert_eq!(a["ok"]["room_url"], "wss://x/ws/docs/1");
    assert_eq!(a["ok"]["expires_at"], "2026-12-21T12:05:00Z");
    // A second request on the same connection renews the pass.
    assert_eq!(ask(&mut one, &pc.home, &pc.address).await["ok"]["pass"], PASS);
    ask(&mut two, &pc.home, &pc.address).await;
    assert!(holds.is_held(pc.conn_id, &pc.item));
    assert_eq!(one.close(), vec![pc.conn_id]);
    assert!(holds.is_held(pc.conn_id, &pc.item), "the other connection still holds it");
    two.close();
    assert!(!holds.is_held(pc.conn_id, &pc.item));
    assert_eq!(pc.home.catalog().unwrap().refresh_due(pc.conn_id).unwrap(), vec![pc.item.clone()], "kept even if DriveCraft stops");
}

#[tokio::test]
async fn not_live_from_server_is_passed_on() {
    let fake = FakeShareCraft::start().await;
    let pc = pc(&fake).await;
    fake.fault("room-pass", 0, 1, 409, json!({"error": "not_live"}));
    let holds = Holds::default();
    let mut s = Session::new(holds.clone());
    let a = ask(&mut s, &pc.home, &pc.address).await;
    assert_eq!(a["error"]["reason"], "not_live", "{a}");
    assert!(!holds.is_held(pc.conn_id, &pc.item), "a file that is not live is not held");
    assert!(pc.home.catalog().unwrap().refresh_due(pc.conn_id).unwrap().is_empty());
}

#[tokio::test]
async fn refusals_are_told_apart() {
    let fake = FakeShareCraft::start().await;
    let pc = pc(&fake).await;
    let mut s = Session::new(Holds::default());
    fake.fault("room-pass", 0, 1, 403, json!({"error": "forbidden"}));
    assert_eq!(ask(&mut s, &pc.home, &pc.address).await["error"]["reason"], "other");
    fake.revoke_key();
    assert_eq!(ask(&mut s, &pc.home, &pc.address).await["error"]["reason"], "not_signed_in");
    std::fs::remove_file(pc.home.sharecraft_store()).unwrap();
    assert_eq!(ask(&mut s, &pc.home, &pc.address).await["error"]["reason"], "not_signed_in");
    let bad: Value = serde_json::from_str(&s.answer(&pc.home, b"{\"other\":1}").await).unwrap();
    assert_eq!(bad["error"]["reason"], "other");
}

#[tokio::test]
async fn server_that_cannot_be_reached_is_offline() {
    let fake = FakeShareCraft::start().await;
    let pc = pc(&fake).await;
    // A library of a server nothing answers for: the port is free again once dropped.
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let server = format!("http://127.0.0.1:{port}");
    save(
        &pc.home.sharecraft_store(),
        &ShareCraftSignIn {
            server: url::Url::parse(&server).unwrap(),
            key: KEY.to_string(),
            key_id: "key-2".into(),
            person: drivecraft::remote::Identity { user_id: "u1".into(), name: "Tester".into(), groups: None },
        },
    )
    .unwrap();
    let cat = pc.home.catalog().unwrap();
    let conn = cat
        .add_connection(
            "gone",
            LIBRARY,
            &server,
            &pc.home.dir.join("gone"),
            Mode::Sync,
            drivecraft::site::Service::ShareCraft,
            HashKind::Sha256,
        )
        .unwrap();
    let row = cat.local_get(pc.conn_id, &pc.item).unwrap().unwrap();
    cat.local_upsert(conn.id, &row).unwrap();
    let mut s = Session::new(Holds::default());
    let a = ask(&mut s, &pc.home, &format!("{server}/{LIBRARY}/{}", pc.item)).await;
    assert_eq!(a["error"]["reason"], "offline", "{a}");
}
#[tokio::test]
async fn pass_is_never_logged() {
    let fake = FakeShareCraft::start().await;
    let pc = pc(&fake).await;
    answer_with_pass(&fake);
    let remote = ShareCraftRemote::new(fake.url(), KEY.to_string());
    let pass = remote.room_pass(LIBRARY, &pc.item).await.unwrap();
    assert!(!format!("{pass:?}").contains(PASS), "{pass:?}");
    // An answer that cannot be read must not quote the pass in its error.
    let broken = FakeShareCraft::start().await;
    broken.fault("room-pass", 0, 1, 200, json!({"pass": PASS, "can_edit": PASS}));
    let err = ShareCraftRemote::new(broken.url(), KEY.to_string()).room_pass(LIBRARY, "x").await.unwrap_err();
    assert!(!format!("{err} {err:?}").contains(PASS), "{err:?}");
    // Nothing DriveCraft writes while handing it over holds it.
    let mut s = Session::new(Holds::default());
    assert_eq!(ask(&mut s, &pc.home, &pc.address).await["ok"]["pass"], PASS);
    s.close();
    let mut seen = 0;
    for f in walkdir::WalkDir::new(&pc.home.dir).into_iter().filter_map(Result::ok).filter(|e| e.file_type().is_file()) {
        let bytes = std::fs::read(f.path()).unwrap();
        assert!(!bytes.windows(PASS.len()).any(|w| w == PASS.as_bytes()), "{}", f.path().display());
        seen += 1;
    }
    assert!(seen > 0);
}

#[tokio::test]
async fn a_connection_answers_line_by_line_and_refuses_over_64_kib() {
    let fake = FakeShareCraft::start().await;
    let pc = pc(&fake).await;
    answer_with_pass(&fake);
    let holds = Holds::default();
    let (client, server) = tokio::io::duplex(256 * 1024);
    let client_side = async {
        let mut client = BufReader::new(client);
        let mut line = request(&pc.address);
        line.push(b'\n');
        client.write_all(&line).await.unwrap();
        let mut reply = String::new();
        client.read_line(&mut reply).await.unwrap();
        assert!(reply.ends_with('\n') && reply.contains(PASS), "{reply}");
        assert!(holds.is_held(pc.conn_id, &pc.item), "held while the connection is open");
        client.write_all(&vec![b'x'; pipe::MAX_REQUEST + 1]).await.unwrap();
        let mut refusal = String::new();
        client.read_line(&mut refusal).await.unwrap();
        assert_eq!(serde_json::from_str::<Value>(&refusal).unwrap()["error"]["reason"], "other", "{refusal}");
        let mut end = String::new();
        assert_eq!(client.read_line(&mut end).await.unwrap(), 0, "and the connection is closed");
    };
    let (released, ()) = tokio::join!(pipe::serve(server, &pc.home, holds.clone()), client_side);
    assert_eq!(released, vec![pc.conn_id]);
    assert!(!holds.is_held(pc.conn_id, &pc.item));
}

#[test]
fn pipe_name_is_the_windows_users_own() {
    assert_eq!(pipe::pipe_name("Ann"), r"\\.\pipe\io.thinecraft.drivecraft.Ann");
}

#[cfg(windows)]
mod windows_pipe {
    use super::*;
    use std::os::windows::io::AsRawHandle;
    use std::sync::Arc;
    use tokio::net::windows::named_pipe::ClientOptions;

    /// The access list of an open pipe handle, as text.
    fn dacl_of(handle: std::os::windows::io::RawHandle) -> String {
        use windows::Win32::Foundation::{HANDLE, HLOCAL, LocalFree};
        use windows::Win32::Security::Authorization::*;
        use windows::Win32::Security::{DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR};
        use windows::core::PWSTR;
        // SAFETY: the handle is open; the descriptor and string are freed below.
        unsafe {
            let mut sd = PSECURITY_DESCRIPTOR::default();
            GetSecurityInfo(HANDLE(handle), SE_KERNEL_OBJECT, DACL_SECURITY_INFORMATION, None, None, None, None, Some(&mut sd))
                .ok()
                .unwrap();
            let mut text = PWSTR::null();
            ConvertSecurityDescriptorToStringSecurityDescriptorW(sd, SDDL_REVISION_1, DACL_SECURITY_INFORMATION, &mut text, None).unwrap();
            let out = text.to_string().unwrap();
            LocalFree(Some(HLOCAL(text.0.cast())));
            LocalFree(Some(HLOCAL(sd.0)));
            out
        }
    }

    #[tokio::test]
    async fn the_pipe_lets_only_the_current_user_in() {
        let fake = FakeShareCraft::start().await;
        let pc = pc(&fake).await;
        answer_with_pass(&fake);
        let holds = Holds::default();
        let name = pipe::pipe_name(&format!("test-{}", std::process::id()));
        let released = Arc::new(tokio::sync::Notify::new());
        let done = released.clone();
        let home = Arc::new(Home { dir: pc.home.dir.clone() });
        let server = tokio::spawn(pipe_server::serve(name.clone(), home, holds.clone(), move |_| done.notify_one()));
        let client = loop {
            match ClientOptions::new().open(&name) {
                Ok(c) => break c,
                Err(_) => tokio::time::sleep(std::time::Duration::from_millis(20)).await,
            }
        };
        let dacl = dacl_of(client.as_raw_handle());
        assert_eq!(dacl.matches('(').count(), 1, "one entry only: {dacl}");
        assert!(dacl.starts_with("D:P(A;;") && dacl.contains("S-1-"), "{dacl}");
        for everyone in [";;;WD)", ";;;AU)", ";;;BU)", ";;;AN)", "S-1-1-0"] {
            assert!(!dacl.contains(everyone), "{dacl}");
        }

        let mut client = BufReader::new(client);
        let mut line = request(&pc.address);
        line.push(b'\n');
        client.write_all(&line).await.unwrap();
        let mut reply = String::new();
        client.read_line(&mut reply).await.unwrap();
        assert!(reply.contains(PASS), "{reply}");
        assert!(holds.is_held(pc.conn_id, &pc.item));

        // A second client is served while the first is connected.
        let mut other = BufReader::new(ClientOptions::new().open(&name).unwrap());
        other.write_all(b"{}\n").await.unwrap();
        let mut reply = String::new();
        other.read_line(&mut reply).await.unwrap();
        assert!(reply.contains("\"other\""), "{reply}");

        // A second DriveCraft cannot take the same name.
        let home = Arc::new(Home { dir: pc.home.dir.clone() });
        assert!(pipe_server::serve(name.clone(), home, holds.clone(), |_| {}).await.is_err());

        drop(client);
        tokio::time::timeout(std::time::Duration::from_secs(10), released.notified()).await.expect("released");
        assert!(!holds.is_held(pc.conn_id, &pc.item));
        server.abort();
    }
}
