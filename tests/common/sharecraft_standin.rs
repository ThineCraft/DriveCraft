//! A small stand-in for a ShareCraft server, built on wiremock. It keeps one library in
//! memory and answers the routes of the sync interface that DriveCraft uses. Enough for
//! the connector and engine tests; it is not a second server.
#![allow(dead_code)]

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use wiremock::{MockServer, Request, Respond, ResponseTemplate};

pub const KEY: &str = "scd_testkey";
pub const LIBRARY: &str = "11111111-1111-4111-8111-111111111111";

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Plain,
    NoAccess,
    Relist,
}

struct Node {
    parent: String,
    name: String,
    folder: bool,
    content: Vec<u8>,
    rev: u64,
    modified: String,
    deleted: bool,
    no_access: bool,
    live: bool,
    /// Left out of listings and change lists (reached only through something below it).
    hidden: bool,
    unavailable: Option<String>,
}

struct Fault {
    contains: String,
    skip: usize,
    times: usize,
    status: u16,
    body: Value,
    retry_after: Option<u64>,
}

struct Up {
    parent: Option<String>,
    name: Option<String>,
    doc: Option<String>,
    size: usize,
    sha: String,
    modified: Option<String>,
    data: Vec<u8>,
}

struct St {
    nodes: HashMap<String, Node>,
    seq: u64,
    log: Vec<(u64, String, Kind)>,
    next: u64,
    page_size: usize,
    change_cap: usize,
    floor: u64,
    epoch: u64,
    revoked: bool,
    key_delete_delay: Option<std::time::Duration>,
    revoke_on_content: bool,
    faults: Vec<Fault>,
    requests: Vec<String>,
    listing_starts: u64,
    uploads: HashMap<String, Up>,
    upload_starts: Vec<Value>,
    put_offsets: Vec<u64>,
    write_runs: Vec<String>,
    ended: Vec<String>,
    ranges: Vec<String>,
    cut: Option<(usize, u16)>,
    tamper: bool,
    sync_off: bool,
    deny_next: bool,
    codes: HashMap<String, String>,
    code_seq: u64,
    devices: Vec<String>,
    /// What the library list answers, when a test wants its own (one page).
    libraries: Option<Vec<Value>>,
}

pub struct FakeShareCraft {
    pub server: MockServer,
    st: Arc<Mutex<St>>,
}

fn sha_hex(b: &[u8]) -> String {
    Sha256::digest(b).iter().map(|x| format!("{x:02x}")).collect()
}

fn stamp(n: u64) -> String {
    let ns = 1_700_000_000_000_000_000i128 + n as i128 * 1_000_000_000;
    time::OffsetDateTime::from_unix_timestamp_nanos(ns)
        .unwrap()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap()
}

impl St {
    fn touch(&mut self, id: &str, kind: Kind) {
        self.seq += 1;
        self.log.push((self.seq, id.to_string(), kind));
    }

    fn child(&self, parent: &str, name: &str) -> Option<String> {
        self.nodes
            .iter()
            .find(|(_, n)| !n.deleted && n.parent == parent && n.name.eq_ignore_ascii_case(name))
            .map(|(id, _)| id.clone())
    }

    fn resolve(&self, path: &str) -> Option<String> {
        let mut cur = LIBRARY.to_string();
        for seg in path.split('/').filter(|s| !s.is_empty()) {
            cur = self.child(&cur, seg)?;
        }
        Some(cur)
    }

    fn make(&mut self, parent: &str, name: &str, folder: bool, content: Vec<u8>, modified: Option<String>) -> String {
        self.next += 1;
        let id = format!("00000000-0000-4000-8000-{:012}", self.next);
        self.seq += 1;
        let n = Node {
            parent: parent.to_string(),
            name: name.to_string(),
            folder,
            rev: if folder || content.is_empty() { 0 } else { self.next + 1000 },
            content,
            modified: modified.unwrap_or_else(|| stamp(self.seq)),
            deleted: false,
            no_access: false,
            live: false,
            hidden: false,
            unavailable: None,
        };
        self.nodes.insert(id.clone(), n);
        self.log.push((self.seq, id.clone(), Kind::Plain));
        id
    }

