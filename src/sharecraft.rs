//! A ShareCraft server as a [`Remote`]: the sync interface under `/api/sync/v1/` and
//! the resumable upload routes under `/api/uploads`, with a device key as the bearer.
//!
//! The library's id is the drive id. DriveCraft never holds a source's key; it talks
//! to ShareCraft only (D247).

use crate::pace::Pacer;
use crate::remote::*;
use futures_util::StreamExt;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

const USER_AGENT: &str = concat!("ISV|ThineCraft|DriveCraft/", env!("CARGO_PKG_VERSION"));

/// What the server says about itself without a key.
#[derive(Clone, Debug, PartialEq)]
pub struct ServerInfo {
    pub name: String,
    pub versions: Vec<String>,
    /// Desktop sync is switched on.
    pub sync: bool,
    /// The path of the Allow page.
    pub connect: String,
}

/// One document library the person can open.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct LibraryInfo {
    pub id: String,
    pub site: String,
    pub name: String,
    pub kind: String,
    pub read_only: bool,
    pub on_demand: bool,
    pub size: u64,
    pub files: u64,
}

/// A short-lived pass into the live room of one file (D434). The pass is a secret: never
/// print or log it.
#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RoomPass {
    pub pass: String,
    pub room_url: String,
    pub base_url: String,
    pub checkpoint_url: String,
    #[serde(default)]
    pub expires_at: Option<String>,
    pub can_edit: bool,
}

impl std::fmt::Debug for RoomPass {
    /// Never shows the pass.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RoomPass")
            .field("pass", &"<hidden>")
            .field("room_url", &self.room_url)
            .field("expires_at", &self.expires_at)
            .field("can_edit", &self.can_edit)
            .finish()
    }
}

/// A refused or failed request, with what the server said, for the callers that act on it.
struct Fail {
    /// 0 for a request that never got an answer.
    status: u16,
    name: String,
    error: RemoteError,
}

pub struct ShareCraftRemote {
    http: reqwest::Client,
    base: url::Url,
    key: String,
    pacer: Pacer,
    /// No request is sent before this moment. Set when the server asks us to wait.
    not_before: Mutex<Instant>,
    /// The id every write of this run carries.
    run: Mutex<String>,
    /// Something was written under the current run id, so the server needs to be told it ended.
    wrote: AtomicBool,
    pub max_attempts: u32,
    /// Files are sent in pieces of this size.
    pub chunk_size: u64,
}

fn new_run_id() -> String {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).expect("random numbers");
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

/// How long signing out waits for the server: 5 s. `DRIVECRAFT_KEY_REMOVE_TIMEOUT_MS`
/// shortens it for tests.
pub fn key_remove_timeout() -> Duration {
    Duration::from_millis(crate::home::env_ms("DRIVECRAFT_KEY_REMOVE_TIMEOUT_MS", 5_000, 100, 30_000))
}

/// The longest a request for a room pass takes before the server counts as unreachable.
const ROOM_PASS_WAIT: Duration = Duration::from_secs(8);

fn client(server: &url::Url) -> reqwest::Client {
    crate::net::client_builder_for(server)
        .connect_timeout(Duration::from_secs(30))
        .read_timeout(Duration::from_secs(120))
        .build()
        .expect("HTTP client")
}

fn backoff(attempt: u32) -> Duration {
    let base = 500u64.saturating_mul(1 << attempt.min(6));
    let jitter = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0)
        % 400;
    Duration::from_millis(base + jitter)
}

fn parse_time(s: &str) -> Option<i64> {
    let t = time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339).ok()?;
    i64::try_from(t.unix_timestamp_nanos()).ok()
}

