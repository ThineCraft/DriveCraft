//! The synchronization engine.
//!
//! One run does three things in order:
//!
//! 1. Pull the server's change feed into the catalog.
//! 2. Bring the local folder in line with the server (Sync and Archive).
//! 3. Send local changes to the server (Sync), or upload a disk source (Ingest).
//!
//! Archive never calls anything that changes the server. Ingest never writes to the
//! source folder. Both rules hold by construction: the code paths that write are
//! simply not reached in those modes.

use crate::catalog::{Catalog, Connection, LocalRow, Mode};
use crate::problems::{self, Kind, Problem};
use crate::paths::{self, child_rel, depth, file_name_rel, join_rel, parent_rel};
use crate::pipe::Holds;
use crate::hashing::hash_file;
use crate::remote::{Downloaded, ItemKind, Remote, RemoteError, RemoteItem, UploadTarget};
use crate::site::Service;
use anyhow::{bail, Context, Result};
use futures_util::StreamExt;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

#[derive(Clone, Debug)]
pub struct Options {
    /// Report what would happen without changing files here or on the server.
    pub dry_run: bool,
    /// Allow a run to delete more than `max_deletes` items on the server.
    pub confirm_deletes: bool,
    pub max_deletes: usize,
    pub concurrency: usize,
    /// Ingest: upload a new version when a source file changed after it was ingested.
    pub ingest_update: bool,
    /// Where to unpack a seed. When set, a connection that has never been scanned
    /// looks for a seed in the library before doing a full scan.
    pub seed_dir: Option<PathBuf>,
    /// Only fetch again what was edited live and has been closed: nothing else is
    /// compared, brought down or sent.
    pub refresh_only: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            dry_run: false,
            confirm_deletes: false,
            max_deletes: 20,
            concurrency: 4,
            ingest_update: false,
            seed_dir: None,
            refresh_only: false,
        }
    }
}

#[derive(Debug, Default, Clone, serde::Serialize)]
pub struct Report {
    pub scanned: u64,
    pub downloaded: u64,
    pub uploaded: u64,
    pub adopted: u64,
    pub unchanged: u64,
    pub folders_created: u64,
    pub remote_folders_created: u64,
    pub renamed: u64,
    pub moved_remote: u64,
    pub deleted_local: u64,
    pub deleted_remote: u64,
    pub conflicts: u64,
    pub skipped: u64,
    pub failed: u64,
    pub held_deletes: u64,
    /// Items taken from a seed instead of a full scan.
    pub seeded: u64,
    /// Items the server would not let this person have, left alone on this run. Not a
    /// problem: they are parts of the library meant for other people.
    pub no_access: u64,
    pub long_paths: u64,
    pub bytes_down: u64,
    pub bytes_up: u64,
    /// Seconds spent reading the server's change feed.
    pub scan_secs: f64,
    /// Seconds spent bringing this computer in line with the server.
    pub apply_secs: f64,
    /// Seconds spent sending local changes, or ingesting.
    pub push_secs: f64,
    pub warnings: Vec<String>,
    /// What needs the user's attention, item by item. Also kept in the catalog.
    pub problems: Vec<Problem>,
}

impl Report {
    pub fn changes(&self) -> u64 {
        self.downloaded
            + self.uploaded
            + self.folders_created
            + self.remote_folders_created
            + self.renamed
            + self.moved_remote
            + self.deleted_local
            + self.deleted_remote
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Stat {
    pub(crate) size: u64,
    pub(crate) mtime_ns: i64,
    pub(crate) is_dir: bool,
}

pub(crate) fn stat(path: &Path) -> Option<Stat> {
    let m = std::fs::metadata(path).ok()?;
    let mtime_ns = m
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0);
    Some(Stat {
        size: m.len(),
        mtime_ns,
        is_dir: m.is_dir(),
    })
}

fn set_mtime(path: &Path, mtime_ns: i64) -> std::io::Result<()> {
    if mtime_ns <= 0 {
        return Ok(());
    }
    let t = std::time::UNIX_EPOCH + std::time::Duration::from_nanos(mtime_ns as u64);
    std::fs::File::options().write(true).open(path)?.set_modified(t)
}

fn same_content(local: &LocalRow, remote: &RemoteItem) -> bool {
    match (&local.hash, &remote.hash) {
        (Some(a), Some(b)) => a == b,
        // An empty file has no checksum and no revision on ShareCraft: two empty files are the same.
        _ if local.size == 0 && remote.size == 0 && remote.hash.is_none() && remote.ctag.is_none() => true,
        _ => local.ctag.is_some() && local.ctag == remote.ctag,
    }
}

fn verifies(d: &Downloaded, item: &RemoteItem) -> bool {
    match &item.hash {
        Some(h) => *h == d.hash,
        None => d.size == item.size,
    }
}

struct Download {
    item: RemoteItem,
    rel: String,
}

/// How far along a batch of transfers is, and how long it should still take.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct Moving {
    /// "downloaded" or "uploaded".
    pub verb: &'static str,
    pub done: u64,
    pub total: u64,
    pub bytes: u64,
    pub total_bytes: u64,
    /// Seconds still to go at the recent pace; `None` until there is a pace to go by.
    pub seconds_left: Option<f64>,
    pub files_per_second: f64,
    pub bytes_per_second: f64,
}

/// The pace is taken over this long, so the estimate follows a change of speed
/// without jumping at every large or small file.
const PACE_WINDOW: std::time::Duration = std::time::Duration::from_secs(180);

/// The time left at a given pace: whichever of "files to go" and "bytes to go" says
/// longer, since either can be what holds a transfer up.
pub fn time_left(files_left: u64, bytes_left: u64, files_per_second: f64, bytes_per_second: f64) -> Option<f64> {
    let by_files = (files_per_second > 0.0).then(|| files_left as f64 / files_per_second);
    let by_bytes = (bytes_per_second > 0.0 && bytes_left > 0).then(|| bytes_left as f64 / bytes_per_second);
    match (by_files, by_bytes) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    }
}

/// Periodic "how far along" lines for long transfers: count, rate and time left.
struct Progress {
    verb: &'static str,
    total: usize,
    total_bytes: u64,
    started: std::time::Instant,
    last: std::time::Instant,
    /// When, and how far along, at moments in the last few minutes.
    recent: std::collections::VecDeque<(std::time::Instant, usize, u64)>,
    told: Option<std::time::Instant>,
}

impl Progress {
    const EVERY: std::time::Duration = std::time::Duration::from_secs(30);

    fn new(verb: &'static str, total: usize, total_bytes: u64) -> Self {
        let now = std::time::Instant::now();
        Self {
            verb,
            total,
            total_bytes,
            started: now,
            last: now,
            recent: std::collections::VecDeque::from([(now, 0, 0)]),
            told: None,
        }
    }

    /// The numbers behind the progress shown to the user, at most once a second.
    fn moving(&mut self, done: usize, bytes: u64) -> Option<Moving> {
        let now = std::time::Instant::now();
        if done < self.total && self.told.is_some_and(|t| now.duration_since(t) < std::time::Duration::from_secs(1)) {
            return None;
        }
        self.told = Some(now);
        self.recent.push_back((now, done, bytes));
        while self.recent.len() > 2 && self.recent.front().is_some_and(|s| now.duration_since(s.0) > PACE_WINDOW) {
            self.recent.pop_front();
        }
        let (from, done_then, bytes_then) = *self.recent.front().expect("never empty");
        let secs = now.duration_since(from).as_secs_f64();
        // Too little time to judge a pace by: say so rather than guess.
        let (files_per_second, bytes_per_second) = if secs < 5.0 {
            (0.0, 0.0)
        } else {
            ((done - done_then) as f64 / secs, bytes.saturating_sub(bytes_then) as f64 / secs)
        };
        Some(Moving {
            verb: self.verb,
            done: done as u64,
            total: self.total as u64,
            bytes,
            total_bytes: self.total_bytes,
            seconds_left: time_left(
                (self.total - done.min(self.total)) as u64,
                self.total_bytes.saturating_sub(bytes),
                files_per_second,
                bytes_per_second,
            ),
            files_per_second,
            bytes_per_second,
        })
    }

    fn tick(&mut self, done: usize, bytes: u64) -> Option<String> {
        if self.last.elapsed() < Self::EVERY || done >= self.total {
            return None;
        }
        self.last = std::time::Instant::now();
        let secs = self.started.elapsed().as_secs_f64().max(0.001);
        let rate = done as f64 / secs;
        let left = if rate > 0.0 {
            crate::runlog::human_duration((self.total - done) as f64 / rate)
        } else {
            "unknown".into()
        };
        Some(format!(
            // What is left is said outright, so nobody has to subtract.
            "progress: {} {} / {} remaining ({} / {} remaining), {:.1} files/s, {}/s, {} left",
            self.verb,
            done,
            self.total - done.min(self.total),
            crate::sysinfo::human_bytes(bytes),
            crate::sysinfo::human_bytes(self.total_bytes.saturating_sub(bytes)),
            rate,
            crate::sysinfo::human_bytes((bytes as f64 / secs) as u64),
            left
        ))
    }
}

enum UploadKind {
    New { parent_id: String, name: String },
    Replace { item_id: String, etag: Option<String> },
}

struct Upload {
    rel: String,
    abs: PathBuf,
    st: Stat,
    kind: UploadKind,
}

/// What a run stops with, and lists in Problems, when ShareCraft no longer knows the library.
pub const LIBRARY_GONE: &str = "This library is no longer available to you in ShareCraft. Your files here are kept.";

pub struct Engine<'a, R: Remote> {
    cat: &'a Catalog,
    remote: &'a R,
    conn: Connection,
    opts: Options,
    report: Report,
    log: Box<dyn Fn(&str) + 'a>,
    on_progress: Box<dyn Fn(&Moving) + 'a>,
    root: PathBuf,
    server_prefix_len: usize,
    /// The folder is listed in File Explorer, which shows a status beside each item.
    in_explorer: bool,
    /// When the run last said what it was doing.
    staged: std::cell::Cell<Option<std::time::Instant>>,
    /// The seed this run started from lists who may open its restricted items.
    seed_permissions: bool,
    /// The files desktop GridCraft is editing live.
    holds: Holds,
    /// Held when the run began: left alone for the whole run.
    held: HashSet<String>,
    /// Edited live and not yet fetched from the server again: nothing of them is sent.
    stale: HashSet<String>,
}

/// A file that was edited live, as the server has it now.
struct Released {
    item: RemoteItem,
    /// Which release in memory this fetch answers.
    release: Option<u64>,
}

/// ShareCraft libraries are listed in full again when the last full listing is older than this.
const FULL_RELIST_SECS: i64 = 24 * 60 * 60;

const LOST_ACCESS: &str = "You no longer have access to this file in the library. Your changes are kept here.";
const BEING_EDITED: &str = "Being edited in ShareCraft. Your change will be sent when the editing ends.";
const READ_ONLY: &str = "This library is read-only. Your change is kept here and was not sent.";

/// "1 file", "2,000 files".
fn files(n: u64) -> String {
    format!("{} file{}", count(n), if n == 1 { "" } else { "s" })
}

/// How often a long stage says how far it has got.
const STAGE_EVERY: std::time::Duration = std::time::Duration::from_secs(3);

/// A count with thousands separated, as people read them.
pub(crate) fn count(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, d) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(d);
    }
    out
}