    fn ensure_dirs(&mut self, path: &str) -> String {
        let mut cur = LIBRARY.to_string();
        for seg in path.split('/').filter(|s| !s.is_empty()) {
            cur = match self.child(&cur, seg) {
                Some(id) => id,
                None => self.make(&cur.clone(), seg, true, vec![], None),
            };
        }
        cur
    }

    fn set_content(&mut self, id: &str, content: Vec<u8>, modified: Option<String>) {
        self.next += 1;
        let rev = self.next + 1000;
        self.seq += 1;
        let stamp = modified.unwrap_or_else(|| stamp(self.seq));
        let n = self.nodes.get_mut(id).unwrap();
        n.content = content;
        n.rev = rev;
        n.modified = stamp;
        self.log.push((self.seq, id.to_string(), Kind::Plain));
    }

    fn open(&self, id: &str) -> Option<&Node> {
        self.nodes.get(id).filter(|n| !n.deleted && !n.no_access)
    }

    fn item_json(&self, id: &str, relist: bool) -> Value {
        if id == LIBRARY {
            return json!({"id": LIBRARY, "parent": LIBRARY, "name": "Documents", "kind": "folder", "size": 0,
                "modified": stamp(0), "version": self.seq.to_string(), "sha256": null, "own_permissions": false,
                "removed": false, "no_access": false, "relist": relist, "live": false, "unavailable": null});
        }
        let n = &self.nodes[id];
        json!({
            "id": id, "parent": n.parent, "name": n.name,
            "kind": if n.folder { "folder" } else { "file" },
            "size": if n.folder { 0 } else { n.content.len() },
            "modified": n.modified,
            "version": if n.folder { self.seq.to_string() } else if n.rev == 0 { String::new() } else { format!("r{}", n.rev) },
            "sha256": if n.folder || n.content.is_empty() { Value::Null } else { Value::String(sha_hex(&n.content)) },
            "own_permissions": false, "removed": false, "no_access": false,
            "relist": relist && n.folder, "live": n.live, "unavailable": n.unavailable,
        })
    }

    fn version_of(&self, id: &str) -> String {
        let n = &self.nodes[id];
        if n.folder { self.seq.to_string() } else if n.rev == 0 { String::new() } else { format!("r{}", n.rev) }
    }

    /// The current state of one logged item: present, or one of the two bare answers.
    fn state_json(&self, id: &str, kind: Kind) -> Value {
        if id == LIBRARY {
            return self.item_json(LIBRARY, true);
        }
        match self.nodes.get(id) {
            None => json!({"id": id, "removed": true}),
            Some(n) if n.deleted => json!({"id": id, "removed": true}),
            Some(n) if n.no_access || kind == Kind::NoAccess => json!({"id": id, "removed": true, "no_access": true}),
            Some(_) => self.item_json(id, kind == Kind::Relist),
        }
    }

    /// Folders before what is inside them, as the full listing gives them.
    fn listing(&self) -> Vec<String> {
        let mut out = Vec::new();
        let mut queue = vec![LIBRARY.to_string()];
        while let Some(p) = queue.pop() {
            let mut kids: Vec<(&String, &Node)> = self
                .nodes
                .iter()
                .filter(|(_, n)| !n.deleted && !n.no_access && n.parent == p)
                .collect();
            kids.sort_by(|a, b| (!a.1.folder, a.1.name.to_lowercase()).cmp(&(!b.1.folder, b.1.name.to_lowercase())));
            for (id, n) in kids {
                if n.folder {
                    queue.insert(0, id.clone());
                }
                out.push(id.clone());
            }
        }
        out
    }
}

fn err(status: u16, name: &str) -> ResponseTemplate {
    ResponseTemplate::new(status).set_body_json(json!({"error": name}))
}

fn jr(status: u16, v: Value) -> ResponseTemplate {
    ResponseTemplate::new(status).set_body_json(v)
}

struct Handler(Arc<Mutex<St>>);

impl Respond for Handler {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        let mut st = self.0.lock().unwrap();
        handle(&mut st, req)
    }
}

fn query(req: &Request, key: &str) -> Option<String> {
    req.url.query_pairs().find(|(k, _)| k == key).map(|(_, v)| v.to_string())
}

fn header(req: &Request, name: &str) -> Option<String> {
    req.headers.get(name).and_then(|v| v.to_str().ok()).map(String::from)
}