fn format_time(ns: i64) -> Option<String> {
    if ns <= 0 {
        return None;
    }
    time::OffsetDateTime::from_unix_timestamp_nanos(ns as i128)
        .ok()?
        .format(&time::format_description::well_known::Rfc3339)
        .ok()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// What a refused request means. `sync_off` is about the whole server, not about the
/// item asked for, so it is not an access refusal.
fn error_for(status: u16, text: &str) -> RemoteError {
    let v: Value = serde_json::from_str(text).unwrap_or(Value::Null);
    let name = v["error"].as_str().unwrap_or_default();
    let detail = if name.is_empty() { text.chars().take(200).collect::<String>() } else { name.to_string() };
    match (status, name) {
        (401, _) => RemoteError::Unauthorized(
            "signed out: the device key was removed in ShareCraft or has expired; sign in again".into(),
        ),
        (410, _) => RemoteError::ResyncRequired,
        (403, "sync_off") => RemoteError::Other("desktop sync is switched off on this ShareCraft server".into()),
        (403, _) => RemoteError::Forbidden(detail),
        (404, _) => RemoteError::NotFound(detail),
        (409, "being_edited") => RemoteError::BeingEdited(detail),
        (409, "not_live") => RemoteError::NotLive,
        (409, "source_read_only") => RemoteError::Forbidden(detail),
        (409, "name_taken" | "stale_version" | "") => RemoteError::Conflict(detail),
        (413, _) => RemoteError::Other(format!("the server refused the file as too large ({detail})")),
        (507, _) => RemoteError::Other("the library is out of space".into()),
        (503, "unavailable") => RemoteError::Other(format!(
            "unavailable: {}",
            v["reason"].as_str().unwrap_or("the file cannot be read now")
        )),
        _ => RemoteError::Other(format!("server error {status} ({detail})")),
    }
}

fn item_of(v: &Value, library: &str) -> Option<RemoteItem> {
    let id = v["id"].as_str()?.to_string();
    if v["removed"].as_bool().unwrap_or(false) {
        return Some(RemoteItem {
            id,
            parent_id: None,
            name: String::new(),
            kind: ItemKind::File,
            size: 0,
            etag: None,
            ctag: None,
            hash: None,
            mtime_ns: None,
            is_root: false,
            deleted: true,
            own_permissions: false,
            relist: false,
            live: false,
            unavailable: None,
            no_access: v["no_access"].as_bool().unwrap_or(false),
        });
    }
    let is_root = id == library;
    let kind = match v["kind"].as_str() {
        Some("file") => ItemKind::File,
        Some("folder") => ItemKind::Folder,
        _ => ItemKind::Other,
    };
    let version = v["version"].as_str().filter(|s| !s.is_empty()).map(String::from);
    Some(RemoteItem {
        parent_id: if is_root { None } else { v["parent"].as_str().map(String::from) },
        name: v["name"].as_str().unwrap_or_default().to_string(),
        kind,
        size: v["size"].as_u64().unwrap_or(0),
        etag: version.clone(),
        ctag: if kind == ItemKind::File { version } else { None },
        hash: v["sha256"].as_str().map(String::from),
        mtime_ns: v["modified"].as_str().and_then(parse_time),
        is_root,
        deleted: false,
        own_permissions: v["own_permissions"].as_bool().unwrap_or(false),
        relist: v["relist"].as_bool().unwrap_or(false),
        live: v["live"].as_bool().unwrap_or(false),
        unavailable: v["unavailable"].as_str().map(String::from),
        no_access: false,
        id,
    })
}

/// A change bookmark or page token as DriveCraft keeps it: the server's own string,
/// kept exactly, behind a word that says which of the two it is.
const PAGE: &str = "page:";
const AFTER: &str = "after:";

impl ShareCraftRemote {
    pub fn new(base: url::Url, key: String) -> Self {
        Self {
            http: client(&base),
            base,
            key,
            pacer: Pacer::new(Instant::now()),
            not_before: Mutex::new(Instant::now()),
            run: Mutex::new(new_run_id()),
            wrote: AtomicBool::new(false),
            max_attempts: 6,
            chunk_size: 8 * 1024 * 1024,
        }
    }

    fn url(&self, segments: &[&str]) -> url::Url {
        let mut u = self.base.clone();
        u.set_query(None);
        u.path_segments_mut().expect("base address").pop_if_empty().extend(segments);
        u
    }

    fn lib_url(&self, library: &str, rest: &[&str]) -> url::Url {
        let mut s = vec!["api", "sync", "v1", "libraries", library];
        s.extend_from_slice(rest);
        self.url(&s)
    }

    /// The run id for a write that is about to be sent.
    fn run_id(&self) -> String {
        self.wrote.store(true, Ordering::Relaxed);
        self.run.lock().unwrap().clone()
    }

    /// `root` is how the engine names the top of a library.
    fn node<'a>(library: &'a str, id: &'a str) -> &'a str {
        if id == "root" { library } else { id }
    }

    async fn wait_for_gate(&self) {
        let until = *self.not_before.lock().unwrap();
        let now = Instant::now();
        if until > now {
            tokio::time::sleep(until - now).await;
        }
    }

    /// Send a request, honouring the server's pacing. With `resilient`, what is safe to
    /// try again (a dropped connection, a busy server) is tried again; otherwise those
    /// come back to the caller, who knows how to pick up where it was.
    async fn send_raw(
        &self,
        resilient: bool,
        make: impl Fn(&reqwest::Client) -> reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, Fail> {
        let mut attempt = 0u32;
        loop {
            self.wait_for_gate().await;
            let slot = self.pacer.reserve(Instant::now());
            if !slot.is_zero() {
                tokio::time::sleep(slot).await;
            }
            attempt += 1;
            let req = make(&self.http)
                .header(reqwest::header::USER_AGENT, USER_AGENT)
                .bearer_auth(&self.key);
            let resp = match req.send().await {
                Ok(r) => r,
                Err(e) => {
                    if !(resilient || e.is_connect()) || attempt >= self.max_attempts {
                        return Err(Fail { status: 0, name: String::new(), error: RemoteError::Other(format!("network error: {e}")) });
                    }
                    tokio::time::sleep(backoff(attempt)).await;
                    continue;
                }
            };
            let status = resp.status();
            if status.is_success() {
                return Ok(resp);
            }
            let code = status.as_u16();
            let retry_after = resp
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().parse::<u64>().ok());
            let text = resp.text().await.unwrap_or_default();
            let name = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| v["error"].as_str().map(String::from))
                .unwrap_or_default();
            if code == 429 {
                if attempt >= self.max_attempts {
                    return Err(Fail {
                        status: code,
                        name,
                        error: RemoteError::Other("the server kept asking DriveCraft to slow down; try again later".into()),
                    });
                }
                let delay = retry_after.map(Duration::from_secs).unwrap_or_else(|| backoff(attempt));
                {
                    let mut gate = self.not_before.lock().unwrap();
                    *gate = (*gate).max(Instant::now() + delay);
                }
                let _ = self.pacer.slow_down(Instant::now(), delay);
                continue;
            }
            let transient = matches!(code, 500 | 502 | 504) || (code == 503 && name == "busy");
            if transient && resilient && attempt < self.max_attempts {
                tokio::time::sleep(backoff(attempt)).await;
                continue;
            }
            return Err(Fail { status: code, error: error_for(code, &text), name });
        }
    }

    async fn send(&self, make: impl Fn(&reqwest::Client) -> reqwest::RequestBuilder) -> RemoteResult<reqwest::Response> {
        self.send_raw(true, make).await.map_err(|f| f.error)
    }

    async fn get_json(&self, url: url::Url) -> RemoteResult<Value> {
        let resp = self.send(|c| c.get(url.clone())).await?;
        resp.json::<Value>().await.map_err(RemoteError::other)
    }

    // ---- what the server is, and what it holds ---------------------------------

    /// Ask an address whether it is a ShareCraft server. Needs no key.
    pub async fn server(base: &url::Url) -> RemoteResult<ServerInfo> {
        let mut u = base.clone();
        u.set_query(None);
        u.path_segments_mut().map_err(|_| RemoteError::Other("not a web address".into()))?.pop_if_empty().extend(["api", "sync", "v1", "server"]);
        let resp = client(base).get(u).header(reqwest::header::USER_AGENT, USER_AGENT).send().await.map_err(RemoteError::other)?;
        if !resp.status().is_success() {
            let code = resp.status().as_u16();
            return Err(error_for(code, &resp.text().await.unwrap_or_default()));
        }
        let v: Value = resp.json().await.map_err(RemoteError::other)?;
        Ok(ServerInfo {
            name: v["name"].as_str().unwrap_or_default().to_string(),
            versions: v["versions"].as_array().map(|a| a.iter().filter_map(|s| s.as_str().map(String::from)).collect()).unwrap_or_default(),
            sync: v["sync"].as_bool().unwrap_or(false),
            connect: v["connect"].as_str().unwrap_or("/connect-device").to_string(),
        })
    }

    /// Every document library the person can open, all pages.
    pub async fn libraries(&self) -> RemoteResult<Vec<LibraryInfo>> {
        let mut out = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let mut u = self.url(&["api", "sync", "v1", "libraries"]);
            if let Some(a) = &after {
                u.query_pairs_mut().append_pair("after", a);
            }
            let v = self.get_json(u).await?;
            for l in v["libraries"].as_array().into_iter().flatten() {
                let Some(id) = l["id"].as_str() else { continue };
                out.push(LibraryInfo {
                    id: id.to_string(),
                    site: l["site"]["name"].as_str().unwrap_or_default().to_string(),
                    name: l["name"].as_str().unwrap_or_default().to_string(),
                    kind: l["kind"].as_str().unwrap_or_default().to_string(),
                    read_only: l["read_only"].as_bool().unwrap_or(false),
                    on_demand: l["on_demand"].as_bool().unwrap_or(false),
                    size: l["size"].as_u64().unwrap_or(0),
                    files: l["files"].as_u64().unwrap_or(0),
                });
            }
            match v["next"].as_str() {
                Some(n) if after.as_deref() != Some(n) => after = Some(n.to_string()),
                _ => return Ok(out),
            }
        }
    }

    /// Tell the server this run is over (it matters for a GitHub library, where the
    /// writes of one run become one commit), and start a new run id for the next one.
    /// Best effort: nothing is sent when the run wrote nothing, and one short try is made.
    pub async fn end_run(&self) -> RemoteResult<()> {
        if !self.wrote.swap(false, Ordering::Relaxed) {
            return Ok(());
        }
        let id = std::mem::replace(&mut *self.run.lock().unwrap(), new_run_id());
        let url = self.url(&["api", "sync", "v1", "runs", &id, "end"]);
        self.send_raw(false, |c| c.post(url.clone()).timeout(Duration::from_secs(5)))
            .await
            .map_err(|f| f.error)?;
        Ok(())
    }

    /// Signing out: ask the server to remove this computer's own key. One try, five seconds,
    /// no pacing and no retries; the key works while desktop sync is off. A 401 means the
    /// key is already gone, which is what was wanted. Nothing here ever shows the key.
    pub async fn remove_own_key(&self) -> anyhow::Result<()> {
        let url = self.url(&["api", "sync", "v1", "keys", "current"]);
        let sent = self
            .http
            .delete(url)
            .header(reqwest::header::USER_AGENT, USER_AGENT)
            .bearer_auth(&self.key)
            .timeout(key_remove_timeout())
            .send()
            .await;
        match sent {
            Ok(r) if r.status().is_success() || r.status().as_u16() == 401 => Ok(()),
            Ok(r) => anyhow::bail!("the server answered {} when asked to remove this computer's key", r.status().as_u16()),
            Err(e) if e.is_timeout() => anyhow::bail!("the server did not answer in time"),
            Err(e) => anyhow::bail!("the server could not be reached ({})", e.without_url()),
        }
    }

    /// A pass for desktop GridCraft to join the live room of one file.
    pub async fn room_pass(&self, library: &str, item: &str) -> RemoteResult<RoomPass> {
        let url = self.lib_url(library, &["items", item, "room-pass"]);
        let send = self.send_raw(false, |c| c.post(url.clone()).timeout(ROOM_PASS_WAIT));
        // GridCraft gives up on the whole answer after ten seconds, so retries and the
        // server's pacing must fit too.
        let resp = tokio::time::timeout(ROOM_PASS_WAIT, send)
            .await
            .map_err(|_| RemoteError::Offline("the server did not answer in time".into()))?
            .map_err(|f| match f.status {
                // Not reached, failing (also a proxy's 52x) or busy: all pass.
                0 | 429 | 500.. => RemoteError::Offline(f.error.to_string()),
                _ => f.error,
            })?;
        // The reason an answer cannot be read is not repeated: it could quote the pass.
        resp.json::<RoomPass>().await.map_err(|_| RemoteError::Other("the server's room pass could not be read".into()))
    }

    // ---- uploads -------------------------------------------------------------

    async fn upload_received(&self, session: &str) -> RemoteResult<u64> {
        let v = self.get_json(self.url(&["api", "uploads", session])).await?;
        Ok(v["received"].as_u64().unwrap_or(0))
    }

    /// Send the bytes of `src` from `received` on, in chunks, picking up from what the
    /// server says has arrived after a failure.
    async fn send_chunks(&self, session: &str, src: &Path, size: u64, mut received: u64) -> RemoteResult<()> {
        let url = self.url(&["api", "uploads", session]);
        let mut file = tokio::fs::File::open(src).await.map_err(RemoteError::other)?;
        let mut failures = 0u32;
        while received < size {
            let end = (received + self.chunk_size.max(1)).min(size);
            let mut buf = vec![0u8; (end - received) as usize];
            file.seek(std::io::SeekFrom::Start(received)).await.map_err(RemoteError::other)?;
            file.read_exact(&mut buf).await.map_err(|e| RemoteError::Other(format!("the file changed while it was being sent: {e}")))?;
            let range = format!("bytes {}-{}/{}", received, end - 1, size);
            let sent = self
                .send_raw(false, |c| c.put(url.clone()).header("Content-Range", range.as_str()).body(buf.clone()))
                .await;
            match sent {
                Ok(resp) => {
                    let v: Value = resp.json().await.unwrap_or(Value::Null);
                    received = v["received"].as_u64().unwrap_or(end);
                    failures = 0;
                }
                Err(f) => {
                    let recoverable = f.status == 0
                        || f.status >= 500
                        || (f.status == 400 && matches!(f.name.as_str(), "incomplete_chunk" | "invalid_range"))
                        || (f.status == 409 && f.name == "wrong_offset");
                    failures += 1;
                    if !recoverable || failures >= self.max_attempts {
                        return Err(f.error);
                    }
                    tokio::time::sleep(Duration::from_millis(200 * failures as u64)).await;
                    received = self.upload_received(session).await?;
                }
            }
        }
        Ok(())
    }
}