impl<'a, R: Remote> Engine<'a, R> {
    pub fn new(cat: &'a Catalog, remote: &'a R, conn: Connection, opts: Options) -> Self {
        let root = conn.local_path.clone();
        let server_prefix_len = url::Url::parse(&conn.web_url)
            .map(|u| paths::percent_decode(u.path()).chars().count() + 1)
            .unwrap_or(0);
        Self {
            cat,
            remote,
            conn,
            opts,
            report: Report::default(),
            log: Box::new(|_| {}),
            on_progress: Box::new(|_| {}),
            in_explorer: crate::explorer::shown_as(&root).is_some(),
            staged: std::cell::Cell::new(None),
            seed_permissions: false,
            holds: Holds::default(),
            held: HashSet::new(),
            stale: HashSet::new(),
            root,
            server_prefix_len,
        }
    }

    /// Receive a line for every action taken (or, in a dry run, that would be taken).
    pub fn with_log(mut self, log: impl Fn(&str) + 'a) -> Self {
        self.log = Box::new(log);
        self
    }

    /// Receive how far along the transfers are, about once a second while they run.
    pub fn with_progress(mut self, on_progress: impl Fn(&Moving) + 'a) -> Self {
        self.on_progress = Box::new(on_progress);
        self
    }

    /// Leave alone the files that are being edited live.
    pub fn with_holds(mut self, holds: Holds) -> Self {
        self.holds = holds;
        self
    }

    fn is_held(&self, id: &str) -> bool {
        self.held.contains(id) || self.holds.is_held(self.id(), id)
    }

    /// Nothing about this file may be sent to the library.
    fn not_to_send(&self, id: &str) -> bool {
        self.is_held(id) || self.stale.contains(id) || self.holds.touched(self.id(), id)
    }

    fn note(&self, what: impl AsRef<str>) {
        if self.opts.dry_run {
            (self.log)(&format!("would {}", what.as_ref()));
        } else {
            (self.log)(what.as_ref());
        }
    }

    /// Say what the run is doing now, in words for whoever is watching it. A run
    /// spends a long time on work that moves no files; this is what shows then.
    fn stage(&self, what: impl AsRef<str>) {
        self.staged.set(Some(std::time::Instant::now()));
        (self.log)(&format!("stage: {}", what.as_ref()));
    }

    /// The same during a long stage, to say how far it has got: every few seconds.
    fn stage_so_far(&self, what: impl FnOnce() -> String) {
        if self.staged.get().is_none_or(|t| t.elapsed() >= STAGE_EVERY) {
            self.stage(what());
        }
    }

    /// The folder a path is in, as shown in a stage.
    fn folder_of(&self, path: &Path) -> String {
        match path.parent().and_then(|p| self.rel_of(p)) {
            Some(rel) if !rel.is_empty() => rel,
            _ => "the top folder".into(),
        }
    }

    fn warn(&mut self, what: impl Into<String>) {
        let w = what.into();
        (self.log)(&format!("warning: {w}"));
        self.report.warnings.push(w);
    }

    fn fail(&mut self, what: impl Into<String>) {
        self.report.failed += 1;
        let w = what.into();
        (self.log)(&format!("failed: {w}"));
        self.report.warnings.push(format!("failed: {w}"));
    }

    /// Record what an item looked like when it was synchronized, and tell File
    /// Explorer it is in step with the library.
    fn record(&self, row: &LocalRow) -> Result<()> {
        self.cat.local_upsert(self.id(), row)?;
        if self.in_explorer {
            // The status icon is a courtesy; failing to set one stops nothing.
            let _ = crate::explorer::mark_in_sync(&self.abs(&row.rel_path));
        }
        Ok(())
    }

    /// Record something that needs the user's attention.
    /// The new file that is `gone` renamed: the same size and content. None when none is.
    fn renamed_copy_of(&self, gone: &LocalRow, new_files: &[(String, Stat)]) -> Option<String> {
        if gone.hash.is_some() {
            for (rel, _) in new_files.iter().filter(|(_, st)| st.size == gone.size) {
                if let Ok((_, h)) = hash_file(self.conn.hash_kind, &self.abs(rel)) {
                    if gone.hash.as_deref() == Some(h.as_str()) {
                        return Some(rel.clone());
                    }
                }
            }
        }
        None
    }

    fn problem(&mut self, kind: Kind, path: &str, watch: Option<String>, message: impl Into<String>) {
        if self.report.problems.len() == problems::MAX_LISTED {
            (self.log)(&format!(
                "more than {} problems; the rest are in this log but not in the problems list",
                problems::MAX_LISTED
            ));
        }
        if self.report.problems.len() >= problems::MAX_LISTED {
            return;
        }
        self.report.problems.push(Problem {
            kind,
            path: path.to_string(),
            message: message.into(),
            watch,
        });
    }

    /// An item could not be transferred or changed.
    fn fail_at(&mut self, path: &str, why: impl std::fmt::Display) {
        let why = why.to_string();
        self.fail(format!("{path}: {why}"));
        // The log keeps the system's own words; the problems list says it plainly.
        let shown = problems::plain_reason(&why).map(str::to_string).unwrap_or(why);
        self.problem(Kind::Failed, path, None, shown);
    }

    /// A ShareCraft key that was removed (or has expired) ends the run: every other request would
    /// be refused too, and nothing may be judged from what could not be read.
    fn stop_if_signed_out(&self, e: &RemoteError) -> Result<()> {
        if self.conn.service == Service::ShareCraft && matches!(e, RemoteError::Unauthorized(_)) {
            return Err(crate::home::SignedOut { server: self.conn.web_url.clone() }.into());
        }
        Ok(())
    }

    fn abs(&self, rel: &str) -> PathBuf {
        join_rel(&self.root, rel)
    }

    fn id(&self) -> i64 {
        self.conn.id
    }

    pub async fn run(mut self) -> Result<Report> {
        let mut outcome = self.work().await;
        // A refused key anywhere in the run, however far down it was met, is one plain
        // sentence that says how to sign in again.
        if let Err(e) = &outcome {
            if self.conn.service == Service::ShareCraft
                && e.chain().any(|c| matches!(c.downcast_ref::<RemoteError>(), Some(RemoteError::Unauthorized(_))))
            {
                outcome = Err(crate::home::SignedOut { server: self.conn.web_url.clone() }.into());
            }
        }
        if !self.opts.dry_run {
            // A server that groups the writes of one run is told the run is over.
            if let Err(e) = self.remote.end_run().await {
                (self.log)(&format!("warning: the server could not be told the run ended: {e}"));
            }
        }
        if outcome.is_ok() && self.in_explorer && !self.opts.dry_run && self.report.changes() > 0 {
            // A change inside a folder makes Windows show the folder as pending.
            let _ = crate::explorer::mark_folders(self.cat, &self.conn);
        }
        if !self.opts.dry_run {
            let now = problems::unix_now();
            // Keeping the list of problems must never be what stops a run.
            let kept = match &outcome {
                // A refresh looked at a few files only, so it cannot say what else is over.
                Ok(()) if self.opts.refresh_only => self.cat.add_problems(&self.conn, &self.report.problems, now),
                Ok(()) => self.cat.record_run(&self.conn, &self.report.problems, now),
                Err(e) => self.cat.record_stopped(self.id(), &format!("{e:#}"), now),
            };
            if let Err(e) = kept {
                (self.log)(&format!("warning: the problems list could not be updated: {e:#}"));
            }
        }
        outcome.map(|()| self.report)
    }

    async fn work(&mut self) -> Result<()> {
        if self.conn.opened_only && self.conn.mode == Mode::Ingest {
            bail!("this connection keeps only opened files, so it can never ingest a folder");
        }
        match self.conn.mode {
            Mode::Ingest => {
                if self.conn.read_only {
                    bail!("this library is read-only, so nothing can be ingested into it");
                }
                if !self.root.is_dir() {
                    bail!("source folder {} was not found", self.root.display());
                }
            }
            Mode::Sync | Mode::Archive => {
                if !self.root.exists() {
                    let tracked = self.cat.counts(self.id())?.local_items;
                    if tracked > 0 {
                        bail!(
                            "the local folder {} is missing, but {} items were synchronized into it before. \
                             Nothing was changed. Reconnect the drive it lives on, or disconnect this library.",
                            self.root.display(),
                            tracked
                        );
                    }
                    if !self.opts.dry_run {
                        std::fs::create_dir_all(&self.root)
                            .with_context(|| format!("creating {}", self.root.display()))?;
                    }
                }
            }
        }

        if self.opts.refresh_only {
            return self.refresh_released().await;
        }

        let started = std::time::Instant::now();
        self.stage("Asking the library what has changed");
        let seeded = self.try_seed().await;
        if seeded && self.seed_permissions {
            self.decide_from_permissions().await?;
        }
        self.pull_remote(seeded).await?;
        if !self.opts.dry_run {
            self.check_withheld().await?;
        }
        let released = if self.conn.mode == Mode::Ingest { Vec::new() } else { self.fetch_released().await? };
        self.report.scan_secs = started.elapsed().as_secs_f64();
        (self.log)(&format!(
            "read {} changes from the server in {:.1}s",
            self.report.scanned, self.report.scan_secs
        ));
        let started = std::time::Instant::now();
        match self.conn.mode {
            Mode::Archive => {
                self.apply_remote().await?;
                self.finish_refresh(released).await?;
                self.report.apply_secs = started.elapsed().as_secs_f64();
            }
            Mode::Sync => {
                self.apply_remote().await?;
                self.finish_refresh(released).await?;
                self.report.apply_secs = started.elapsed().as_secs_f64();
                let started = std::time::Instant::now();
                self.push_local().await?;
                self.report.push_secs = started.elapsed().as_secs_f64();
            }
            Mode::Ingest => {
                if !self.opts.dry_run {
                    self.cat.clear_all_dirty(self.id())?;
                }
                self.ingest().await?;
                self.report.push_secs = started.elapsed().as_secs_f64();
            }
        }
        self.report.no_access = self.cat.no_access_count(self.id())?;
        if self.report.no_access > 0 {
            // One line, not one per item: these are other people's parts of the library.
            (self.log)(&format!(
                "left alone {} items this account may not open (they have permissions of their own)",
                self.report.no_access
            ));
        }
        if !self.opts.dry_run {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            self.cat.set_last_sync(self.id(), now)?;
        }
        Ok(())
    }

    // ---- step 1: the server's change feed ------------------------------------

    /// On a first scan, look for a seed in the library. Any problem with a seed is
    /// only a reason to do the full scan instead.
    async fn try_seed(&mut self) -> bool {
        let Some(dir) = self.opts.seed_dir.clone() else { return false };
        let fresh = self.conn.delta_link.is_none() && self.conn.cursor.is_none() && !self.conn.resyncing;
        if !fresh || self.opts.dry_run || self.conn.opened_only {
            return false;
        }
        match crate::seed::fetch(self.cat, self.remote, &self.conn, &dir).await {
            Ok(Some(info)) => {
                self.report.seeded = info.items;
                self.seed_permissions = info.permissions;
                (self.log)(&format!(
                    "started from a seed in the library: {} items, so the full scan is skipped",
                    info.items
                ));
                true
            }
            Ok(None) => false,
            Err(e) => {
                self.warn(format!("a seed was found but could not be used ({e:#}); doing a full scan"));
                false
            }
        }
    }