fn handle(st: &mut St, req: &Request) -> ResponseTemplate {
    let path = req.url.path().to_string();
    let line = format!(
        "{} {}{}",
        req.method,
        path,
        req.url.query().map(|q| format!("?{q}")).unwrap_or_default()
    );
    st.requests.push(line.clone());
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let is_write = matches!(req.method.as_str(), "POST" | "PATCH" | "DELETE")
        && !path.ends_with("/permissions")
        && !path.contains("/runs/")
        && !path.ends_with("/keys/current");

    if !matches!(path.as_str(), "/api/sync/v1/server" | "/api/sync/v1/keys" | "/connect-device") {
        let ok = !st.revoked && header(req, "authorization").as_deref() == Some(&format!("Bearer {KEY}"));
        if !ok {
            return err(401, "not_signed_in");
        }
    }
    if let Some(i) = st.faults.iter().position(|f| line.contains(&f.contains) && f.times > 0) {
        if st.faults[i].skip > 0 {
            st.faults[i].skip -= 1;
        } else {
            st.faults[i].times -= 1;
            let f = &st.faults[i];
            let mut r = ResponseTemplate::new(f.status).set_body_json(f.body.clone());
            if let Some(s) = f.retry_after {
                r = r.insert_header("Retry-After", s.to_string().as_str());
            }
            return r;
        }
    }
    if is_write {
        if let Some(run) = header(req, "x-sync-run") {
            st.write_runs.push(run);
        } else if !path.starts_with("/api/uploads/") || path.ends_with("/finish") {
            st.write_runs.push(String::new());
        }
    }
    let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
    let m = req.method.as_str();

    match (m, segs.as_slice()) {
        ("GET", ["api", "sync", "v1", "server"]) => {
            jr(200, json!({"name": "ShareCraft", "versions": ["v1"], "sync": !st.sync_off, "connect": "/connect-device"}))
        }
        // The Allow page, with the person already signed in and always pressing Allow
        // (or Cancel, once, after `deny_next`). Like the real page it refuses a request
        // that is not from DriveCraft, and sends the browser to the loopback address.
        ("GET", ["connect-device"]) => {
            let redirect = query(req, "redirect").unwrap_or_default();
            let challenge = query(req, "challenge").unwrap_or_default();
            let device = query(req, "device").unwrap_or_default();
            let state = query(req, "state").unwrap_or_default();
            if !redirect.starts_with("http://127.0.0.1") || challenge.is_empty() || device.is_empty() {
                return ResponseTemplate::new(400).set_body_string("This is not a request from DriveCraft");
            }
            st.devices.push(device);
            let mut to = url::Url::parse(&redirect).unwrap();
            if st.deny_next {
                st.deny_next = false;
                to.query_pairs_mut().append_pair("error", "cancelled").append_pair("state", &state);
            } else {
                st.code_seq += 1;
                let code = format!("code-{}", st.code_seq);
                st.codes.insert(code.clone(), challenge);
                to.query_pairs_mut().append_pair("code", &code);
                if !state.is_empty() {
                    to.query_pairs_mut().append_pair("state", &state);
                }
            }
            ResponseTemplate::new(302).insert_header("Location", to.as_str())
        }
        ("POST", ["api", "sync", "v1", "keys"]) => {
            let code = body["code"].as_str().unwrap_or_default();
            let verifier = body["verifier"].as_str().unwrap_or_default();
            // A code works once, and a wrong verifier uses it up, as on the real server.
            let Some(challenge) = st.codes.remove(code) else { return err(400, "invalid_code") };
            let made = base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, Sha256::digest(verifier.as_bytes()));
            if made != challenge {
                return err(400, "invalid_code");
            }
            jr(200, json!({"key": KEY, "id": "key-1"}))
        }
        // A computer signing out removes its own key: after this every call with it is 401,
        // and so is a second call. Works while sync is off.
        ("DELETE", ["api", "sync", "v1", "keys", "current"]) => {
            st.revoked = true;
            let r = ResponseTemplate::new(204);
            match st.key_delete_delay {
                Some(d) => r.set_delay(d),
                None => r,
            }
        }
        ("GET", ["api", "sync", "v1", "me"]) => {
            jr(200, json!({"id": "u1", "name": "Tester", "email": "t@example.com", "groups": [{"id": "g1", "name": "Team"}]}))
        }
        ("GET", ["api", "sync", "v1", "libraries"]) if st.libraries.is_some() => {
            jr(200, json!({"libraries": st.libraries.clone().unwrap(), "next": null}))
        }
        ("GET", ["api", "sync", "v1", "libraries"]) => {
            // Two pages of one library each, so that paging is exercised.
            let after = query(req, "after");
            let lib = |id: &str, name: &str, ro: bool| {
                json!({"id": id, "site": {"id": "s1", "name": "Main"}, "name": name, "kind": "sharecraft",
                    "read_only": ro, "on_demand": false, "size": 10, "files": 2, "role": "editor"})
            };
            match after.as_deref() {
                None => jr(200, json!({"libraries": [lib(LIBRARY, "Documents", false)], "next": "lib2"})),
                _ => jr(200, json!({"libraries": [lib("22222222-2222-4222-8222-222222222222", "Archive", true)], "next": null})),
            }
        }
        ("GET", ["api", "sync", "v1", "libraries", lib, "changes"]) if *lib == LIBRARY => changes(st, req),
        ("GET", ["api", "sync", "v1", "libraries", _, "items", id]) => match st.open(id).map(|_| ()).or((*id == LIBRARY).then_some(())) {
            Some(()) => jr(200, st.item_json(id, false)),
            None => err(404, "not_found"),
        },
        ("GET", ["api", "sync", "v1", "libraries", _, "items", id, "children"]) => {
            if *id != LIBRARY && !st.open(id).is_some_and(|n| n.folder) {
                return err(404, "not_found");
            }
            let mut kids: Vec<String> = st
                .nodes
                .iter()
                .filter(|(_, n)| !n.deleted && !n.no_access && n.parent == *id)
                .map(|(i, _)| i.clone())
                .collect();
            kids.sort_by_key(|i| (!st.nodes[i].folder, st.nodes[i].name.to_lowercase()));
            jr(200, json!({"items": kids.iter().map(|k| st.item_json(k, false)).collect::<Vec<_>>(), "next": null}))
        }
        ("GET", ["api", "sync", "v1", "libraries", _, "items", id, "child"]) => {
            let name = query(req, "name").unwrap_or_default();
            match st.child(id, &name).filter(|c| st.open(c).is_some()) {
                Some(c) => jr(200, st.item_json(&c, false)),
                None => err(404, "not_found"),
            }
        }
        ("GET", ["api", "sync", "v1", "libraries", _, "items", id, "content"]) => {
            if st.revoke_on_content {
                st.revoked = true;
                return err(401, "not_signed_in");
            }
            let Some(n) = st.open(id).filter(|n| !n.folder) else { return err(404, "not_found") };
            if let Some(why) = n.unavailable.clone() {
                return jr(503, json!({"error": "unavailable", "reason": why}));
            }
            let sha = if st.tamper { "0".repeat(64) } else { sha_hex(&n.content) };
            let version = format!("r{}", n.rev);
            match header(req, "range") {
                Some(r) => {
                    st.ranges.push(r.clone());
                    let start: usize = r.trim_start_matches("bytes=").split('-').next().and_then(|s| s.parse().ok()).unwrap_or(0);
                    let n = &st.nodes[*id];
                    if start >= n.content.len() {
                        return ResponseTemplate::new(416);
                    }
                    ResponseTemplate::new(206)
                        .insert_header("X-Sha256", sha.as_str())
                        .insert_header("X-Version", version.as_str())
                        .insert_header(
                            "Content-Range",
                            format!("bytes {}-{}/{}", start, n.content.len() - 1, n.content.len()).as_str(),
                        )
                        .set_body_bytes(n.content[start..].to_vec())
                }
                None => ResponseTemplate::new(200)
                    .insert_header("X-Sha256", sha.as_str())
                    .insert_header("X-Version", version.as_str())
                    .set_body_bytes(n.content.clone()),
            }
        }
        ("POST", ["api", "sync", "v1", "libraries", _, "items", id, "folders"]) => {
            if *id != LIBRARY && !st.open(id).is_some_and(|n| n.folder) {
                return err(404, "not_found");
            }
            let name = body["name"].as_str().unwrap_or_default().to_string();
            match st.child(id, &name) {
                Some(c) if st.nodes[&c].folder => jr(200, st.item_json(&c, false)),
                Some(_) => jr(409, json!({"error": "name_taken"})),
                None => {
                    let c = st.make(id, &name, true, vec![], None);
                    jr(201, st.item_json(&c, false))
                }
            }
        }
        ("PATCH", ["api", "sync", "v1", "libraries", _, "items", id]) => {
            if st.open(id).is_none() {
                return err(404, "not_found");
            }
            if body["version"].as_str() != Some(st.version_of(id).as_str()) && !st.nodes[*id].folder {
                return err(409, "stale_version");
            }
            if let Some(name) = body["name"].as_str() {
                let parent = body["parent"].as_str().unwrap_or(&st.nodes[*id].parent).to_string();
                if st.child(&parent, name).is_some_and(|c| c != *id) {
                    return err(409, "name_taken");
                }
            }
            let n = st.nodes.get_mut(*id).unwrap();
            if let Some(name) = body["name"].as_str() {
                n.name = name.to_string();
            }
            if let Some(p) = body["parent"].as_str() {
                n.parent = p.to_string();
            }
            st.touch(id, Kind::Plain);
            jr(200, st.item_json(id, false))
        }
        ("DELETE", ["api", "sync", "v1", "libraries", _, "items", id]) => {
            if st.open(id).is_none() {
                return err(404, "not_found");
            }
            match query(req, "version") {
                None => return err(422, "invalid_request"),
                Some(v) if !st.nodes[*id].folder && v != st.version_of(id) => return err(409, "stale_version"),
                _ => {}
            }
            remove_tree(st, id, true);
            ResponseTemplate::new(204)
        }
        ("POST", ["api", "sync", "v1", "libraries", _, "permissions"]) => {
            let results: Vec<Value> = body["ids"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .iter()
                .map(|i| json!({"id": i, "permissions": [{"kind": "user", "id": "u1", "name": "Tester", "email": null, "roles": ["editor"]}]}))
                .collect();
            jr(200, json!({"results": results}))
        }
        ("POST", ["api", "sync", "v1", "runs", id, "end"]) => {
            st.ended.push(id.to_string());
            ResponseTemplate::new(204)
        }
        ("POST", ["api", "uploads"]) => {
            st.upload_starts.push(body.clone());
            let size = body["size"].as_u64().unwrap_or(0) as usize;
            let doc = body["doc"].as_str().map(String::from);
            if let Some(d) = &doc {
                let Some(n) = st.open(d) else { return err(404, "not_found") };
                if n.live {
                    return err(409, "being_edited");
                }
                if body["base"].as_str() != Some(format!("r{}", n.rev).as_str()) && n.rev != 0 {
                    return jr(409, json!({"current": format!("r{}", n.rev)}));
                }
            } else if body.get("base").is_some() {
                return err(400, "bad_request");
            }
            st.next += 1;
            let id = format!("up{}", st.next);
            st.uploads.insert(
                id.clone(),
                Up {
                    parent: body["parent"].as_str().map(String::from),
                    name: body["name"].as_str().map(String::from),
                    doc,
                    size,
                    sha: body["sha256"].as_str().unwrap_or_default().to_string(),
                    modified: body["modified"].as_str().map(String::from),
                    data: vec![],
                },
            );
            jr(201, json!({"id": id, "size": size, "received": 0}))
        }
        ("GET", ["api", "uploads", id]) => match st.uploads.get(*id) {
            Some(u) => jr(200, json!({"id": id, "size": u.size, "received": u.data.len()})),
            None => err(404, "not_found"),
        },
        ("PUT", ["api", "uploads", id]) => {
            let range = header(req, "content-range").unwrap_or_default();
            let start: usize = range.trim_start_matches("bytes ").split('-').next().and_then(|s| s.parse().ok()).unwrap_or(usize::MAX);
            let cut = st.cut.take();
            let Some(u) = st.uploads.get_mut(*id) else { return err(404, "not_found") };
            if start != u.data.len() {
                return jr(409, json!({"error": "wrong_offset", "expected": u.data.len()}));
            }
            st.put_offsets.push(start as u64);
            let u = st.uploads.get_mut(*id).unwrap();
            if let Some((keep, status)) = cut {
                u.data.extend_from_slice(&req.body[..keep.min(req.body.len())]);
                return ResponseTemplate::new(status);
            }
            u.data.extend_from_slice(&req.body);
            jr(200, json!({"received": u.data.len()}))
        }
        ("POST", ["api", "uploads", id, "finish"]) => finish(st, id),
        ("DELETE", ["api", "uploads", id]) => {
            st.uploads.remove(*id);
            ResponseTemplate::new(204)
        }
        _ => err(404, "not_found"),
    }
}