impl Remote for ShareCraftRemote {
    async fn delta(&self, library: &str, link: Option<&str>) -> RemoteResult<DeltaPage> {
        let mut u = self.lib_url(library, &["changes"]);
        let listing = match link {
            None => true,
            Some(l) if l.starts_with(PAGE) => {
                u.query_pairs_mut().append_pair("page", &l[PAGE.len()..]);
                true
            }
            Some(l) if l.starts_with(AFTER) => {
                u.query_pairs_mut().append_pair("after", &l[AFTER.len()..]);
                false
            }
            // Not something this server ever gave: start again.
            Some(_) => return Err(RemoteError::ResyncRequired),
        };
        let v = self.get_json(u).await?;
        let mut items: Vec<RemoteItem> = v["items"].as_array().into_iter().flatten().filter_map(|i| item_of(i, library)).collect();
        let next = v["next"].as_str();
        let bookmark = v["bookmark"].as_str();
        if link.is_none() {
            // The server does not list the library itself. The engine needs a root to hang
            // the top level on.
            if !items.iter().any(|i| i.is_root) {
                items.insert(
                    0,
                    RemoteItem {
                        id: library.to_string(),
                        parent_id: None,
                        name: String::new(),
                        kind: ItemKind::Folder,
                        size: 0,
                        etag: None,
                        ctag: None,
                        hash: None,
                        mtime_ns: None,
                        is_root: true,
                        deleted: false,
                        own_permissions: false,
                        relist: false,
                        live: false,
                        unavailable: None,
                        no_access: false,
                    },
                );
            }
        }
        let mut page = DeltaPage { items, next_link: None, delta_link: None };
        if listing {
            match (next, bookmark) {
                (Some(n), _) => page.next_link = Some(format!("{PAGE}{n}")),
                (None, Some(b)) => page.delta_link = Some(format!("{AFTER}{b}")),
                (None, None) => return Err(RemoteError::Other("the server's change list had neither a next page nor a bookmark".into())),
            }
        } else {
            let b = bookmark.ok_or_else(|| RemoteError::Other("the server's change list had no bookmark".into()))?;
            // Read again from the new bookmark until nothing more comes.
            if page.items.is_empty() {
                page.delta_link = Some(format!("{AFTER}{b}"));
            } else {
                page.next_link = Some(format!("{AFTER}{b}"));
            }
        }
        Ok(page)
    }