    /// After starting from a seed that lists who may open each restricted item: work
    /// out, for the person signed in here, which of those items they may not open,
    /// and remove each such item and everything beneath it from this catalog. Only
    /// its identifier is kept, so the server can be asked again later.
    ///
    /// The recorded permissions decide only where they are certain: they name this
    /// person, or a directory group the server says they belong to. Where they cannot
    /// settle it (a SharePoint group, a sharing link, someone known only to
    /// SharePoint, or groups the server would not list), the server is asked with the
    /// person's own sign-in. Nothing is kept on a guess. Items inside one that is
    /// kept are judged on their own, since they can be narrower.
    async fn decide_from_permissions(&mut self) -> Result<()> {
        use crate::access::{decide, Decision};
        use crate::permissions::Recorded;
        let now = problems::unix_now();
        self.stage("Working out which restricted folders this account may open");
        let who = match self.remote.identity().await {
            Ok(who) => who,
            Err(e) => {
                // Without knowing who is signed in, every restricted item is asked about.
                self.warn(format!(
                    "could not ask who is signed in ({e}); asking the library about each restricted item instead"
                ));
                crate::remote::Identity::default()
            }
        };
        // The restricted items, outermost first.
        let mut roots: Vec<(usize, String, String)> = Vec::new();
        for id in self.cat.permission_item_ids(self.id())? {
            let Some(item) = self.cat.remote_get(self.id(), &id)? else { continue };
            if item.is_root {
                continue;
            }
            let Some(path) = self.cat.remote_path(self.id(), &item)? else { continue };
            roots.push((depth(&path), path, id));
        }
        roots.sort();
        let mut removed: Vec<String> = Vec::new();
        let (mut items_removed, mut roots_removed) = (0u64, 0u64);
        let mut level_start = 0;
        while level_start < roots.len() {
            let level = roots[level_start].0;
            let level_end = roots[level_start..]
                .iter()
                .position(|r| r.0 != level)
                .map_or(roots.len(), |n| level_start + n);
            let mut ask: Vec<String> = Vec::new();
            for (_, path, id) in &roots[level_start..level_end] {
                if removed.iter().any(|r| path.starts_with(&format!("{r}/"))) {
                    continue;
                }
                let decision = match self.cat.recorded_permissions(self.id(), id)? {
                    Recorded::Read(perms) => decide(&perms, &who),
                    _ => Decision::Ask,
                };
                match decision {
                    Decision::Allowed => {}
                    Decision::Refused => {
                        items_removed += self.cat.prune_subtree(self.id(), id, now)?;
                        roots_removed += 1;
                        removed.push(path.clone());
                    }
                    Decision::Ask => ask.push(id.clone()),
                }
            }
            // Ask the server about the rest of this level, several at a time.
            let remote = self.remote;
            let drive = self.conn.drive_id.clone();
            let drive_ref = &drive;
            let answers: Vec<(String, Result<RemoteItem, RemoteError>)> =
                futures_util::stream::iter(ask.into_iter().map(|id| async move {
                    let res = remote.item(drive_ref, &id).await;
                    (id, res)
                }))
                .buffer_unordered(self.opts.concurrency.max(1))
                .collect()
                .await;
            for (id, res) in answers {
                let checked = match res {
                    Ok(_) => continue,
                    Err(RemoteError::NotFound(_) | RemoteError::Forbidden(_)) => now,
                    // Not sure: removed for now, and asked about again later in this run.
                    Err(_) => 0,
                };
                let path = roots[level_start..level_end]
                    .iter()
                    .find(|r| r.2 == id)
                    .map(|r| r.1.clone())
                    .unwrap_or_default();
                items_removed += self.cat.prune_subtree(self.id(), &id, checked)?;
                roots_removed += 1;
                removed.push(path);
            }
            level_start = level_end;
        }
        if roots_removed > 0 {
            (self.log)(&format!(
                "removed from this computer's list {roots_removed} restricted folders and files ({items_removed} items) this account may not open"
            ));
        }
        Ok(())
    }

    /// Ask the server, as this person, about each part of the library a seed left out
    /// because it has permissions of its own. What the server refuses is noted and
    /// left alone, with no problem recorded; it is asked about again a day later, or
    /// sooner if the change feed mentions it. What the server allows is read in full
    /// and brought to this computer like everything else.
    async fn check_withheld(&mut self) -> Result<()> {
        let now = problems::unix_now();
        let due = self
            .cat
            .withheld_due(self.id(), now - crate::catalog::RECHECK_WITHHELD_SECS)?;
        if due.is_empty() {
            return Ok(());
        }
        self.stage(format!(
            "Asking the library about {} restricted folders and files",
            count(due.len() as u64)
        ));
        let remote = self.remote;
        let drive = self.conn.drive_id.clone();
        let drive_ref = &drive;
        let mut answers = futures_util::stream::iter(due.into_iter().map(|id| async move {
            let res = remote.item(drive_ref, &id).await;
            (id, res)
        }))
        .buffer_unordered(self.opts.concurrency.max(1));
        let mut allowed = Vec::new();
        while let Some((id, res)) = answers.next().await {
            match res {
                Ok(item) => allowed.push((id, item)),
                Err(RemoteError::NotFound(_) | RemoteError::Forbidden(_)) => {
                    self.cat.withheld_refused(self.id(), &id, now)?;
                }
                // Anything else is a reason to ask again next time, not to stop.
                Err(e) => self.warn(format!("could not ask the library about a restricted item ({e}); asking again next time")),
            }
        }
        drop(answers);
        for (id, item) in allowed {
            match self.read_subtree(item).await {
                Ok((items, refused)) => {
                    (self.log)(&format!(
                        "this account may open a restricted part of the library: {} items to bring here",
                        items.len()
                    ));
                    self.cat.withheld_found(&self.conn, &id, &items, &refused)?;
                }
                Err(e) => self.warn(format!("could not read a restricted folder ({e}); trying again next time")),
            }
        }
        Ok(())
    }

    /// An item and, for a folder, everything beneath it, read folder by folder. Also
    /// the folders inside it that the server will not list for this person.
    async fn read_subtree(&self, top: RemoteItem) -> Result<(Vec<RemoteItem>, Vec<String>), RemoteError> {
        let mut found = vec![top];
        let mut refused = Vec::new();
        let mut at = 0;
        while at < found.len() {
            if found[at].kind == ItemKind::Folder {
                let id = found[at].id.clone();
                match self.remote.children(&self.conn.drive_id, &id).await {
                    Ok(kids) => found.extend(kids.into_iter().filter(|k| !k.deleted)),
                    Err(RemoteError::NotFound(_) | RemoteError::Forbidden(_)) => refused.push(id),
                    Err(e) => return Err(e),
                }
                self.stage_so_far(|| format!("Reading a restricted folder: {} items so far", count(found.len() as u64)));
            }
            at += 1;
        }
        Ok((found, refused))
    }

    async fn pull_remote(&mut self, seeded: bool) -> Result<()> {
        let mut first_after_seed = seeded;
        let mut resynced = false;
        let mut next_progress = 5000;
        let scan_started = std::time::Instant::now();
        let mut full_done = false;
        self.full_relist_if_due()?;
        loop {
            self.conn = self.cat.connection_by_id(self.id())?;
            let link = self.conn.cursor.clone().or(self.conn.delta_link.clone());
            let page = match self.remote.delta(&self.conn.drive_id, link.as_deref()).await {
                Ok(p) => p,
                Err(RemoteError::ResyncRequired) if !resynced => {
                    resynced = true;
                    self.warn("the server's change bookmark expired; rescanning the whole library");
                    self.cat.begin_resync(self.id())?;
                    continue;
                }
                // The library itself is "not found": it was removed, or access to all of it
                // was lost. That can be brief or a mistake, so nothing here is deleted; the
                // person disconnects when ready. (An item that is not found is a different
                // thing, met elsewhere.)
                Err(RemoteError::NotFound(_)) if self.conn.service == Service::ShareCraft => {
                    bail!("{LIBRARY_GONE}");
                }
                // A seed's bookmark was made on another computer, possibly by another
                // person. If the server will not accept it here, scan in full instead.
                Err(e) if first_after_seed && !resynced => {
                    resynced = true;
                    self.warn(format!(
                        "the seed's bookmark was not accepted here ({e}); rescanning the whole library"
                    ));
                    self.cat.begin_resync(self.id())?;
                    continue;
                }
                Err(e) => return Err(e).context("reading changes from the server"),
            };
            first_after_seed = false;
            if page.delta_link.is_some() && self.conn.delta_link.is_none() {
                full_done = true;
            }
            self.cat.apply_delta_page(
                &self.conn,
                &page.items,
                page.next_link.as_deref(),
                page.delta_link.as_deref(),
            )?;
            self.report.scanned += page.items.len() as u64;
            self.stage_so_far(|| format!("Reading the library: {} items so far", count(self.report.scanned)));
            if self.report.scanned >= next_progress {
                (self.log)(&format!(
                    "scanned {} items on the server ({:.0}/s)...",
                    self.report.scanned,
                    self.report.scanned as f64 / scan_started.elapsed().as_secs_f64().max(0.001)
                ));
                next_progress += 5000;
            }
            if page.delta_link.is_some() {
                break;
            }
            if page.next_link.is_none() {
                bail!("the server's change feed ended without a bookmark");
            }
        }
        if full_done && !self.opts.dry_run {
            self.cat.set_last_full(self.id(), problems::unix_now())?;
        }
        self.conn = self.cat.connection_by_id(self.id())?;
        self.fetch_unknown_parents().await?;
        self.relist_folders().await?;
        self.conn = self.cat.connection_by_id(self.id())?;
        Ok(())
    }

    /// A person with access to a file deep inside a folder they cannot open themselves is
    /// told about the file and not about the folders above it. Read those by their ids, up
    /// the chain, so that the file can be placed. An unreadable one leaves the file
    /// unplaced, as for anything inside a part of the library not synchronized.
    async fn fetch_unknown_parents(&mut self) -> Result<()> {
        // (An opened-only connection knows its folders already and ignores all others.)
        if self.opts.dry_run || self.conn.service != Service::ShareCraft || self.conn.opened_only {
            return Ok(());
        }
        let mut tried: HashSet<String> = HashSet::new();
        loop {
            let wanted: Vec<String> = self
                .cat
                .unknown_parents(self.id())?
                .into_iter()
                .filter(|id| !tried.contains(id))
                .collect();
            if wanted.is_empty() {
                return Ok(());
            }
            let mut found = Vec::new();
            for id in wanted {
                tried.insert(id.clone());
                match self.remote.item(&self.conn.drive_id, &id).await {
                    Ok(item) => found.push(item),
                    Err(e @ RemoteError::Unauthorized(_)) => return Err(e).context("reading a folder by its identifier"),
                    Err(e) => (self.log)(&format!("a folder above a changed item could not be read ({e}); the item is left out")),
                }
            }
            // Recorded as the feed would have, with no change to where the feed goes on from.
            self.cat.apply_delta_page(&self.conn, &found, None, None)?;
            self.conn = self.cat.connection_by_id(self.id())?;
        }
    }
    /// A ShareCraft library whose last full listing is more than a day old is listed
    /// from scratch, so that what the change feed never reported (access taken away
    /// by a role change, say) is found. The listing replaces the bookmark only when it
    /// completes, and only then are the items it lacks judged.
    fn full_relist_if_due(&mut self) -> Result<()> {
        if self.opts.dry_run || self.conn.service != Service::ShareCraft || self.conn.opened_only {
            return Ok(());
        }
        if self.conn.delta_link.is_none() || self.conn.cursor.is_some() || self.conn.resyncing {
            return Ok(());
        }
        let now = problems::unix_now();
        match self.conn.last_full {
            // Never dated (the bookmark came from a seed): count the day from now.
            None => self.cat.set_last_full(self.id(), now)?,
            Some(then) if now - then >= FULL_RELIST_SECS => {
                (self.log)("listing the whole library again (the last full listing was over a day ago)");
                self.cat.begin_resync(self.id())?;
            }
            Some(_) => {}
        }
        Ok(())
    }