fn finish(st: &mut St, id: &str) -> ResponseTemplate {
    let Some(u) = st.uploads.get(id) else { return err(404, "not_found") };
    if u.data.len() < u.size {
        return jr(409, json!({"error": "incomplete", "received": u.data.len()}));
    }
    if sha_hex(&u.data) != u.sha {
        return err(422, "checksum_mismatch");
    }
    let (parent, name, doc, data, modified) = (u.parent.clone(), u.name.clone(), u.doc.clone(), u.data.clone(), u.modified.clone());
    st.uploads.remove(id);
    match doc {
        Some(d) => {
            if st.open(&d).is_some_and(|n| n.live) {
                return err(409, "being_edited");
            }
            let changed = st.nodes[&d].content != data;
            if changed {
                st.set_content(&d, data, modified);
            }
            jr(200, json!({"revision": format!("r{}", st.nodes[&d].rev), "changed": changed}))
        }
        None => {
            let (parent, name) = (parent.unwrap(), name.unwrap());
            if st.child(&parent, &name).is_some() {
                return jr(409, json!({"error": "name_taken", "suggested": format!("{name} (2)")}));
            }
            let nid = st.make(&parent, &name, false, data, modified);
            jr(201, json!({"id": nid, "name": name, "editor": null, "access": "editor", "renamed": null}))
        }
    }
}

