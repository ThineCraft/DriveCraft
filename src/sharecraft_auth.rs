//! Signing in to a ShareCraft server.
//!
//! DriveCraft asks the person to allow this computer in their browser. The server
//! answers by sending the browser back to a loopback address on this computer with a
//! one-time code; DriveCraft exchanges the code (with a PKCE verifier only it knows)
//! for a device key. The key is the only credential DriveCraft keeps for ShareCraft.
//! It is stored protected for the Windows user, exactly as the Microsoft sign-in is,
//! and is never written to the catalog or to logs.

use crate::remote::Identity;
use crate::sharecraft::ShareCraftRemote;
use anyhow::{anyhow, bail, Context, Result};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::Digest;
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// How long the person has to press Allow.
const WAIT: Duration = Duration::from_secs(600);

/// One computer's sign-in to one ShareCraft server.
#[derive(Clone)]
pub struct ShareCraftSignIn {
    pub server: url::Url,
    /// The device key. A secret: never print or log it.
    pub key: String,
    pub key_id: String,
    pub person: Identity,
}

impl std::fmt::Debug for ShareCraftSignIn {
    /// Never shows the key.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShareCraftSignIn")
            .field("server", &self.server.as_str())
            .field("key", &"<hidden>")
            .field("key_id", &self.key_id)
            .field("person", &self.person)
            .finish()
    }
}

fn random_token(bytes: usize) -> Result<String> {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).map_err(|e| anyhow!("no secure random numbers available: {e}"))?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(buf))
}

/// Signs in. `open_browser` is given the address of the Allow page; it opens it in the
/// system browser (tests follow it themselves).
pub async fn sign_in(server: &url::Url, device: &str, open_browser: impl Fn(&str)) -> Result<ShareCraftSignIn> {
    let info = ShareCraftRemote::server(server)
        .await
        .map_err(|e| anyhow!("could not reach a ShareCraft server at {server}: {e}"))?;
    if info.name != "ShareCraft" {
        bail!("{server} is not a ShareCraft server.");
    }
    if !info.versions.iter().any(|v| v == "v1") {
        bail!("This ShareCraft server is too new or too old for this DriveCraft.");
    }
    if !info.sync {
        bail!("Desktop sync is switched off on this ShareCraft server.");
    }

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.context("could not listen on this computer for the sign-in")?;
    let port = listener.local_addr()?.port();
    let verifier = random_token(32)?;
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sha2::Sha256::digest(verifier.as_bytes()));
    let state = random_token(16)?;

    let mut page = server.clone();
    page.set_query(None);
    page.set_fragment(None);
    page.set_path(&info.connect);
    page.query_pairs_mut()
        .append_pair("device", device)
        .append_pair("redirect", &format!("http://127.0.0.1:{port}/"))
        .append_pair("state", &state)
        .append_pair("challenge", &challenge);
    open_browser(page.as_str());

    let code = tokio::time::timeout(WAIT, wait_for_code(&listener, &state))
        .await
        .map_err(|_| anyhow!("Signing in timed out. Run the sign-in again."))??;
    drop(listener);

    let http = crate::net::client_builder_for(server).timeout(Duration::from_secs(60)).build()?;
    let resp = http
        .post(endpoint(server, "keys"))
        .json(&serde_json::json!({ "code": code, "verifier": verifier }))
        .send()
        .await
        .context("could not reach the ShareCraft server to finish signing in")?;
    let status = resp.status();
    if status.as_u16() == 400 {
        bail!("ShareCraft did not accept the sign-in code. Run the sign-in again.");
    }
    if !status.is_success() {
        bail!("ShareCraft refused the sign-in ({status}).");
    }
    let made: Value = resp.json().await.context("ShareCraft answered the sign-in in a form DriveCraft does not know")?;
    let key = made["key"].as_str().ok_or_else(|| anyhow!("ShareCraft sent no device key"))?.to_string();
    let key_id = made["id"].as_str().unwrap_or_default().to_string();

    let me = http
        .get(endpoint(server, "me"))
        .bearer_auth(&key)
        .send()
        .await
        .context("could not ask ShareCraft who signed in")?;
    if !me.status().is_success() {
        bail!("ShareCraft would not say who signed in ({}).", me.status());
    }
    let me: Value = me.json().await?;
    let groups = me["groups"]
        .as_array()
        .map(|g| g.iter().filter_map(|g| g["id"].as_str().map(String::from)).collect());
    Ok(ShareCraftSignIn {
        server: server.clone(),
        key,
        key_id,
        person: Identity {
            user_id: me["id"].as_str().unwrap_or_default().to_string(),
            name: me["name"].as_str().or(me["email"].as_str()).unwrap_or_default().to_string(),
            groups,
        },
    })
}