    async fn download(&self, library: &str, item_id: &str, dest: &Path) -> RemoteResult<Downloaded> {
        let url = self.lib_url(library, &["items", Self::node(library, item_id), "content"]);
        let mut have = tokio::fs::metadata(dest).await.map(|m| m.len()).unwrap_or(0);
        let mut broken = 0u32;
        let mut restarts = 0u32;
        loop {
            let resuming = have > 0;
            let range = format!("bytes={have}-");
            let sent = self
                .send_raw(true, |c| {
                    let r = c.get(url.clone());
                    if resuming { r.header(reqwest::header::RANGE, range.as_str()) } else { r }
                })
                .await;
            let resp = match sent {
                Ok(r) => r,
                // Nothing beyond what is here: what is here is not this version's start.
                Err(f) if resuming && f.status == 416 => {
                    have = 0;
                    continue;
                }
                Err(f) => return Err(f.error),
            };
            let mut hasher = Sha256::new();
            let mut file;
            let mut size;
            if resp.status().as_u16() == 206 {
                // Continue the file: what is already there goes into the checksum first.
                let mut old = tokio::fs::File::open(dest).await.map_err(RemoteError::other)?;
                let mut buf = vec![0u8; 1 << 16];
                let mut left = have;
                while left > 0 {
                    let take = left.min(buf.len() as u64) as usize;
                    let n = old.read(&mut buf[..take]).await.map_err(RemoteError::other)?;
                    if n == 0 {
                        break;
                    }
                    hasher.update(&buf[..n]);
                    left -= n as u64;
                }
                file = tokio::fs::OpenOptions::new().append(true).open(dest).await.map_err(RemoteError::other)?;
                size = have;
            } else {
                file = tokio::fs::File::create(dest).await.map_err(RemoteError::other)?;
                size = 0;
            }
            let wanted = resp.headers().get("x-sha256").and_then(|v| v.to_str().ok()).map(|s| s.to_ascii_lowercase());
            let mut stream = resp.bytes_stream();
            let mut cut = None;
            while let Some(chunk) = stream.next().await {
                match chunk {
                    Ok(b) => {
                        hasher.update(&b);
                        size += b.len() as u64;
                        file.write_all(&b).await.map_err(RemoteError::other)?;
                    }
                    Err(e) => {
                        cut = Some(e);
                        break;
                    }
                }
            }
            file.flush().await.map_err(RemoteError::other)?;
            drop(file);
            if let Some(e) = cut {
                // Keep what arrived and ask for the rest.
                broken += 1;
                if broken >= 4 {
                    return Err(RemoteError::Other(format!("the download was interrupted: {e}")));
                }
                have = size;
                continue;
            }
            let got = hex(&hasher.finalize());
            match wanted {
                Some(w) if w != got => {
                    // A partial file left from an older version of the file ends up here.
                    restarts += 1;
                    if resuming && restarts < 2 {
                        have = 0;
                        continue;
                    }
                    return Err(RemoteError::Other("the download did not match the server's checksum".into()));
                }
                _ => return Ok(Downloaded { size, hash: got }),
            }
        }
    }

