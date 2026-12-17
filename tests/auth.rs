//! Sign-in against a local stand-in for the Microsoft sign-in service.

mod common;

use common::sharecraft_standin::{FakeShareCraft, KEY};
use drivecraft::auth::{scopes_read_only, AppConfig, Authenticator, TokenSource};
use serde_json::json;
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn app() -> AppConfig {
    AppConfig {
        client_id: "client-123".into(),
        tenant: "organizations".into(),
        address: None,
    }
}

#[tokio::test]
async fn code_sign_in_is_saved_and_renewed() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/devicecode"))
        .and(body_string_contains("client_id=client-123"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "device_code": "DEV", "user_code": "ABCD-1234",
            "verification_uri": "https://example.test/device", "expires_in": 60, "interval": 1
        })))
        .mount(&server)
        .await;
    // Not approved yet, then approved, then a renewal.
    Mock::given(method("POST"))
        .and(path("/token"))
        .and(body_string_contains("device_code=DEV"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({ "error": "authorization_pending" })))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .and(body_string_contains("device_code=DEV"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": "ACCESS-1", "refresh_token": "REFRESH-1", "expires_in": 3600,
            "scope": "Files.Read.All Sites.Read.All User.Read"
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .and(body_string_contains("grant_type=refresh_token"))
        .and(body_string_contains("refresh_token=REFRESH-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "access_token": "ACCESS-2", "expires_in": 3600 })))
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("signin.bin");
    let auth = Authenticator::new(app(), store.clone()).unwrap().with_authority(server.uri());
    let said = std::sync::Mutex::new(Vec::new());
    let tokens = auth
        .login_device_code(&scopes_read_only(), |s| said.lock().unwrap().push(s.to_string()))
        .await
        .unwrap();
    assert!(said.lock().unwrap()[0].contains("ABCD-1234"));
    assert!(!tokens.can_write(), "a read-only sign-in is recognised as such");
    assert_eq!(auth.token(false).await.unwrap(), "ACCESS-1");

    // A new process picks the sign-in up from disk, and can renew it.
    let again = Authenticator::new(app(), store).unwrap().with_authority(server.uri());
    assert_eq!(again.token(false).await.unwrap(), "ACCESS-1");
    assert_eq!(again.token(true).await.unwrap(), "ACCESS-2");
    let kept = again.current().await.unwrap();
    assert_eq!(kept.refresh_token.as_deref(), Some("REFRESH-1"), "kept when the server sends no new one");
    assert!(!kept.can_write());

    again.logout().unwrap();
    let gone = Authenticator::new(app(), dir.path().join("signin.bin")).unwrap();
    assert!(gone.token(false).await.is_err());
}

// ---- ShareCraft device sign-in ------------------------------------------------

use drivecraft::remote::Identity;
use drivecraft::sharecraft_auth::{forget, forget_all, load, save, sign_in, ShareCraftSignIn};

/// The browser, replaced by a function that opens the Allow page and follows the
/// redirect back to DriveCraft's loopback address. `before` may send other requests to
/// the loopback address first, as a stray page or another program could.
fn browser(before: Option<fn(&url::Url) -> Vec<String>>) -> impl Fn(&str) {
    move |address: &str| {
        let address = address.to_string();
        tokio::spawn(async move {
            let http = reqwest::Client::builder().no_proxy().build().unwrap();
            if let Some(strays) = before {
                let page = url::Url::parse(&address).unwrap();
                for stray in strays(&page) {
                    let _ = http.get(stray).send().await;
                }
            }
            let _ = http.get(address).send().await;
        });
    }
}

fn loopback_of(page: &url::Url) -> String {
    page.query_pairs().find(|(k, _)| k == "redirect").unwrap().1.to_string()
}

#[tokio::test]
async fn sign_in_round_trip() {
    let sc = FakeShareCraft::start().await;
    let got = sign_in(&sc.url(), "OFFICE-PC", browser(None)).await.unwrap();
    assert_eq!(got.key, KEY);
    assert_eq!(got.key_id, "key-1");
    assert_eq!(got.person.user_id, "u1");
    assert_eq!(got.person.name, "Tester");
    assert_eq!(got.server.as_str().trim_end_matches('/'), sc.url().as_str().trim_end_matches('/'));
    assert_eq!(sc.devices(), vec!["OFFICE-PC".to_string()]);
    // The key works against the server.
    let libs = drivecraft::sharecraft::ShareCraftRemote::new(got.server.clone(), got.key.clone()).libraries().await.unwrap();
    assert_eq!(libs.len(), 2);
}

#[tokio::test]
async fn wrong_state_ignored() {
    let sc = FakeShareCraft::start().await;
    let strays: fn(&url::Url) -> Vec<String> = |page| {
        let back = loopback_of(page);
        vec![
            format!("{back}?code=EVIL&state=not-mine"),
            format!("{back}?error=cancelled&state=not-mine"),
            format!("{back}favicon.ico"),
        ]
    };
    let got = sign_in(&sc.url(), "OFFICE-PC", browser(Some(strays))).await.unwrap();
    assert_eq!(got.key, KEY, "the real response still signs in after the strays");
}

#[tokio::test]
async fn sign_in_cancelled() {
    let sc = FakeShareCraft::start().await;
    sc.deny_next();
    let err = sign_in(&sc.url(), "OFFICE-PC", browser(None)).await.unwrap_err();
    assert_eq!(err.to_string(), "Signing in was cancelled.");
}

#[tokio::test]
async fn sync_off_message() {
    let sc = FakeShareCraft::start().await;
    sc.set_sync(false);
    let opened = std::sync::atomic::AtomicBool::new(false);
    let err = sign_in(&sc.url(), "OFFICE-PC", |_| opened.store(true, std::sync::atomic::Ordering::SeqCst)).await.unwrap_err();
    assert_eq!(err.to_string(), "Desktop sync is switched off on this ShareCraft server.");
    assert!(!opened.load(std::sync::atomic::Ordering::SeqCst), "no browser is opened for a server that has sync off");
}

#[test]
fn save_load_forget() {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("sharecraft-signins.bin");
    assert!(load(&store).unwrap().is_empty());
    let one = |host: &str, key: &str| ShareCraftSignIn {
        server: url::Url::parse(host).unwrap(),
        key: key.into(),
        key_id: format!("id-{key}"),
        person: Identity { user_id: "u1".into(), name: "Tester".into(), groups: Some(vec!["g1".into()]) },
    };
    save(&store, &one("https://a.example/", "scd_KEY-ONE")).unwrap();
    save(&store, &one("https://b.example/", "scd_KEY-TWO")).unwrap();
    // Signing in again to the same server replaces its entry.
    save(&store, &one("https://a.example", "scd_KEY-THREE")).unwrap();
    let all = load(&store).unwrap();
    assert_eq!(all.len(), 2);
    let a = all.iter().find(|s| s.server.host_str() == Some("a.example")).unwrap();
    assert_eq!(a.key, "scd_KEY-THREE");
    assert_eq!(a.person.groups, Some(vec!["g1".to_string()]));
    if cfg!(windows) {
        let raw = std::fs::read(&store).unwrap();
        assert!(!raw.windows(7).any(|w| w == b"scd_KEY"), "the key is not stored as plain text");
    }
    forget(&store, &url::Url::parse("https://a.example/").unwrap()).unwrap();
    let left = load(&store).unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].key, "scd_KEY-TWO");
    forget(&store, &url::Url::parse("https://nowhere.example/").unwrap()).unwrap();
    assert_eq!(load(&store).unwrap().len(), 1);
}

#[tokio::test]
async fn idle_stray_connection_does_not_block_sign_in() {
    let sc = FakeShareCraft::start().await;
    let idle = std::sync::Mutex::new(Vec::new());
    let open = |address: &str| {
        let page = url::Url::parse(address).unwrap();
        let back = url::Url::parse(&loopback_of(&page)).unwrap();
        // A speculative connection that never sends a request, opened first.
        let stray = std::net::TcpStream::connect(("127.0.0.1", back.port().unwrap())).unwrap();
        idle.lock().unwrap().push(stray);
        browser(None)(address);
    };
    let got = tokio::time::timeout(std::time::Duration::from_secs(3), sign_in(&sc.url(), "OFFICE-PC", open))
        .await
        .expect("sign-in finished promptly")
        .unwrap();
    assert_eq!(got.key, KEY);
}

#[test]
fn debug_output_hides_the_key() {
    let s = ShareCraftSignIn {
        server: url::Url::parse("https://a.example/").unwrap(),
        key: "scd_SECRET-KEY".into(),
        key_id: "id".into(),
        person: Identity::default(),
    };
    let shown = format!("{s:?}");
    assert!(!shown.contains("SECRET-KEY"), "{shown}");
}

#[test]
fn full_logout_removes_the_file_even_when_unreadable() {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("sharecraft-signins.bin");
    forget_all(&store).unwrap();
    std::fs::write(&store, b"not a valid sign-in file").unwrap();
    assert!(load(&store).is_err());
    forget_all(&store).unwrap();
    assert!(!store.exists());
    assert!(load(&store).unwrap().is_empty());
}