    /// Folders the server asked to have listed again (the library root among them):
    /// list each with everything beneath it, and judge what is known there against that.
    /// A listing that fails part-way changes nothing.
    async fn relist_folders(&mut self) -> Result<()> {
        // Listing a folder would bring in the rest of the library.
        if self.conn.opened_only {
            return Ok(());
        }
        for folder in self.cat.relist_pending(self.id())? {
            // An earlier listing may have covered this one already.
            if !self.cat.remote_get(self.id(), &folder.id)?.is_some_and(|f| f.relist && !f.deleted) {
                continue;
            }
            self.stage(format!("Listing {} again", if folder.is_root { "the library" } else { folder.name.as_str() }));
            match self.list_subtree(&folder.id).await {
                Ok(items) => {
                    let done = self.cat.apply_listing(&self.conn, &folder.id, &items)?;
                    self.report.scanned += items.len() as u64;
                    (self.log)(&format!(
                        "listed {} again: {} items, {} new or changed, {} no longer there",
                        folder.name,
                        items.len(),
                        done.changed,
                        done.lost
                    ));
                }
                Err(e @ RemoteError::Unauthorized(_)) => return Err(e).context("listing a folder again"),
                Err(e) => self.warn(format!(
                    "could not list {} again ({e}); nothing was judged from it, trying again next time",
                    folder.name
                )),
            }
        }
        Ok(())
    }

    /// Everything beneath a folder, folder by folder. Any failure fails the whole listing.
    async fn list_subtree(&self, folder_id: &str) -> Result<Vec<RemoteItem>, RemoteError> {
        let mut found = Vec::new();
        let mut queue = vec![folder_id.to_string()];
        while let Some(id) = queue.pop() {
            for kid in self.remote.children(&self.conn.drive_id, &id).await? {
                if kid.deleted {
                    continue;
                }
                if kid.kind == ItemKind::Folder {
                    queue.push(kid.id.clone());
                }
                found.push(kid);
            }
            self.stage_so_far(|| format!("Listing a folder again: {} items so far", count(found.len() as u64)));
        }
        Ok(found)
    }

    // ---- files edited live ----------------------------------------------------

    /// A run for the released files alone, for when nothing else is to be synchronized.
    async fn refresh_released(&mut self) -> Result<()> {
        if self.conn.mode == Mode::Ingest {
            return Ok(());
        }
        let released = self.fetch_released().await?;
        let mut downloads = Vec::new();
        for r in &released {
            let id = &r.item.id;
            if r.item.deleted || r.item.unavailable.is_some() || self.is_held(id) || self.cat.local_get(self.id(), id)?.is_none() {
                continue;
            }
            // The same as an ordinary run does for a changed file, moves included.
            if let Some(path) = self.cat.remote_path(self.id(), &r.item)?
                && let Err(e) = self.apply_file(&path, &r.item, &mut downloads)
            {
                self.fail_at(&path, format!("{e:#}"));
            }
        }
        self.run_downloads(downloads).await?;
        self.finish_refresh(released).await
    }

    /// Ask the server, file by file, about what was edited live and has since been closed:
    /// the change list may not mention it yet. What it says is recorded as the feed would,
    /// and `finish_refresh` sees to it that the copy here is that one.
    async fn fetch_released(&mut self) -> Result<Vec<Released>> {
        let releases = self.holds.due(self.id());
        let mut due: HashSet<String> = releases.keys().cloned().collect();
        due.extend(self.cat.refresh_due(self.id())?);
        self.held = self.holds.held(self.id());
        self.stale = due.clone();
        if self.opts.dry_run {
            return Ok(Vec::new());
        }
        let mut released = Vec::new();
        for id in due {
            if self.is_held(&id) {
                continue;
            }
            let release = releases.get(&id).copied();
            match self.remote.item(&self.conn.drive_id, &id).await {
                Ok(item) => {
                    self.conn = self.cat.connection_by_id(self.id())?;
                    self.cat.apply_delta_page(&self.conn, std::slice::from_ref(&item), self.conn.cursor.as_deref(), None)?;
                    released.push(Released { item, release });
                }
                // Gone, or no longer open to this person: the change list deals with that.
                Err(RemoteError::NotFound(_) | RemoteError::Forbidden(_)) => self.refresh_done(&id, release)?,
                Err(e) => {
                    self.stop_if_signed_out(&e)?;
                    self.warn(format!(
                        "a file edited live could not be fetched again ({e}); nothing of it is sent until it has been"
                    ));
                }
            }
        }
        Ok(released)
    }

    /// After the ordinary downloads: whatever still differs from the server's copy of a
    /// released file is replaced by it, and a change made here is kept beside it.
    async fn finish_refresh(&mut self, released: Vec<Released>) -> Result<()> {
        let mut downloads = Vec::new();
        let mut waiting = Vec::new();
        for r in released {
            let id = r.item.id.clone();
            let row = self.cat.local_get(self.id(), &id)?;
            let Some(row) = row.filter(|l| l.kind == ItemKind::File && !r.item.deleted) else {
                self.refresh_done(&id, r.release)?;
                continue;
            };
            // Taken up again, not to be had now, or not brought down (the download failed,
            // say): left as it is and asked about again in a later run.
            if self.is_held(&id) || r.item.unavailable.is_some() || !same_content(&row, &r.item) {
                continue;
            }
            let abs = self.abs(&row.rel_path);
            match stat(&abs) {
                None => self.queue_download(&mut downloads, &row.rel_path, &r.item),
                Some(st) if st.size != row.size || st.mtime_ns != row.mtime_ns => {
                    let same = match hash_file(self.conn.hash_kind, &abs) {
                        Ok((size, h)) => r.item.hash.as_ref().map_or(size == r.item.size, |rh| *rh == h),
                        Err(e) => {
                            self.fail_at(&row.rel_path, e);
                            continue;
                        }
                    };
                    if same {
                        self.adopt(&row.rel_path, &r.item, st)?;
                    } else {
                        if let Err(e) = self.keep_aside(&abs, &row.rel_path) {
                            self.fail_at(&row.rel_path, format!("{e:#}"));
                            continue;
                        }
                        self.queue_download(&mut downloads, &row.rel_path, &r.item);
                    }
                }
                Some(_) => {}
            }
            waiting.push(r);
        }
        self.run_downloads(downloads).await?;
        for r in waiting {
            let id = &r.item.id;
            let fresh = self.cat.local_get(self.id(), id)?.is_some_and(|l| {
                stat(&self.abs(&l.rel_path)).is_some_and(|st| st.size == l.size && st.mtime_ns == l.mtime_ns)
            });
            if fresh {
                self.refresh_done(id, r.release)?;
            }
        }
        Ok(())
    }

    fn refresh_done(&mut self, id: &str, release: Option<u64>) -> Result<()> {
        // Taken up again meanwhile: it stays to be fetched when that ends.
        if self.holds.is_held(self.id(), id) {
            return Ok(());
        }
        self.cat.clear_refresh_due(self.id(), id)?;
        if let Some(n) = release {
            self.holds.refreshed(self.id(), id, n);
        }
        self.stale.remove(id);
        Ok(())
    }

    // ---- step 2: bring the local folder in line with the server --------------

    async fn apply_remote(&mut self) -> Result<()> {
        self.stage("Working out what changed in the library");
        let dirty = self.cat.dirty_items(self.id())?;
        let mut live: Vec<(String, RemoteItem)> = Vec::new();
        let mut dead: Vec<(Option<LocalRow>, RemoteItem)> = Vec::new();
        for it in dirty {
            // Being edited live: it waits, still marked as changed, until that ends.
            if self.is_held(&it.id) {
                continue;
            }
            if it.deleted {
                let l = self.cat.local_get(self.id(), &it.id)?;
                dead.push((l, it));
            } else if it.is_root {
                self.cat.clear_dirty(self.id(), &it.id)?;
            } else {
                match self.cat.remote_path(self.id(), &it)? {
                    Some(p) => live.push((p, it)),
                    None => {
                        // Inside something DriveCraft does not synchronize.
                        if !self.opts.dry_run {
                            self.cat.clear_dirty(self.id(), &it.id)?;
                        }
                    }
                }
            }
        }
        live.sort_by(|a, b| depth(&a.0).cmp(&depth(&b.0)).then_with(|| a.0.cmp(&b.0)));

        let mut downloads = Vec::new();
        let (all, mut at) = (live.len() as u64, 0u64);
        for (path, it) in live {
            at += 1;
            self.stage_so_far(|| {
                format!("Comparing the library with this computer: {} of {} changed items", count(at), count(all))
            });
            // The seed folder is DriveCraft's own; it is never synchronized as content.
            if crate::seed::is_seed_path(&path) {
                if !self.opts.dry_run {
                    self.cat.clear_dirty(self.id(), &it.id)?;
                }
                continue;
            }
            // The library cannot hand it over now. Whatever is here stays, and it is looked
            // at again next time (it stays waiting for that).
            if let Some(why) = it.unavailable.clone() {
                self.problem(Kind::Unavailable, &path, None, why);
                continue;
            }
            let r = match it.kind {
                ItemKind::Folder => self.apply_folder(&path, &it),
                ItemKind::File => self.apply_file(&path, &it, &mut downloads),
                ItemKind::Other => {
                    self.report.skipped += 1;
                    if !self.opts.dry_run {
                        self.cat.clear_dirty(self.id(), &it.id)?;
                    }
                    Ok(())
                }
            };
            if let Err(e) = r {
                self.fail_at(&path, format!("{e:#}"));
            }
        }
        self.run_downloads(downloads).await?;

        dead.sort_by_key(|(l, _)| std::cmp::Reverse(l.as_ref().map(|l| depth(&l.rel_path)).unwrap_or(0)));
        for (l, it) in dead {
            let done = if it.no_access { self.apply_lost(l, &it) } else { self.apply_deleted(l, &it) };
            if let Err(e) = done {
                self.fail_at(&it.name, format!("{e:#}"));
            }
        }
        Ok(())
    }

    /// Clear `rel` of anything recorded under a different item, so `self_id` can take
    /// it. A recorded occupant is parked under a temporary name; it is waiting for its
    /// own rename or deletion later in the same run.
    fn make_way(&mut self, rel: &str, self_id: &str) -> Result<()> {
        let Some(occ) = self.cat.local_by_path(self.id(), rel)? else {
            return Ok(());
        };
        if occ.id == self_id {
            return Ok(());
        }
        let abs = self.abs(rel);
        if std::fs::symlink_metadata(&abs).is_ok() {
            let parked = child_rel(parent_rel(rel), &paths::partial_name(&occ.id));
            std::fs::rename(&abs, self.abs(&parked))
                .with_context(|| format!("moving {rel} out of the way"))?;
            if occ.kind == ItemKind::Folder {
                self.cat.local_rename_prefix(self.id(), rel, &parked)?;
            }
            let mut moved = occ;
            moved.rel_path = parked;
            self.record(&moved)?;
        } else {
            self.cat.local_delete(self.id(), &occ.id)?;
        }
        Ok(())
    }