fn changes(st: &mut St, req: &Request) -> ResponseTemplate {
    let after = query(req, "after");
    let page = query(req, "page");
    match (after, page) {
        (Some(b), _) => {
            let Some(n) = b.strip_prefix('b').and_then(|n| n.parse::<u64>().ok()) else {
                return err(422, "invalid_request");
            };
            if n < st.floor {
                return err(410, "start_again");
            }
            let mut latest: HashMap<&String, (u64, Kind)> = HashMap::new();
            for (seq, id, kind) in st.log.iter().filter(|e| e.0 > n) {
                let e = latest.entry(id).or_insert((*seq, *kind));
                if *seq >= e.0 {
                    *e = (*seq, if *kind == Kind::Plain && e.1 == Kind::Relist { Kind::Relist } else { *kind });
                }
            }
            let mut ordered: Vec<(&String, (u64, Kind))> = latest.into_iter().collect();
            ordered.sort_by_key(|(_, (s, _))| *s);
            let truncated = ordered.len() > st.change_cap;
            ordered.truncate(st.change_cap);
            let mark = if truncated { ordered.last().map(|(_, (s, _))| *s).unwrap_or(st.seq) } else { st.seq };
            let items: Vec<Value> = ordered
                .iter()
                .filter(|(id, _)| st.nodes.get(*id).is_none_or(|n| !n.hidden))
                .map(|(id, (_, k))| st.state_json(id, *k))
                .collect();
            jr(200, json!({"items": items, "next": null, "bookmark": format!("b{mark}")}))
        }
        (None, token) => {
            let offset = match token {
                None => {
                    st.listing_starts += 1;
                    0
                }
                Some(t) => {
                    let Some((epoch, off)) = t.strip_prefix('p').and_then(|t| t.split_once('.')) else {
                        return err(422, "invalid_request");
                    };
                    // The server never answers 410 to a page token; only a bookmark below the floor.
                    if epoch.parse::<u64>().is_err() {
                        return err(422, "invalid_request");
                    }
                    off.parse::<usize>().unwrap_or(0)
                }
            };
            let all = st.listing();
            let end = (offset + st.page_size).min(all.len());
            let items: Vec<Value> = all[offset.min(all.len())..end].iter().map(|id| st.item_json(id, false)).collect();
            if end >= all.len() {
                jr(200, json!({"items": items, "next": null, "bookmark": format!("b{}", st.seq)}))
            } else {
                jr(200, json!({"items": items, "next": format!("p{}.{}", st.epoch, end), "bookmark": null}))
            }
        }
    }
}