fn endpoint(server: &url::Url, last: &str) -> url::Url {
    let mut u = server.clone();
    u.set_query(None);
    u.set_fragment(None);
    if let Ok(mut s) = u.path_segments_mut() {
        s.pop_if_empty().extend(["api", "sync", "v1", last]);
    }
    u
}

/// Wait for the browser to come back to the local port. A request with the wrong
/// `state`, or with neither a code nor an error, is answered and ignored: only the
/// response to this sign-in counts. Each connection is handled on its own task with a
/// read timeout, so the idle connections browsers open ahead of time block nothing.
async fn wait_for_code(listener: &tokio::net::TcpListener, state: &str) -> Result<String> {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Result<String>>();
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let (sock, _) = accepted?;
                let (tx, state) = (tx.clone(), state.to_string());
                tokio::spawn(async move {
                    if let Some(outcome) = handle_connection(sock, &state).await {
                        let _ = tx.send(outcome);
                    }
                });
            }
            outcome = rx.recv() => {
                return outcome.unwrap_or_else(|| Err(anyhow!("Signing in stopped unexpectedly.")));
            }
        }
    }
}

/// Reads one request line (waiting up to five seconds for it), answers it, and says
/// what it meant for the sign-in, if anything.
async fn handle_connection(mut sock: tokio::net::TcpStream, state: &str) -> Option<Result<String>> {
    let mut head = Vec::new();
    let read = tokio::time::timeout(Duration::from_secs(5), async {
        let mut buf = [0u8; 2048];
        while head.len() < 8192 && !head.windows(2).any(|w| w == b"\r\n") {
            match sock.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => head.extend_from_slice(&buf[..n]),
            }
        }
    })
    .await;
    if read.is_err() || head.is_empty() {
        return None;
    }
    let head = String::from_utf8_lossy(&head).to_string();
    let target = head.split_whitespace().nth(1).unwrap_or("/").to_string();
    let params: std::collections::HashMap<String, String> = url::Url::parse(&format!("http://localhost{target}"))
        .map(|u| u.query_pairs().into_owned().collect())
        .unwrap_or_default();
    let mine = params.get("state").map(|s| s.as_str()) == Some(state);

    let (status, message, outcome) = if mine && params.get("error").is_some() {
        let what: String = params["error"].chars().filter(|c| !c.is_control()).take(100).collect();
        let e = if what == "cancelled" { anyhow!("Signing in was cancelled.") } else { anyhow!("ShareCraft refused the sign-in: {what}") };
        ("200 OK", "Signing in was cancelled. You can close this tab.", Some(Err(e)))
    } else if mine && params.get("code").is_some() {
        ("200 OK", "DriveCraft is signed in. You can close this tab.", Some(Ok(params["code"].clone())))
    } else if params.contains_key("code") || params.contains_key("error") {
        ("400 Bad Request", "This response did not match the sign-in DriveCraft started. Nothing was signed in.", None)
    } else {
        ("404 Not Found", "", None)
    };
    let body = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>DriveCraft</title></head>\
         <body style=\"font-family:sans-serif;margin:3rem\"><h1>DriveCraft</h1><p>{message}</p></body></html>"
    );
    let reply = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = sock.write_all(reply.as_bytes()).await;
    let _ = sock.shutdown().await;
    outcome
}
// ---- keeping the sign-ins between runs --------------------------------------

#[derive(Serialize, Deserialize)]
struct Saved {
    server: String,
    key: String,
    key_id: String,
    user_id: String,
    name: String,
    #[serde(default)]
    groups: Option<Vec<String>>,
}

/// Servers are told apart by address, ignoring a trailing slash.
fn same(a: &str, b: &url::Url) -> bool {
    a.trim_end_matches('/') == b.as_str().trim_end_matches('/')
}

fn read_all(store: &Path) -> Result<Vec<Saved>> {
    match crate::auth::read_protected(store)? {
        None => Ok(vec![]),
        Some(plain) => serde_json::from_slice(&plain).context("the saved ShareCraft sign-ins could not be read"),
    }
}

fn write_all(store: &Path, all: &[Saved]) -> Result<()> {
    crate::auth::write_protected(store, &serde_json::to_vec(all)?)
}