    /// Something DriveCraft did not put there is in the way: keep it under another name.
    fn keep_aside(&mut self, abs: &Path, rel: &str) -> Result<()> {
        let aside = paths::local_copy_path(abs);
        std::fs::rename(abs, &aside).with_context(|| format!("keeping a copy of {rel}"))?;
        self.report.conflicts += 1;
        let aside_name = aside.file_name().unwrap_or_default().to_string_lossy().to_string();
        self.problem(
            Kind::CopyKept,
            rel,
            Some(child_rel(parent_rel(rel), &aside_name)),
            format!("Different here and in the library. The library's version is in its place; yours was kept as \"{aside_name}\"."),
        );
        self.warn(format!(
            "{rel} differs from the server's copy; your version was kept as {aside_name}"
        ));
        Ok(())
    }

    fn apply_folder(&mut self, path: &str, it: &RemoteItem) -> Result<()> {
        let abs = self.abs(path);
        let folder_row = |rel: &str| LocalRow {
            id: it.id.clone(),
            rel_path: rel.to_string(),
            kind: ItemKind::Folder,
            size: 0,
            mtime_ns: 0,
            ctag: None,
            hash: None,
        };
        match self.cat.local_get(self.id(), &it.id)? {
            Some(l) if l.rel_path == path => {
                if !self.opts.dry_run {
                    if !abs.is_dir() && self.conn.mode == Mode::Archive {
                        std::fs::create_dir_all(&abs)?;
                    }
                    self.cat.clear_dirty(self.id(), &it.id)?;
                }
            }
            Some(l) => {
                self.note(format!("rename folder {} -> {path}", l.rel_path));
                if self.opts.dry_run {
                    return Ok(());
                }
                let old_abs = self.abs(&l.rel_path);
                let case_only = l.rel_path.to_lowercase() == path.to_lowercase();
                if !case_only {
                    self.make_way(path, &it.id)?;
                    if let Ok(m) = std::fs::symlink_metadata(&abs) {
                        let empty_dir = m.is_dir()
                            && std::fs::read_dir(&abs).map(|mut d| d.next().is_none()).unwrap_or(false);
                        if empty_dir {
                            std::fs::remove_dir(&abs)?;
                        } else {
                            self.keep_aside(&abs, path)?;
                        }
                    }
                }
                if let Some(parent) = abs.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                if old_abs.is_dir() {
                    std::fs::rename(&old_abs, &abs)?;
                } else {
                    std::fs::create_dir_all(&abs)?;
                }
                self.cat.local_rename_prefix(self.id(), &l.rel_path, path)?;
                self.record(&folder_row(path))?;
                self.cat.clear_dirty(self.id(), &it.id)?;
                self.report.renamed += 1;
            }
            None => {
                if self.opts.dry_run {
                    if !abs.is_dir() {
                        self.note(format!("create folder {path}"));
                    }
                    return Ok(());
                }
                self.make_way(path, &it.id)?;
                if !abs.is_dir() {
                    if std::fs::symlink_metadata(&abs).is_ok() {
                        self.keep_aside(&abs, path)?;
                    }
                    std::fs::create_dir_all(&abs)?;
                    self.report.folders_created += 1;
                    self.note(format!("create folder {path}"));
                }
                self.record(&folder_row(path))?;
                self.cat.clear_dirty(self.id(), &it.id)?;
            }
        }
        Ok(())
    }

    fn queue_download(&mut self, downloads: &mut Vec<Download>, path: &str, it: &RemoteItem) {
        self.note(format!("download {path} ({} bytes)", it.size));
        if self.opts.dry_run {
            self.report.downloaded += 1;
            return;
        }
        if cfg!(windows) && self.abs(path).as_os_str().len() >= paths::WINDOWS_PATH_LIMIT {
            self.report.long_paths += 1;
            self.problem(
                Kind::LongPath,
                path,
                Some(path.to_string()),
                format!(
                    "Its full path on this computer is longer than {} characters. It is synchronized, but some programs will not open it.",
                    paths::WINDOWS_PATH_LIMIT
                ),
            );
            if self.report.long_paths <= 10 {
                self.warn(format!(
                    "long path: {path} exceeds {} characters on this machine; some programs will not open it",
                    paths::WINDOWS_PATH_LIMIT
                ));
            }
        }
        downloads.push(Download {
            item: it.clone(),
            rel: path.to_string(),
        });
    }

    fn apply_file(&mut self, path: &str, it: &RemoteItem, downloads: &mut Vec<Download>) -> Result<()> {
        let abs = self.abs(path);
        let mut local = self.cat.local_get(self.id(), &it.id)?;

        // Moved or renamed on the server.
        if let Some(cur) = &local {
            if cur.rel_path != path {
                self.note(format!("rename {} -> {path}", cur.rel_path));
                if self.opts.dry_run {
                    return Ok(());
                }
                let old_abs = self.abs(&cur.rel_path);
                if cur.rel_path.to_lowercase() != path.to_lowercase() {
                    self.make_way(path, &it.id)?;
                    if std::fs::symlink_metadata(&abs).is_ok() {
                        self.keep_aside(&abs, path)?;
                    }
                }
                if let Some(parent) = abs.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                if old_abs.is_file() {
                    std::fs::rename(&old_abs, &abs)?;
                    self.report.renamed += 1;
                }
                let mut moved = cur.clone();
                moved.rel_path = path.to_string();
                self.record(&moved)?;
                local = Some(moved);
            }
        }

        match local {
            Some(cur) => {
                let unchanged_on_server = same_content(&cur, it);
                match stat(&abs) {
                    None => {
                        // Missing here. In Sync, a file deleted here and untouched on the
                        // server is a local deletion, handled when local changes are sent.
                        if self.conn.mode == Mode::Sync && unchanged_on_server {
                            if !self.opts.dry_run {
                                self.cat.clear_dirty(self.id(), &it.id)?;
                            }
                        } else {
                            self.queue_download(downloads, path, it);
                        }
                    }
                    Some(st) => {
                        let changed_here = st.size != cur.size || st.mtime_ns != cur.mtime_ns;
                        if unchanged_on_server {
                            if !self.opts.dry_run {
                                self.cat.clear_dirty(self.id(), &it.id)?;
                            }
                        } else if !changed_here {
                            self.queue_download(downloads, path, it);
                        } else {
                            // Changed in both places.
                            let (_, h) = hash_file(self.conn.hash_kind, &abs)?;
                            if it.hash.as_deref() == Some(h.as_str()) {
                                if !self.opts.dry_run {
                                    self.adopt(path, it, st)?;
                                }
                            } else {
                                self.note(format!("keep a local copy of {path} (changed here and on the server)"));
                                if self.opts.dry_run {
                                    self.report.conflicts += 1;
                                } else {
                                    self.keep_aside(&abs, path)?;
                                }
                                self.queue_download(downloads, path, it);
                            }
                        }
                    }
                }
            }
            None => {
                if !self.opts.dry_run {
                    self.make_way(path, &it.id)?;
                }
                match stat(&abs) {
                    None => self.queue_download(downloads, path, it),
                    Some(st) if !st.is_dir => {
                        // A file is already here that DriveCraft did not record.
                        let (size, h) = hash_file(self.conn.hash_kind, &abs)?;
                        let same = match &it.hash {
                            Some(rh) => *rh == h,
                            None => size == it.size,
                        };
                        if same {
                            if !self.opts.dry_run {
                                self.adopt(path, it, st)?;
                            }
                            self.report.adopted += 1;
                        } else {
                            if self.opts.dry_run {
                                self.report.conflicts += 1;
                            } else {
                                self.keep_aside(&abs, path)?;
                            }
                            self.queue_download(downloads, path, it);
                        }
                    }
                    Some(_) => {
                        if !self.opts.dry_run {
                            self.keep_aside(&abs, path)?;
                        }
                        self.queue_download(downloads, path, it);
                    }
                }
            }
        }
        Ok(())
    }

    /// Record that the file on disk already matches the server's copy.
    fn adopt(&mut self, path: &str, it: &RemoteItem, st: Stat) -> Result<()> {
        self.record(&LocalRow {
                id: it.id.clone(),
                rel_path: path.to_string(),
                kind: ItemKind::File,
                size: st.size,
                mtime_ns: st.mtime_ns,
                ctag: it.ctag.clone(),
                hash: it.hash.clone(),
            },
        )?;
        self.cat.clear_dirty(self.id(), &it.id)?;
        Ok(())
    }

    async fn run_downloads(&mut self, downloads: Vec<Download>) -> Result<()> {
        if downloads.is_empty() {
            return Ok(());
        }
        let remote = self.remote;
        let drive = self.conn.drive_id.clone();
        let root = self.root.clone();
        let (drive_ref, root_ref) = (&drive, &root);
        let total = downloads.len();
        let total_bytes: u64 = downloads.iter().map(|d| d.item.size).sum();
        let mut done = 0usize;
        self.stage(format!("Downloading {}", files(total as u64)));
        let mut progress = Progress::new("downloaded", total, total_bytes);
        let mut stream = futures_util::stream::iter(downloads.into_iter().map(|d| async move {
            let abs = join_rel(root_ref, &d.rel);
            let tmp = abs.with_file_name(paths::partial_name(&d.item.id));
            if let Some(parent) = abs.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let res = fetch_verified(remote, drive_ref, &d.item, &tmp).await;
            (d, abs, tmp, res)
        }))
        .buffer_unordered(self.opts.concurrency.max(1));

        while let Some((d, abs, tmp, res)) = stream.next().await {
            done += 1;
            match res {
                Ok(odd) => {
                    let finish = (|| -> Result<Stat> {
                        if let Some(m) = d.item.mtime_ns {
                            set_mtime(&tmp, m)?;
                        }
                        std::fs::rename(&tmp, &abs)?;
                        stat(&abs).context("the downloaded file disappeared")
                    })();
                    match finish {
                        Ok(st) => {
                            self.record(&LocalRow {
                                    id: d.item.id.clone(),
                                    rel_path: d.rel.clone(),
                                    kind: ItemKind::File,
                                    size: st.size,
                                    mtime_ns: st.mtime_ns,
                                    ctag: d.item.ctag.clone(),
                                    hash: d.item.hash.clone(),
                                },
                            )?;
                            self.cat.clear_dirty(self.id(), &d.item.id)?;
                            self.report.downloaded += 1;
                            self.report.bytes_down += st.size;
                            if let Some(odd) = odd {
                                self.warn(format!("{}: {odd}", d.rel));
                            }
                            if let Some(line) = progress.tick(done, self.report.bytes_down) {
                                (self.log)(&line);
                            }
                            if let Some(m) = progress.moving(done, self.report.bytes_down) {
                                (self.on_progress)(&m);
                            }
                        }
                        Err(e) => {
                            let _ = std::fs::remove_file(&tmp);
                            self.fail_at(&d.rel, format!("{e:#}"));
                        }
                    }
                }
                // Refused to this person: a file with permissions of its own. Not a
                // failure; it is left alone until the change feed mentions it again.
                // Not found, for a file known only from someone else's seed, is the
                // same thing: the server does not show this person what they may not open.
                Err(RemoteError::Forbidden(_)) => {
                    let _ = std::fs::remove_file(&tmp);
                    self.cat.mark_no_access(self.id(), &d.item.id)?;
                }
                Err(RemoteError::NotFound(_)) if self.cat.from_seed(self.id(), &d.item.id)? => {
                    let _ = std::fs::remove_file(&tmp);
                    self.cat.mark_no_access(self.id(), &d.item.id)?;
                }
                Err(e) => {
                    let _ = std::fs::remove_file(&tmp);
                    self.stop_if_signed_out(&e)?;
                    self.fail_at(&d.rel, e);
                }
            }
        }
        Ok(())
    }

