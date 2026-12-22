//! The local channel to desktop GridCraft (D438): what is said over it, and which files are
//! held while GridCraft edits them live. The Windows named pipe itself is made by the
//! desktop app (`app/src/pipe_server.rs`); nothing here depends on the platform.
//!
//! One JSON object per line each way. The request is
//! `{"room_pass":{"address":"<server>/<library>/<item>"}}`; the answer is `{"ok":{…}}`
//! with the pass or `{"error":{"reason","detail"}}`. While a connection that was given a
//! pass stays open, DriveCraft leaves that file alone; when it closes, the file is fetched
//! from the server again before anything of it is sent. The pass is never logged.

use crate::catalog::Mode;
use crate::home::{Home, NotSignedIn};
use crate::openlink::origin_of;
use crate::remote::{ItemKind, RemoteError};
use crate::sharecraft::{RoomPass, ShareCraftRemote};
use crate::site::Service;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};

/// The longest request line taken.
pub const MAX_REQUEST: usize = 64 * 1024;

/// The pipe of one Windows user.
pub fn pipe_name(user: &str) -> String {
    format!(r"\\.\pipe\io.thinecraft.drivecraft.{user}")
}

// ---- files held from synchronization --------------------------------------------

type Key = (i64, String);

#[derive(Default)]
struct State {
    /// How many connections hold each file.
    held: HashMap<Key, usize>,
    /// Released and not fetched again yet, with the number of the release.
    due: HashMap<Key, u64>,
    releases: u64,
}

/// The files being edited live on this computer, shared between the pipe and the engine.
#[derive(Clone, Default)]
pub struct Holds(Arc<Mutex<State>>);

/// Holds one file for as long as it lives.
pub struct HoldGuard {
    holds: Holds,
    key: Key,
    /// The file is to be fetched again once nothing holds it.
    owes: bool,
}

impl HoldGuard {
    /// Lets go of a hold that nothing was done under: no fetch is owed for it.
    fn cancel(mut self) {
        self.owes = false;
    }
}

impl Drop for HoldGuard {
    fn drop(&mut self) {
        let mut s = self.holds.state();
        if let Some(n) = s.held.get_mut(&self.key) {
            *n -= 1;
            if *n == 0 {
                s.held.remove(&self.key);
                if self.owes {
                    s.releases += 1;
                    let release = s.releases;
                    s.due.insert(self.key.clone(), release);
                }
            }
        }
    }
}

impl Holds {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn hold(&self, conn_id: i64, item_id: &str) -> HoldGuard {
        let key = (conn_id, item_id.to_string());
        *self.state().held.entry(key.clone()).or_insert(0) += 1;
        HoldGuard { holds: self.clone(), key, owes: true }
    }

    pub fn is_held(&self, conn_id: i64, item_id: &str) -> bool {
        self.state().held.contains_key(&(conn_id, item_id.to_string()))
    }

    /// Held, or released and still to be fetched again: nothing of it may be sent.
    pub(crate) fn touched(&self, conn_id: i64, item_id: &str) -> bool {
        let key = (conn_id, item_id.to_string());
        let s = self.state();
        s.held.contains_key(&key) || s.due.contains_key(&key)
    }

    pub(crate) fn held(&self, conn_id: i64) -> HashSet<String> {
        self.state().held.keys().filter(|k| k.0 == conn_id).map(|k| k.1.clone()).collect()
    }

    /// The released files of one connection that are still to be fetched.
    pub(crate) fn due(&self, conn_id: i64) -> HashMap<String, u64> {
        self.state().due.iter().filter(|(k, _)| k.0 == conn_id).map(|(k, n)| (k.1.clone(), *n)).collect()
    }

    /// The file released as `release` has been fetched. A later release still counts.
    pub(crate) fn refreshed(&self, conn_id: i64, item_id: &str, release: u64) {
        let key = (conn_id, item_id.to_string());
        let mut s = self.state();
        if s.due.get(&key) == Some(&release) {
            s.due.remove(&key);
        }
    }
}

// ---- what is said ------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Request {
    RoomPass { address: String },
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Answer {
    Ok(RoomPass),
    Error { reason: Reason, detail: String },
}

#[derive(Serialize, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum Reason {
    NotLive,
    NotSignedIn,
    UnknownFile,
    Offline,
    Other,
}

fn refuse(reason: Reason, detail: impl std::fmt::Display) -> Answer {
    Answer::Error { reason, detail: detail.to_string() }
}

fn line_of(answer: &Answer) -> String {
    serde_json::to_string(answer).expect("an answer is plain text")
}

/// `<server origin>/<library>/<item>`, and nothing else.
fn parse_address(address: &str) -> Option<(String, String, String)> {
    let url = url::Url::parse(address).ok()?;
    let plain = |v: &str| (1..=100).contains(&v.len()) && v.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    match url.path_segments()?.collect::<Vec<_>>()[..] {
        [library, item] if plain(library) && plain(item) => Some((origin_of(&url), library.to_string(), item.to_string())),
        _ => None,
    }
}