    async fn upload(&self, library: &str, target: UploadTarget<'_>, src: &Path, mtime_ns: Option<i64>) -> RemoteResult<RemoteItem> {
        let (size, sha) = {
            let p = src.to_path_buf();
            tokio::task::spawn_blocking(move || crate::hashing::hash_file(HashKind::Sha256, &p))
                .await
                .map_err(RemoteError::other)?
                .map_err(RemoteError::other)?
        };
        let mut body = json!({"size": size, "sha256": sha});
        if let Some(m) = mtime_ns.and_then(format_time) {
            body["modified"] = Value::String(m);
        }
        match target {
            UploadTarget::New { parent_id, name } => {
                body["parent"] = json!(Self::node(library, parent_id));
                body["name"] = json!(name);
            }
            UploadTarget::Replace { item_id, etag } => {
                body["doc"] = json!(item_id);
                // A file with no revision yet is replaced with no base; "" is refused.
                if let Some(e) = etag.filter(|e| !e.is_empty()) {
                    body["base"] = json!(e);
                }
            }
        }
        let run = self.run_id();
        let start_url = self.url(&["api", "uploads"]);
        // Not tried again after a lost answer (that could leave sessions behind); a connection that
        // could not be made is, since nothing was sent.
        let started = self
            .send_raw(false, |c| c.post(start_url.clone()).header("X-Sync-Run", run.as_str()).json(&body))
            .await
            .map_err(|f| f.error)?;
        let v: Value = started.json().await.map_err(RemoteError::other)?;
        let session = v["id"].as_str().ok_or_else(|| RemoteError::Other("the server gave no upload id".into()))?.to_string();
        let mut received = v["received"].as_u64().unwrap_or(0);

        let finish_url = self.url(&["api", "uploads", &session, "finish"]);
        let mut finished = None;
        for _ in 0..3 {
            self.send_chunks(&session, src, size, received).await?;
            match self.send_raw(false, |c| c.post(finish_url.clone()).header("X-Sync-Run", run.as_str())).await {
                Ok(r) => {
                    finished = Some(r.json::<Value>().await.map_err(RemoteError::other)?);
                    break;
                }
                Err(f) if f.status == 409 && f.name == "incomplete" => received = self.upload_received(&session).await?,
                Err(f) => return Err(f.error),
            }
        }
        let done = finished.ok_or_else(|| RemoteError::Other("the upload did not complete".into()))?;
        let id = match target {
            UploadTarget::Replace { item_id, .. } => item_id.to_string(),
            UploadTarget::New { .. } => done["id"].as_str().ok_or_else(|| RemoteError::Other("the server gave no file id".into()))?.to_string(),
        };
        let mut item = self.item(library, &id).await?;
        if item.hash.is_none() {
            item.hash = Some(sha);
        }
        Ok(item)
    }