    fn remove_local_file(&mut self, l: &LocalRow) -> Result<()> {
        let abs = self.abs(&l.rel_path);
        let Some(st) = stat(&abs) else { return Ok(()) };
        if st.is_dir {
            return Ok(());
        }
        if st.size != l.size || st.mtime_ns != l.mtime_ns {
            self.problem(
                Kind::Kept,
                &l.rel_path,
                Some(l.rel_path.clone()),
                "Deleted in the library, but changed here since it was last synchronized, so it was kept.",
            );
            self.warn(format!(
                "{} was deleted on the server but has been changed here; it was kept",
                l.rel_path
            ));
            return Ok(());
        }
        std::fs::remove_file(&abs)?;
        self.report.deleted_local += 1;
        Ok(())
    }

    /// A file the person no longer has access to: an unchanged copy is removed; one
    /// changed here is kept, listed, and no longer tracked.
    fn drop_lost_file(&mut self, l: &LocalRow) -> Result<()> {
        let abs = self.abs(&l.rel_path);
        let Some(st) = stat(&abs) else { return Ok(()) };
        if st.is_dir {
            return Ok(());
        }
        if st.size != l.size || st.mtime_ns != l.mtime_ns {
            // The block on sending it is written now, not with the run's problems.
            self.cat.keep_lost(self.id(), &l.rel_path)?;
            self.problem(Kind::NoAccess, &l.rel_path, Some(l.rel_path.clone()), LOST_ACCESS);
            self.warn(format!(
                "access to {} was lost but it has been changed here; it was kept and is no longer synchronized",
                l.rel_path
            ));
            return Ok(());
        }
        std::fs::remove_file(&abs)?;
        self.report.deleted_local += 1;
        Ok(())
    }

    /// An item gone because access to it was lost (D268), as opposed to deleted. Folders
    /// are removed only if nothing kept is left inside.
    fn apply_lost(&mut self, local: Option<LocalRow>, it: &RemoteItem) -> Result<()> {
        let Some(l) = local else {
            if !self.opts.dry_run {
                self.cat.purge_remote(self.id(), &it.id)?;
            }
            return Ok(());
        };
        self.note(format!("remove {} (access to it was lost)", l.rel_path));
        if self.opts.dry_run {
            self.report.deleted_local += 1;
            return Ok(());
        }
        match l.kind {
            ItemKind::Folder => {
                for child in self.cat.local_under(self.id(), &l.rel_path)? {
                    if child.kind == ItemKind::Folder {
                        let _ = std::fs::remove_dir(self.abs(&child.rel_path));
                    } else {
                        self.drop_lost_file(&child)?;
                    }
                    self.cat.local_delete(self.id(), &child.id)?;
                    self.cat.purge_remote(self.id(), &child.id)?;
                }
                let abs = self.abs(&l.rel_path);
                if abs.is_dir() && std::fs::remove_dir(&abs).is_ok() {
                    self.report.deleted_local += 1;
                }
            }
            _ => self.drop_lost_file(&l)?,
        }
        self.cat.local_delete(self.id(), &l.id)?;
        self.cat.purge_remote(self.id(), &it.id)?;
        Ok(())
    }

    fn apply_deleted(&mut self, local: Option<LocalRow>, it: &RemoteItem) -> Result<()> {
        let Some(l) = local else {
            if !self.opts.dry_run {
                self.cat.purge_remote(self.id(), &it.id)?;
            }
            return Ok(());
        };
        self.note(format!("remove {} (deleted on the server)", l.rel_path));
        if self.opts.dry_run {
            self.report.deleted_local += 1;
            return Ok(());
        }
        match l.kind {
            ItemKind::Folder => {
                for child in self.cat.local_under(self.id(), &l.rel_path)? {
                    if child.kind == ItemKind::Folder {
                        let _ = std::fs::remove_dir(self.abs(&child.rel_path));
                    } else {
                        self.remove_local_file(&child)?;
                    }
                    self.cat.local_delete(self.id(), &child.id)?;
                    self.cat.purge_remote(self.id(), &child.id)?;
                }
                let abs = self.abs(&l.rel_path);
                if abs.is_dir() {
                    if std::fs::remove_dir(&abs).is_ok() {
                        self.report.deleted_local += 1;
                    } else {
                        self.problem(
                            Kind::Kept,
                            &l.rel_path,
                            Some(l.rel_path.clone()),
                            "Deleted in the library, but it still holds files that are only here, so it was kept.",
                        );
                        self.warn(format!(
                            "{} was deleted on the server but still holds files that are only here; it was kept",
                            l.rel_path
                        ));
                    }
                }
            }
            _ => self.remove_local_file(&l)?,
        }
        self.cat.local_delete(self.id(), &l.id)?;
        self.cat.purge_remote(self.id(), &it.id)?;
        Ok(())
    }

    // ---- step 3a: send local changes to the server (Sync) --------------------

    fn rel_of(&self, path: &Path) -> Option<String> {
        let rel = path.strip_prefix(&self.root).ok()?;
        let mut parts = Vec::new();
        for c in rel.components() {
            parts.push(c.as_os_str().to_str()?.to_string());
        }
        Some(parts.join("/"))
    }

    fn server_path_too_long(&self, rel: &str) -> bool {
        self.server_prefix_len + rel.chars().count() > paths::SERVER_PATH_LIMIT
    }

    fn dir_remote_id(&self, rel: &str, root_id: &str) -> Result<Option<String>> {
        if rel.is_empty() {
            return Ok(Some(root_id.to_string()));
        }
        Ok(self
            .cat
            .local_by_path(self.id(), rel)?
            .filter(|l| l.kind == ItemKind::Folder)
            .map(|l| l.id))
    }