/// The connections that keep this file on this computer. An ingest is left out: its folder
/// is a source, which a fresh copy must never be written into.
fn connections_keeping(home: &Home, server: &str, library: &str, item: &str) -> anyhow::Result<Vec<i64>> {
    let cat = home.catalog()?;
    let mut out = Vec::new();
    for c in cat.connections()? {
        let same_server = url::Url::parse(&c.web_url).is_ok_and(|u| origin_of(&u) == server);
        if c.service != Service::ShareCraft || c.mode == Mode::Ingest || !same_server || !c.drive_id.eq_ignore_ascii_case(library) {
            continue;
        }
        if cat.local_get(c.id, item)?.is_some_and(|l| l.kind == ItemKind::File) {
            out.push(c.id);
        }
    }
    Ok(out)
}

// ---- one connection ---------------------------------------------------------------

/// What one connection holds. Dropping it releases everything.
pub struct Session {
    holds: Holds,
    guards: HashMap<Key, HoldGuard>,
}

impl Session {
    pub fn new(holds: Holds) -> Self {
        Self { holds, guards: HashMap::new() }
    }

    /// Releases what this connection held; returns the connections that have something
    /// to fetch again.
    pub fn close(self) -> Vec<i64> {
        let mut ids: Vec<i64> = self.guards.keys().map(|k| k.0).collect();
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    /// The answer to one request line, without its newline.
    pub async fn answer(&mut self, home: &Home, line: &[u8]) -> String {
        line_of(&self.handle(home, line).await)
    }

    async fn handle(&mut self, home: &Home, line: &[u8]) -> Answer {
        let Ok(Request::RoomPass { address }) = serde_json::from_slice(line) else {
            return refuse(Reason::Other, "DriveCraft did not understand the request.");
        };
        let unknown = || refuse(Reason::UnknownFile, "DriveCraft does not keep this file on this computer.");
        let Some((server, library, item)) = parse_address(&address) else { return unknown() };
        let keeping = match connections_keeping(home, &server, &library, &item) {
            Ok(k) if k.is_empty() => return unknown(),
            Ok(k) => k,
            Err(e) => return refuse(Reason::Other, format!("{e:#}")),
        };
        let signed = match home.sharecraft_signin(&server) {
            Ok(s) => s,
            Err(e) if e.downcast_ref::<NotSignedIn>().is_some() => return refuse(Reason::NotSignedIn, e),
            Err(e) => return refuse(Reason::Other, format!("{e:#}")),
        };
        let mut remote = ShareCraftRemote::new(signed.server, signed.key);
        // GridCraft is waiting: say "offline" soon and let it ask again.
        remote.max_attempts = 2;
        let pass = match remote.room_pass(&library, &item).await {
            Ok(p) => p,
            Err(e) => {
                let reason = match e {
                    RemoteError::NotLive => Reason::NotLive,
                    RemoteError::Unauthorized(_) => Reason::NotSignedIn,
                    RemoteError::Offline(_) => Reason::Offline,
                    _ => Reason::Other,
                };
                return refuse(reason, e);
            }
        };
        let mut taken = Vec::new();
        for id in &keeping {
            let key = (*id, item.clone());
            if !self.guards.contains_key(&key) {
                self.guards.insert(key.clone(), self.holds.hold(*id, &item));
                taken.push(key);
            }
        }
        // Recorded on disk too, so the file is fetched again even if DriveCraft stops first.
        // Held before that, so that a run under way does not take it as already released.
        let recorded = home.catalog().and_then(|cat| keeping.iter().try_for_each(|id| cat.mark_refresh_due(*id, &item)));
        match recorded {
            Ok(()) => Answer::Ok(pass),
            Err(e) => {
                // No pass goes out, so what this request took is let go.
                for guard in taken.iter().filter_map(|key| self.guards.remove(key)) {
                    guard.cancel();
                }
                refuse(Reason::Other, format!("{e:#}"))
            }
        }
    }
}
/// Answers one client until it goes away, holding what it was given a pass for. Returns
/// the connections that then have something to fetch again.
pub async fn serve<S: AsyncRead + AsyncWrite + Unpin>(stream: S, home: &Home, holds: Holds) -> Vec<i64> {
    let mut stream = BufReader::new(stream);
    let mut session = Session::new(holds);
    let mut line = Vec::new();
    loop {
        line.clear();
        // One byte more than allowed, to tell a line that is too long from one that fits.
        match (&mut stream).take(MAX_REQUEST as u64 + 1).read_until(b'\n', &mut line).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let too_long = line.len() > MAX_REQUEST;
        let mut reply =
            if too_long { line_of(&refuse(Reason::Other, "The request is too long.")) } else { session.answer(home, &line).await };
        reply.push('\n');
        if stream.write_all(reply.as_bytes()).await.is_err() || stream.flush().await.is_err() || too_long {
            break;
        }
    }
    session.close()
}