    async fn create_folder(&self, library: &str, parent_id: &str, name: &str) -> RemoteResult<RemoteItem> {
        let url = self.lib_url(library, &["items", Self::node(library, parent_id), "folders"]);
        let run = self.run_id();
        let resp = self.send(|c| c.post(url.clone()).header("X-Sync-Run", run.as_str()).json(&json!({"name": name}))).await?;
        let v: Value = resp.json().await.map_err(RemoteError::other)?;
        item_of(&v, library).ok_or_else(|| RemoteError::Other("the server's answer was not an item".into()))
    }

    async fn delete(&self, library: &str, item_id: &str, etag: Option<&str>) -> RemoteResult<()> {
        let version = match etag.filter(|e| !e.is_empty()) {
            Some(e) => e.to_string(),
            None => self.item(library, item_id).await?.etag.unwrap_or_default(),
        };
        let mut url = self.lib_url(library, &["items", item_id]);
        url.query_pairs_mut().append_pair("version", &version);
        let run = self.run_id();
        self.send(|c| c.delete(url.clone()).header("X-Sync-Run", run.as_str())).await?;
        Ok(())
    }

    async fn move_item(&self, library: &str, item_id: &str, new_parent_id: Option<&str>, new_name: Option<&str>) -> RemoteResult<RemoteItem> {
        let current = self.item(library, item_id).await?;
        let mut body = json!({"version": current.etag.unwrap_or_default()});
        if let Some(p) = new_parent_id {
            body["parent"] = json!(Self::node(library, p));
        }
        if let Some(n) = new_name {
            body["name"] = json!(n);
        }
        let url = self.lib_url(library, &["items", item_id]);
        let run = self.run_id();
        let resp = self.send(|c| c.patch(url.clone()).header("X-Sync-Run", run.as_str()).json(&body)).await?;
        let v: Value = resp.json().await.map_err(RemoteError::other)?;
        item_of(&v, library).ok_or_else(|| RemoteError::Other("the server's answer was not an item".into()))
    }