    async fn push_local(&mut self) -> Result<()> {
        let root_item = self
            .cat
            .remote_root(self.id())?
            .context("the library's root folder is not in the catalog yet")?;
        let root_id = root_item.id.clone();

        let mut seen: HashSet<String> = HashSet::new();
        let mut new_dirs: Vec<String> = Vec::new();
        let mut new_files: Vec<(String, Stat)> = Vec::new();
        let mut changed: Vec<(LocalRow, Stat)> = Vec::new();
        let mut any_entries = false;
        let mut checked = 0u64;
        self.stage("Looking for changes in the folder on this computer");

        let mut walk = WalkDir::new(&self.root)
            .min_depth(1)
            .follow_links(false)
            .sort_by_file_name()
            .into_iter();
        loop {
            let entry = match walk.next() {
                None => break,
                Some(Err(e)) => {
                    let at = e.path().and_then(|p| self.rel_of(p)).unwrap_or_default();
                    self.problem(Kind::NotUploaded, &at, None, format!("Could not be read: {e}"));
                    self.warn(format!("could not read part of the local folder: {e}"));
                    continue;
                }
                Some(Ok(e)) => e,
            };
            any_entries = true;
            checked += 1;
            self.stage_so_far(|| {
                format!(
                    "Looking for changes on this computer: {} items checked (now in {})",
                    count(checked),
                    self.folder_of(entry.path())
                )
            });
            let Some(rel) = self.rel_of(entry.path()) else {
                self.problem(
                    Kind::NotUploaded,
                    &entry.path().display().to_string(),
                    None,
                    "Skipped: the name is not valid text.",
                );
                self.warn(format!("skipped a name that is not valid text: {}", entry.path().display()));
                if entry.file_type().is_dir() {
                    walk.skip_current_dir();
                }
                continue;
            };
            let name = entry.file_name().to_string_lossy().to_string();
            let ft = entry.file_type();
            if let Some(l) = self.cat.local_by_path(self.id(), &rel)? {
                seen.insert(l.id.clone());
                if ft.is_file() && l.kind == ItemKind::File {
                    if let Some(st) = stat(entry.path()) {
                        if st.size != l.size || st.mtime_ns != l.mtime_ns {
                            changed.push((l, st));
                        }
                    }
                }
                continue;
            }
            if ft.is_symlink() {
                self.report.skipped += 1;
                self.problem(Kind::NotUploaded, &rel, None, "Not uploaded: it is a link to somewhere else. Links are only followed in Ingest mode.");
                self.warn(format!("{rel} is a symbolic link; links are only followed in Ingest mode"));
                continue;
            }
            if paths::is_ignored_local_name(&name) {
                if ft.is_dir() {
                    walk.skip_current_dir();
                }
                continue;
            }
            if let Some(why) = paths::invalid_server_name(&name) {
                self.report.skipped += 1;
                self.problem(Kind::NotUploaded, &rel, None, format!("Not uploaded: the name {why}."));
                self.warn(format!("{rel} was not uploaded: the name {why}"));
                if ft.is_dir() {
                    walk.skip_current_dir();
                }
                continue;
            }
            if ft.is_dir() {
                new_dirs.push(rel);
            } else if ft.is_file() {
                if let Some(st) = stat(entry.path()) {
                    new_files.push((rel, st));
                }
            }
        }

        let mut missing: Vec<LocalRow> = self
            .cat
            .local_all(self.id())?
            .into_iter()
            .filter(|l| !seen.contains(&l.id))
            .collect();

        // What is edited live is saved by its room: nothing about it is sent from here,
        // and neither is the removal of a folder holding it.
        changed.retain(|(l, _)| !self.not_to_send(&l.id));
        let live: Vec<String> = missing.iter().filter(|l| self.not_to_send(&l.id)).map(|l| l.rel_path.clone()).collect();
        missing.retain(|l| {
            !self.not_to_send(&l.id) && !live.iter().any(|p| p.starts_with(&format!("{}/", l.rel_path)))
        });

        // Only the opened files are kept: whatever else is in the folder is never sent, and
        // nothing is deleted from the library because it is missing here.
        if self.conn.opened_only {
            new_dirs.clear();
            // An opened file deleted on this computer is no longer kept; it stays in the
            // library. (Folders above it are not touched.) When a new file has the same content
            // (a rename), the person is told that this copy is not sent.
            for l in missing.drain(..).filter(|l| l.kind == ItemKind::File) {
                if !self.opts.dry_run && !self.abs(&l.rel_path).exists() {
                    if let Some(copy) = self.renamed_copy_of(&l, &new_files) {
                        self.problem(
                            Kind::NotUploaded,
                            &copy,
                            None,
                            format!(
                                "{} was renamed or saved under another name here. The copy named {copy} is not sent to ShareCraft, and {} is no longer kept in step. Open the file from ShareCraft again to keep working on it.",
                                l.rel_path, l.rel_path
                            ),
                        );
                    }
                    self.cat.forget_opened(self.id(), &l.id)?;
                }
            }
            new_files.clear();
        }

        // A file that vanished and one that appeared with the same content is a move.
        let mut moves: Vec<(LocalRow, String, Stat)> = Vec::new();
        if !missing.is_empty() && !new_files.is_empty() {
            let mut by_size: HashMap<u64, Vec<usize>> = HashMap::new();
            for (i, l) in missing.iter().enumerate() {
                if l.kind == ItemKind::File && l.hash.is_some() {
                    by_size.entry(l.size).or_default().push(i);
                }
            }
            let mut used: HashSet<usize> = HashSet::new();
            let mut remaining = Vec::new();
            for (rel, st) in new_files {
                let mut matched = None;
                if let Some(cands) = by_size.get(&st.size) {
                    if let Ok((_, h)) = hash_file(self.conn.hash_kind, &self.abs(&rel)) {
                        matched = cands
                            .iter()
                            .copied()
                            .find(|i| !used.contains(i) && missing[*i].hash.as_deref() == Some(h.as_str()));
                    }
                }
                match matched {
                    Some(i) => {
                        used.insert(i);
                        moves.push((missing[i].clone(), rel, st));
                    }
                    None => remaining.push((rel, st)),
                }
            }
            new_files = remaining;
            let moved_ids: HashSet<String> = moves.iter().map(|m| m.0.id.clone()).collect();
            missing.retain(|l| !moved_ids.contains(&l.id));
        }

        // A library that cannot be written to: everything done here stays here, listed.
        if self.conn.read_only {
            let mut held: Vec<String> = Vec::new();
            held.extend(new_dirs.iter().cloned());
            held.extend(new_files.iter().map(|(rel, _)| rel.clone()));
            held.extend(moves.iter().map(|(_, rel, _)| rel.clone()));
            for (l, st) in &changed {
                if !self.touched_only(l, st) {
                    held.push(l.rel_path.clone());
                }
            }
            let gone_dirs: Vec<String> =
                missing.iter().filter(|l| l.kind == ItemKind::Folder).map(|l| format!("{}/", l.rel_path)).collect();
            held.extend(
                missing
                    .iter()
                    .filter(|l| !gone_dirs.iter().any(|d| l.rel_path.starts_with(d.as_str())))
                    .map(|l| l.rel_path.clone()),
            );
            for rel in held {
                self.problem(Kind::ReadOnly, &rel, None, READ_ONLY);
            }
            return Ok(());
        }

        // Where access was lost, what was kept stays here: neither it nor the folders
        // around it are sent as new.
        let mut lost: Vec<String> = Vec::new();
        for rel in self.cat.kept_lost(self.id())? {
            if std::fs::symlink_metadata(self.abs(&rel)).is_ok() {
                lost.push(rel);
            } else if !self.opts.dry_run {
                self.cat.forget_kept_lost(self.id(), &rel)?;
            }
        }
        if !lost.is_empty() {
            let kept_here = |rel: &str| lost.iter().any(|p| p == rel || p.starts_with(&format!("{rel}/")));
            new_dirs.retain(|rel| !kept_here(rel));
            new_files.retain(|(rel, _)| !kept_here(rel));
        }

        // New folders, parents first.
        for rel in new_dirs {
            self.note(format!("create folder {rel} on the server"));
            if self.opts.dry_run {
                self.report.remote_folders_created += 1;
                continue;
            }
            let Some(parent_id) = self.dir_remote_id(parent_rel(&rel), &root_id)? else {
                continue;
            };
            match self
                .remote
                .create_folder(&self.conn.drive_id, &parent_id, file_name_rel(&rel))
                .await
            {
                Ok(item) => {
                    self.cat.upsert_remote_clean(&self.conn, &item)?;
                    self.record(&LocalRow {
                            id: item.id.clone(),
                            rel_path: rel.clone(),
                            kind: ItemKind::Folder,
                            size: 0,
                            mtime_ns: 0,
                            ctag: None,
                            hash: None,
                        },
                    )?;
                    self.report.remote_folders_created += 1;
                }
                Err(e) => {
                    self.stop_if_signed_out(&e)?;
                    self.fail_at(&rel, e)
                }
            }
        }

        // Moves and renames.
        for (l, new_rel, st) in moves {
            self.note(format!("move {} -> {new_rel} on the server", l.rel_path));
            if self.opts.dry_run {
                self.report.moved_remote += 1;
                continue;
            }
            let new_parent = if parent_rel(&l.rel_path) != parent_rel(&new_rel) {
                match self.dir_remote_id(parent_rel(&new_rel), &root_id)? {
                    Some(id) => Some(id),
                    None => continue,
                }
            } else {
                None
            };
            let new_name = file_name_rel(&new_rel);
            let rename = (file_name_rel(&l.rel_path) != new_name).then_some(new_name);
            match self
                .remote
                .move_item(&self.conn.drive_id, &l.id, new_parent.as_deref(), rename)
                .await
            {
                Ok(item) => {
                    self.cat.upsert_remote_clean(&self.conn, &item)?;
                    let mut row = l.clone();
                    row.rel_path = new_rel;
                    row.size = st.size;
                    row.mtime_ns = st.mtime_ns;
                    self.record(&row)?;
                    self.report.moved_remote += 1;
                }
                Err(e) => {
                    self.stop_if_signed_out(&e)?;
                    self.fail_at(&l.rel_path, e)
                }
            }
        }

        // Uploads: new files and changed files.
        let mut uploads = Vec::new();
        for (rel, st) in new_files {
            if self.server_path_too_long(&rel) {
                self.report.skipped += 1;
                self.report.long_paths += 1;
                self.problem(
                    Kind::NotUploaded,
                    &rel,
                    None,
                    format!("Not uploaded: its path in the library would be longer than {} characters.", paths::SERVER_PATH_LIMIT),
                );
                self.warn(format!(
                    "{rel} was not uploaded: its path on the server would exceed {} characters",
                    paths::SERVER_PATH_LIMIT
                ));
                continue;
            }
            self.note(format!("upload {rel} ({} bytes)", st.size));
            if self.opts.dry_run {
                self.report.uploaded += 1;
                continue;
            }
            let Some(parent_id) = self.dir_remote_id(parent_rel(&rel), &root_id)? else {
                continue;
            };
            uploads.push(Upload {
                abs: self.abs(&rel),
                kind: UploadKind::New {
                    parent_id,
                    name: file_name_rel(&rel).to_string(),
                },
                rel,
                st,
            });
        }
        for (l, st) in changed {
            let abs = self.abs(&l.rel_path);
            // Touched but identical: just remember the new timestamp.
            if self.touched_only(&l, &st) {
                if !self.opts.dry_run {
                    let mut row = l.clone();
                    row.mtime_ns = st.mtime_ns;
                    self.record(&row)?;
                }
                continue;
            }
            self.note(format!("upload {} ({} bytes, changed here)", l.rel_path, st.size));
            if self.opts.dry_run {
                self.report.uploaded += 1;
                continue;
            }
            let etag = self.cat.remote_get(self.id(), &l.id)?.and_then(|r| r.etag);
            uploads.push(Upload {
                abs,
                kind: UploadKind::Replace {
                    item_id: l.id.clone(),
                    etag,
                },
                rel: l.rel_path.clone(),
                st,
            });
        }
        self.run_uploads(uploads).await?;

        // Deletions: only the topmost missing item of each removed tree.
        let missing_dirs: Vec<String> = missing
            .iter()
            .filter(|l| l.kind == ItemKind::Folder)
            .map(|l| format!("{}/", l.rel_path))
            .collect();
        let top: Vec<LocalRow> = missing
            .iter()
            .filter(|l| !missing_dirs.iter().any(|d| l.rel_path.starts_with(d.as_str())))
            .cloned()
            .collect();
        if top.is_empty() {
            return Ok(());
        }
        let folder_emptied = !any_entries;
        if !self.opts.confirm_deletes && (top.len() > self.opts.max_deletes || folder_emptied) {
            self.report.held_deletes = top.len() as u64;
            let why = if folder_emptied {
                "the local folder is empty".to_string()
            } else {
                format!("more than {}", self.opts.max_deletes)
            };
            self.problem(
                Kind::Held,
                "",
                None,
                format!(
                    "{} items are missing from this folder ({why}). They were not deleted from the library; that needs your confirmation.",
                    top.len()
                ),
            );
            self.warn(format!(
                "{} items are missing here ({why}). They were NOT deleted on the server; \
                 that needs your confirmation.",
                top.len()
            ));
            return Ok(());
        }
        for l in top {
            self.note(format!("delete {} on the server (removed here)", l.rel_path));
            if self.opts.dry_run {
                self.report.deleted_remote += 1;
                continue;
            }
            let remote_row = self.cat.remote_get(self.id(), &l.id)?;
            // Folder tags change whenever a child changes, so only files are guarded.
            let etag = match l.kind {
                ItemKind::File => remote_row.as_ref().and_then(|r| r.etag.clone()),
                _ => None,
            };
            match self.remote.delete(&self.conn.drive_id, &l.id, etag.as_deref()).await {
                Ok(()) | Err(RemoteError::NotFound(_)) => {
                    for child in self.cat.local_under(self.id(), &l.rel_path)? {
                        self.cat.local_delete(self.id(), &child.id)?;
                        self.cat.purge_remote(self.id(), &child.id)?;
                    }
                    self.cat.local_delete(self.id(), &l.id)?;
                    self.cat.purge_remote(self.id(), &l.id)?;
                    self.report.deleted_remote += 1;
                }
                Err(RemoteError::Conflict(_)) => {
                    // Changed on the server since we last saw it: the change wins and
                    // the file comes back on the next run.
                    self.report.conflicts += 1;
                    self.cat.local_delete(self.id(), &l.id)?;
                    self.cat.mark_dirty(self.id(), &l.id)?;
                    self.warn(format!(
                        "{} was removed here but changed on the server; it will be restored",
                        l.rel_path
                    ));
                }
                Err(e) => {
                    self.stop_if_signed_out(&e)?;
                    self.fail_at(&l.rel_path, e)
                }
            }
        }
        Ok(())
    }

    /// Touched since it was synchronized, but the content is the same.
    fn touched_only(&self, l: &LocalRow, st: &Stat) -> bool {
        st.size == l.size
            && matches!(
                (hash_file(self.conn.hash_kind, &self.abs(&l.rel_path)), &l.hash),
                (Ok((_, h)), Some(lh)) if h == *lh
            )
    }