/// Keeps a sign-in, replacing any earlier one for the same server.
pub fn save(store: &Path, s: &ShareCraftSignIn) -> Result<()> {
    let mut all = read_all(store)?;
    all.retain(|x| !same(&x.server, &s.server));
    all.push(Saved {
        server: s.server.as_str().trim_end_matches('/').to_string(),
        key: s.key.clone(),
        key_id: s.key_id.clone(),
        user_id: s.person.user_id.clone(),
        name: s.person.name.clone(),
        groups: s.person.groups.clone(),
    });
    write_all(store, &all)
}

/// Every saved sign-in, one per server. Empty when there are none.
pub fn load(store: &Path) -> Result<Vec<ShareCraftSignIn>> {
    read_all(store)?
        .into_iter()
        .map(|x| {
            Ok(ShareCraftSignIn {
                server: url::Url::parse(&x.server)?,
                key: x.key,
                key_id: x.key_id,
                person: Identity { user_id: x.user_id, name: x.name, groups: x.groups },
            })
        })
        .collect()
}

/// What signing out of a server did there.
#[derive(Debug, PartialEq)]
pub enum KeyRemoval {
    /// The server no longer accepts the key (removed now, or already gone).
    Removed,
    /// The server could not be told; the computer may still be listed in ShareCraft's Computers page.
    Kept(String),
    /// The saved sign-ins could not be read, so every ShareCraft sign-in on this computer was cleared
    /// and no server could be told.
    Cleared,
}

/// Asks the server to remove the key, in its own task (a panic becomes a warning) and with an
/// outer limit a little above the request's own. The key is only ever in `key`.
async fn remove_on_server(server: url::Url, key: String) -> KeyRemoval {
    let outer = crate::sharecraft::key_remove_timeout() + std::time::Duration::from_secs(2);
    let task = tokio::spawn(async move {
        tokio::time::timeout(outer, crate::sharecraft::ShareCraftRemote::new(server, key).remove_own_key()).await
    });
    match task.await {
        Ok(Ok(Ok(()))) => KeyRemoval::Removed,
        Ok(Ok(Err(e))) => KeyRemoval::Kept(format!("{e:#}")),
        Ok(Err(_)) => KeyRemoval::Kept("the server did not answer in time".into()),
        Err(_) => KeyRemoval::Kept("something went wrong while asking the server".into()),
    }
}

/// Signs out of one server: forgets the key here first, then asks the server to remove it
/// (one try). The key is never part of the result. A sign-in file that cannot be read is
/// deleted, which clears every ShareCraft sign-in on this computer.
pub async fn sign_out(store: &Path, server: &url::Url) -> Result<KeyRemoval> {
    let all = match read_all(store) {
        Ok(all) => all,
        Err(_) => {
            forget_all(store)?;
            return Ok(KeyRemoval::Cleared);
        }
    };
    let key = all.iter().find(|x| same(&x.server, server)).map(|x| x.key.clone());
    forget(store, server)?;
    Ok(match key {
        None => KeyRemoval::Removed,
        Some(key) => remove_on_server(server.clone(), key).await,
    })
}

/// What signing out of everything did.
#[derive(Debug, Default)]
pub struct SignOutAll {
    /// Servers that could not be told, with why (the address as saved).
    pub kept: Vec<(String, String)>,
    /// The file could not be read and was deleted; no server was told.
    pub cleared_unreadable: bool,
}

/// Signs out of every server: deletes the file first, then asks all servers at once.
pub async fn sign_out_all(store: &Path) -> Result<SignOutAll> {
    let all = match read_all(store) {
        Ok(all) => all,
        Err(_) => {
            forget_all(store)?;
            return Ok(SignOutAll { kept: vec![], cleared_unreadable: true });
        }
    };
    forget_all(store)?;
    let asks = all.into_iter().map(|s| async move {
        match url::Url::parse(&s.server) {
            Ok(u) => match remove_on_server(u, s.key).await {
                KeyRemoval::Kept(why) => Some((s.server, why)),
                _ => None,
            },
            Err(_) => Some((s.server, "the saved address is not valid".to_string())),
        }
    });
    let kept = futures_util::future::join_all(asks).await.into_iter().flatten().collect();
    Ok(SignOutAll { kept, cleared_unreadable: false })
}

/// Forgets this computer's key for one server here only. The server is not told; use
/// [`sign_out`] for that.
pub fn forget(store: &Path, server: &url::Url) -> Result<()> {
    let mut all = read_all(store)?;
    let before = all.len();
    all.retain(|x| !same(&x.server, server));
    if all.len() != before {
        write_all(store, &all)?;
    }
    Ok(())
}

/// Forgets every ShareCraft sign-in by deleting the file, even one that cannot be read.
pub fn forget_all(store: &Path) -> Result<()> {
    match std::fs::remove_file(store) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}