fn remove_tree(st: &mut St, id: &str, log: bool) {
    let kids: Vec<String> = st.nodes.iter().filter(|(_, n)| !n.deleted && n.parent == id).map(|(i, _)| i.clone()).collect();
    for k in kids {
        remove_tree(st, &k, log);
    }
    st.nodes.get_mut(id).unwrap().deleted = true;
    if log {
        st.touch(id, Kind::Plain);
    }
}

impl FakeShareCraft {
    pub async fn start() -> Self {
        let server = MockServer::start().await;
        let mut nodes = HashMap::new();
        nodes.insert(
            LIBRARY.to_string(),
            Node {
                parent: String::new(),
                name: "Documents".into(),
                folder: true,
                content: vec![],
                rev: 0,
                modified: stamp(0),
                deleted: false,
                no_access: false,
                live: false,
                hidden: false,
                unavailable: None,
            },
        );
        let st = Arc::new(Mutex::new(St {
            nodes,
            seq: 0,
            log: vec![],
            next: 0,
            page_size: 500,
            change_cap: 500,
            floor: 0,
            epoch: 1,
            revoked: false,
            key_delete_delay: None,
            revoke_on_content: false,
            faults: vec![],
            requests: vec![],
            listing_starts: 0,
            uploads: HashMap::new(),
            upload_starts: vec![],
            put_offsets: vec![],
            write_runs: vec![],
            ended: vec![],
            ranges: vec![],
            cut: None,
            tamper: false,
            sync_off: false,
            deny_next: false,
            codes: HashMap::new(),
            code_seq: 0,
            devices: vec![],
            libraries: None,
        }));
        wiremock::Mock::given(wiremock::matchers::any())
            .respond_with(Handler(st.clone()))
            .mount(&server)
            .await;
        Self { server, st }
    }