    async fn run_uploads(&mut self, mut uploads: Vec<Upload>) -> Result<()> {
        uploads.retain(|u| match &u.kind {
            UploadKind::Replace { item_id, .. } => !self.not_to_send(item_id),
            UploadKind::New { .. } => true,
        });
        if uploads.is_empty() {
            return Ok(());
        }
        let remote = self.remote;
        let drive = self.conn.drive_id.clone();
        let drive_ref = &drive;
        let total = uploads.len();
        let total_bytes: u64 = uploads.iter().map(|u| u.st.size).sum();
        let mut done = 0usize;
        self.stage(format!("Uploading {}", files(total as u64)));
        let mut progress = Progress::new("uploaded", total, total_bytes);
        let (holds, conn_id) = (self.holds.clone(), self.id());
        let holds_ref = &holds;
        let mut stream = futures_util::stream::iter(uploads.into_iter().map(|u| async move {
            // Taken up for live editing since the run began.
            if let UploadKind::Replace { item_id, .. } = &u.kind
                && holds_ref.touched(conn_id, item_id)
            {
                return (u, None);
            }
            let target = match &u.kind {
                UploadKind::New { parent_id, name } => UploadTarget::New { parent_id, name },
                UploadKind::Replace { item_id, etag } => UploadTarget::Replace {
                    item_id,
                    etag: etag.as_deref(),
                },
            };
            let res = remote.upload(drive_ref, target, &u.abs, Some(u.st.mtime_ns)).await;
            (u, Some(res))
        }))
        .buffer_unordered(self.opts.concurrency.max(1));

        while let Some((u, res)) = stream.next().await {
            done += 1;
            let Some(res) = res else { continue };
            match res {
                Ok(item) => {
                    self.cat.upsert_remote_clean(&self.conn, &item)?;
                    self.record(&LocalRow {
                            id: item.id.clone(),
                            rel_path: u.rel.clone(),
                            kind: ItemKind::File,
                            size: u.st.size,
                            mtime_ns: u.st.mtime_ns,
                            ctag: item.ctag.clone(),
                            hash: item.hash.clone(),
                        },
                    )?;
                    self.report.uploaded += 1;
                    self.report.bytes_up += u.st.size;
                    if let Some(line) = progress.tick(done, self.report.bytes_up) {
                        (self.log)(&line);
                    }
                    if let Some(m) = progress.moving(done, self.report.bytes_up) {
                        (self.on_progress)(&m);
                    }
                }
                Err(RemoteError::Conflict(_)) => {
                    self.report.conflicts += 1;
                    self.problem(
                        Kind::Conflict,
                        &u.rel,
                        None,
                        "Not uploaded: the library's copy changed as well. Nothing was overwritten.",
                    );
                    self.warn(format!(
                        "{} was not uploaded: the server's copy changed as well. Nothing was overwritten.",
                        u.rel
                    ));
                }
                Err(RemoteError::BeingEdited(_)) => {
                    self.problem(Kind::BeingEdited, &u.rel, None, BEING_EDITED);
                    self.warn(format!("{} is being edited in ShareCraft; it will be sent when the editing ends", u.rel));
                }
                Err(e) => {
                    self.stop_if_signed_out(&e)?;
                    self.fail_at(&u.rel, e)
                }
            }
        }
        Ok(())
    }

    // ---- step 3b: upload a disk source (Ingest) ------------------------------

    async fn ingest(&mut self) -> Result<()> {
        let root_item = self
            .cat
            .remote_root(self.id())?
            .context("the library's root folder is not in the catalog yet")?;
        // Relative folder path -> its id on the server (None when not created yet).
        let mut dir_ids: HashMap<String, Option<String>> = HashMap::new();
        dir_ids.insert(String::new(), Some(root_item.id.clone()));
        let mut uploads = Vec::new();
        let mut checked = 0u64;
        self.stage("Checking the source folder against the library");

        let mut walk = WalkDir::new(&self.root)
            .min_depth(1)
            .follow_links(true)
            .sort_by_file_name()
            .into_iter();
        loop {
            let entry = match walk.next() {
                None => break,
                Some(Err(e)) => {
                    self.report.skipped += 1;
                    let at = e.path().and_then(|p| self.rel_of(p)).unwrap_or_default();
                    self.problem(Kind::NotUploaded, &at, None, format!("Could not be read: {e}"));
                    self.warn(format!("skipped part of the source: {e}"));
                    continue;
                }
                Some(Ok(e)) => e,
            };
            checked += 1;
            self.stage_so_far(|| {
                format!(
                    "Checking the source folder: {} items checked, {} to upload so far (now in {})",
                    count(checked),
                    count(uploads.len() as u64),
                    self.folder_of(entry.path())
                )
            });
            let ft = entry.file_type();
            let Some(rel) = self.rel_of(entry.path()) else {
                self.report.skipped += 1;
                self.problem(
                    Kind::NotUploaded,
                    &entry.path().display().to_string(),
                    None,
                    "Skipped: the name is not valid text.",
                );
                self.warn(format!("skipped a name that is not valid text: {}", entry.path().display()));
                if ft.is_dir() {
                    walk.skip_current_dir();
                }
                continue;
            };
            let name = entry.file_name().to_string_lossy().to_string();
            if paths::is_ignored_local_name(&name) {
                if ft.is_dir() {
                    walk.skip_current_dir();
                }
                continue;
            }
            if let Some(why) = paths::invalid_server_name(&name) {
                self.report.skipped += 1;
                self.problem(Kind::NotUploaded, &rel, None, format!("Not uploaded: the name {why}."));
                self.warn(format!("{rel} was not uploaded: the name {why}"));
                if ft.is_dir() {
                    walk.skip_current_dir();
                }
                continue;
            }
            let Some(parent_id) = dir_ids.get(parent_rel(&rel)).cloned() else {
                continue;
            };

            if ft.is_dir() {
                let id = match &parent_id {
                    None => {
                        // Its parent does not exist on the server yet (a preview).
                        self.note(format!("create folder {rel} on the server"));
                        self.report.remote_folders_created += 1;
                        None
                    }
                    Some(pid) => match self.cat.remote_child(self.id(), pid, &name)? {
                        Some(r) if r.kind == ItemKind::Folder => Some(r.id),
                        Some(_) => {
                            self.report.skipped += 1;
                            self.problem(Kind::NotUploaded, &rel, None, "Not uploaded: the library has a file with this folder's name.");
                            self.warn(format!("{rel} was not uploaded: the server has a file with that name"));
                            walk.skip_current_dir();
                            continue;
                        }
                        None => {
                            self.note(format!("create folder {rel} on the server"));
                            if self.opts.dry_run {
                                self.report.remote_folders_created += 1;
                                None
                            } else {
                                match self.remote.create_folder(&self.conn.drive_id, pid, &name).await {
                                    Ok(item) => {
                                        self.cat.upsert_remote_clean(&self.conn, &item)?;
                                        self.report.remote_folders_created += 1;
                                        Some(item.id)
                                    }
                                    Err(e) => {
                                        self.stop_if_signed_out(&e)?;
                                        self.fail_at(&rel, e);
                                        walk.skip_current_dir();
                                        continue;
                                    }
                                }
                            }
                        }
                    },
                };
                dir_ids.insert(rel, id);
                continue;
            }
            if !ft.is_file() {
                continue;
            }
            let Some(st) = stat(entry.path()) else { continue };
            if self.server_path_too_long(&rel) {
                self.report.skipped += 1;
                self.report.long_paths += 1;
                self.problem(
                    Kind::NotUploaded,
                    &rel,
                    None,
                    format!("Not uploaded: its path in the library would be longer than {} characters.", paths::SERVER_PATH_LIMIT),
                );
                self.warn(format!(
                    "{rel} was not uploaded: its path on the server would exceed {} characters",
                    paths::SERVER_PATH_LIMIT
                ));
                continue;
            }

            if let Some(l) = self.cat.local_by_path(self.id(), &rel)? {
                if l.size == st.size && l.mtime_ns == st.mtime_ns {
                    self.report.unchanged += 1;
                } else if self.opts.ingest_update {
                    self.note(format!("upload {rel} ({} bytes, changed in the source)", st.size));
                    if self.opts.dry_run {
                        self.report.uploaded += 1;
                    } else {
                        let etag = self.cat.remote_get(self.id(), &l.id)?.and_then(|r| r.etag);
                        uploads.push(Upload {
                            abs: entry.path().to_path_buf(),
                            kind: UploadKind::Replace { item_id: l.id, etag },
                            rel,
                            st,
                        });
                    }
                } else {
                    self.report.skipped += 1;
                    self.problem(
                        Kind::NotUploaded,
                        &rel,
                        None,
                        "Changed in the source after it was ingested. It was not uploaded again; turn on \"Upload new versions of changed files\" to send it.",
                    );
                    self.warn(format!(
                        "{rel} changed in the source after it was ingested; it was not uploaded again (use --update to send new versions)"
                    ));
                }
                continue;
            }

            let existing = match &parent_id {
                Some(pid) => self.cat.remote_child(self.id(), pid, &name)?,
                None => None,
            };
            match existing {
                Some(r) if r.kind == ItemKind::File => {
                    let (size, h) = hash_file(self.conn.hash_kind, entry.path())?;
                    let same = match &r.hash {
                        Some(rh) => *rh == h,
                        None => r.size == size,
                    };
                    if same {
                        if !self.opts.dry_run {
                            self.record(&LocalRow {
                                    id: r.id.clone(),
                                    rel_path: rel.clone(),
                                    kind: ItemKind::File,
                                    size: st.size,
                                    mtime_ns: st.mtime_ns,
                                    ctag: r.ctag.clone(),
                                    hash: r.hash.clone(),
                                },
                            )?;
                        }
                        self.report.adopted += 1;
                    } else {
                        self.report.conflicts += 1;
                        self.problem(
                            Kind::Conflict,
                            &rel,
                            None,
                            "Not uploaded: the library already has a file here with different content.",
                        );
                        self.warn(format!(
                            "{rel} already exists on the server with different content; it was not uploaded"
                        ));
                    }
                }
                Some(_) => {
                    self.report.skipped += 1;
                    self.problem(Kind::NotUploaded, &rel, None, "Not uploaded: the library has a folder with this file's name.");
                    self.warn(format!("{rel} was not uploaded: the server has a folder with that name"));
                }
                None => {
                    self.note(format!("upload {rel} ({} bytes)", st.size));
                    match (&parent_id, self.opts.dry_run) {
                        (Some(pid), false) => uploads.push(Upload {
                            abs: entry.path().to_path_buf(),
                            kind: UploadKind::New {
                                parent_id: pid.clone(),
                                name,
                            },
                            rel,
                            st,
                        }),
                        _ => self.report.uploaded += 1,
                    }
                }
            }
        }
        self.run_uploads(uploads).await
    }
}

/// Download to `tmp` and check the result against what the server said to expect.
///
/// SharePoint sometimes reports a size or hash that does not match the bytes it
/// serves for files it rewrites. A second identical download is accepted with a note;
/// two different results are an error.
async fn fetch_verified<R: Remote>(
    remote: &R,
    drive: &str,
    item: &RemoteItem,
    tmp: &Path,
) -> Result<Option<&'static str>, RemoteError> {
    let first = remote.download(drive, &item.id, tmp).await?;
    if verifies(&first, item) {
        return Ok(None);
    }
    let second = remote.download(drive, &item.id, tmp).await?;
    if verifies(&second, item) {
        Ok(None)
    } else if first == second {
        Ok(Some(
            "the server's reported hash does not match the content it sent (downloaded twice, identical)",
        ))
    } else {
        Err(RemoteError::Other("the download did not verify".into()))
    }
}

#[cfg(test)]
mod pace_tests {
    use super::time_left;

    #[test]
    fn counts_are_written_as_people_read_them() {
        let said: Vec<String> = [0, 999, 1000, 166826, 1234567].iter().map(|n| super::count(*n)).collect();
        assert_eq!(said, ["0", "999", "1,000", "166,826", "1,234,567"]);
        assert_eq!((super::files(1), super::files(96631)), ("1 file".to_string(), "96,631 files".to_string()));
    }

    #[test]
    fn the_estimate_takes_whichever_of_files_and_bytes_says_longer() {
        // Many small files: the count is what takes the time.
        assert_eq!(time_left(1000, 1_000_000, 5.0, 10_000_000.0), Some(200.0));
        // A few large ones: the bytes are.
        assert_eq!(time_left(2, 4_000_000_000, 5.0, 10_000_000.0), Some(400.0));
        // No pace yet: no estimate, rather than a wrong one.
        assert_eq!(time_left(1000, 1_000_000, 0.0, 0.0), None);
        assert_eq!(time_left(0, 0, 5.0, 10_000_000.0), Some(0.0));
    }
}