    async fn child(&self, library: &str, parent_id: &str, name: &str) -> RemoteResult<Option<RemoteItem>> {
        let mut url = self.lib_url(library, &["items", Self::node(library, parent_id), "child"]);
        url.query_pairs_mut().append_pair("name", name);
        match self.get_json(url).await {
            Ok(v) => Ok(item_of(&v, library)),
            Err(RemoteError::NotFound(_)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    async fn item(&self, library: &str, item_id: &str) -> RemoteResult<RemoteItem> {
        let url = self.lib_url(library, &["items", Self::node(library, item_id)]);
        let v = self.get_json(url).await?;
        item_of(&v, library).ok_or_else(|| RemoteError::Other("the server's answer was not an item".into()))
    }

    async fn permissions(&self, library: &str, item_ids: &[String]) -> RemoteResult<Vec<(String, RemoteResult<Vec<Permission>>)>> {
        let url = self.lib_url(library, &["permissions"]);
        let mut out = Vec::new();
        for group in item_ids.chunks(20) {
            let resp = self.send(|c| c.post(url.clone()).json(&json!({"ids": group}))).await?;
            let v: Value = resp.json().await.map_err(RemoteError::other)?;
            for (asked, r) in group.iter().zip(v["results"].as_array().into_iter().flatten()) {
                if r["error"].is_string() {
                    out.push((asked.clone(), Err(RemoteError::NotFound(asked.clone()))));
                    continue;
                }
                let perms = r["permissions"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|p| {
                        let kind = match p["kind"].as_str() {
                            Some("user") => PrincipalKind::User,
                            Some("group") => PrincipalKind::Group,
                            Some("link") => PrincipalKind::Link,
                            _ => PrincipalKind::Unknown,
                        };
                        Permission {
                            perm_id: p["id"].as_str().unwrap_or_default().to_string(),
                            kind,
                            principal_id: p["id"].as_str().map(String::from),
                            name: p["name"].as_str().unwrap_or_default().to_string(),
                            email: p["email"].as_str().map(String::from),
                            login: None,
                            roles: p["roles"].as_array().into_iter().flatten().filter_map(|r| r.as_str().map(String::from)).collect(),
                            link_scope: None,
                            via_link: kind == PrincipalKind::Link,
                        }
                    })
                    .collect();
                out.push((asked.clone(), Ok(perms)));
            }
        }
        Ok(out)
    }

    async fn identity(&self) -> RemoteResult<Identity> {
        let v = self.get_json(self.url(&["api", "sync", "v1", "me"])).await?;
        Ok(Identity {
            user_id: v["id"].as_str().unwrap_or_default().to_string(),
            name: v["name"].as_str().unwrap_or_default().to_string(),
            groups: v["groups"].as_array().map(|a| a.iter().filter_map(|g| g["id"].as_str().map(String::from)).collect()),
        })
    }

    async fn children(&self, library: &str, parent_id: &str) -> RemoteResult<Vec<RemoteItem>> {
        let id = Self::node(library, parent_id);
        let mut out = Vec::new();
        let mut page: Option<String> = None;
        loop {
            let mut url = self.lib_url(library, &["items", id, "children"]);
            if let Some(p) = &page {
                url.query_pairs_mut().append_pair("page", p);
            }
            let v = self.get_json(url).await?;
            out.extend(v["items"].as_array().into_iter().flatten().filter_map(|i| item_of(i, library)));
            match v["next"].as_str() {
                Some(n) => page = Some(n.to_string()),
                None => return Ok(out),
            }
        }
    }

    async fn end_run(&self) -> RemoteResult<()> {
        ShareCraftRemote::end_run(self).await
    }
}