    /// Make the library list answer these (`lib(...)` builds one), all on one page.
    pub fn set_libraries(&self, libs: Vec<Value>) {
        self.with(|st| st.libraries = Some(libs));
    }

    pub fn url(&self) -> url::Url {
        url::Url::parse(&self.server.uri()).unwrap()
    }

    fn with<T>(&self, f: impl FnOnce(&mut St) -> T) -> T {
        f(&mut self.st.lock().unwrap())
    }

    // ---- what is on the server ----

    pub fn put(&self, path: &str, content: &[u8]) -> String {
        self.with(|st| {
            let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
            let parent = st.ensure_dirs(dir);
            match st.child(&parent, name) {
                Some(id) => {
                    st.set_content(&id, content.to_vec(), None);
                    id
                }
                None => st.make(&parent, name, false, content.to_vec(), None),
            }
        })
    }

    pub fn mkdir(&self, path: &str) -> String {
        self.with(|st| st.ensure_dirs(path))
    }

    pub fn id_of(&self, path: &str) -> Option<String> {
        self.with(|st| st.resolve(path))
    }

    pub fn read(&self, path: &str) -> Option<Vec<u8>> {
        self.with(|st| st.resolve(path).map(|id| st.nodes[&id].content.clone()))
    }

    pub fn exists(&self, path: &str) -> bool {
        self.with(|st| st.resolve(path).is_some())
    }

    pub fn rename(&self, from: &str, to: &str) {
        self.with(|st| {
            let id = st.resolve(from).expect("source");
            let (dir, name) = to.rsplit_once('/').unwrap_or(("", to));
            let parent = st.ensure_dirs(dir);
            let n = st.nodes.get_mut(&id).unwrap();
            n.parent = parent;
            n.name = name.to_string();
            st.touch(&id, Kind::Plain);
        })
    }

    pub fn remove(&self, path: &str) {
        self.with(|st| {
            let id = st.resolve(path).expect("item");
            remove_tree(st, &id, true);
        })
    }

    /// Gone without a word in the change list, as when a bookmark has aged out.
    pub fn remove_silently(&self, path: &str) {
        self.with(|st| {
            let id = st.resolve(path).expect("item");
            remove_tree(st, &id, false);
        })
    }

    pub fn lose_access(&self, path: &str) {
        self.with(|st| {
            let id = st.resolve(path).expect("item");
            st.nodes.get_mut(&id).unwrap().no_access = true;
            st.touch(&id, Kind::NoAccess);
        })
    }

    pub fn relist_root(&self) {
        self.with(|st| st.touch(LIBRARY, Kind::Relist))
    }

    /// The server asks for this folder to be listed again, as it does for the root.
    pub fn relist_folder(&self, path: &str) {
        self.with(|st| {
            let id = st.resolve(path).expect("folder");
            st.touch(&id, Kind::Relist)
        })
    }

    pub fn set_live(&self, path: &str, live: bool) {
        self.with(|st| {
            let id = st.resolve(path).expect("item");
            st.nodes.get_mut(&id).unwrap().live = live;
            // Like the real server: a session starting is in the feed, one ending is not.
            if live {
                st.touch(&id, Kind::Plain);
            }
        })
    }

    /// A folder the person reaches only through something below it: a full listing names it
    /// as an ordinary folder, a bookmark read leaves it out, and it can be read by its id.
    pub fn hide_from_feed(&self, path: &str) {
        self.with(|st| {
            let id = st.resolve(path).expect("folder");
            st.nodes.get_mut(&id).unwrap().hidden = true;
        })
    }

    // ---- how the server behaves ----

    pub fn set_page_size(&self, n: usize) {
        self.with(|st| st.page_size = n)
    }

    pub fn set_change_cap(&self, n: usize) {
        self.with(|st| st.change_cap = n)
    }

    /// Every bookmark given so far is too old.
    pub fn expire_bookmarks(&self) {
        self.with(|st| st.floor = st.seq + 1)
    }

    /// Every page token of a listing in progress is no longer good.
    pub fn expire_listings(&self) {
        self.with(|st| st.epoch += 1)
    }

    /// Desktop sync is switched off on the server.
    pub fn set_sync(&self, on: bool) {
        self.with(|st| st.sync_off = !on)
    }

    /// The next visit to the Allow page is a press of Cancel.
    pub fn deny_next(&self) {
        self.with(|st| st.deny_next = true)
    }

    /// The device names the Allow page was asked about.
    pub fn devices(&self) -> Vec<String> {
        self.with(|st| st.devices.clone())
    }

    /// Answers DELETE keys/current only after this long.
    pub fn delay_key_removal(&self, d: std::time::Duration) {
        self.with(|st| st.key_delete_delay = Some(d))
    }

    pub fn revoke_key(&self) {
        self.with(|st| st.revoked = true)
    }

    pub fn revoke_key_on_content(&self) {
        self.with(|st| st.revoke_on_content = true)
    }

    /// The `skip`th request after this one whose "METHOD path?query" contains `contains`
    /// is answered `status` with `body` (`times` requests in a row).
    pub fn fault(&self, contains: &str, skip: usize, times: usize, status: u16, body: Value) {
        self.with(|st| st.faults.push(Fault { contains: contains.into(), skip, times, status, body, retry_after: None }))
    }

    pub fn throttle_once(&self, contains: &str, wait_secs: u64) {
        self.with(|st| {
            st.faults.push(Fault {
                contains: contains.into(),
                skip: 0,
                times: 1,
                status: 429,
                body: json!({"error": "too_many_requests", "retry_after": wait_secs}),
                retry_after: Some(wait_secs),
            })
        })
    }

    /// The next chunk sent keeps only its first `keep` bytes, and is answered `status`.
    pub fn cut_next_chunk(&self, keep: usize, status: u16) {
        self.with(|st| st.cut = Some((keep, status)))
    }

    pub fn tamper_sha(&self, on: bool) {
        self.with(|st| st.tamper = on)
    }

    // ---- what the server saw ----

    pub fn requests(&self) -> Vec<String> {
        self.with(|st| st.requests.clone())
    }

    pub fn count_requests(&self, contains: &str) -> usize {
        self.with(|st| st.requests.iter().filter(|r| r.contains(contains)).count())
    }

    pub fn listing_starts(&self) -> u64 {
        self.with(|st| st.listing_starts)
    }

    pub fn upload_starts(&self) -> Vec<Value> {
        self.with(|st| st.upload_starts.clone())
    }

    pub fn put_offsets(&self) -> Vec<u64> {
        self.with(|st| st.put_offsets.clone())
    }

    pub fn write_runs(&self) -> Vec<String> {
        self.with(|st| st.write_runs.clone())
    }

    pub fn ended_runs(&self) -> Vec<String> {
        self.with(|st| st.ended.clone())
    }

    pub fn ranges(&self) -> Vec<String> {
        self.with(|st| st.ranges.clone())
    }

    pub fn version_of(&self, path: &str) -> String {
        self.with(|st| {
            let id = st.resolve(path).expect("item");
            st.version_of(&id)
        })
    }
}
