//! Opening a file from a `drivecraft:open?...` link: find it on the ShareCraft server with
//! DriveCraft's own sign-in, bring it down (the synced copy when that library is already
//! connected, otherwise a copy kept in step in the "opened files" folder), and decide which
//! app should open it.

use crate::apptable::{self, CraftApp, Launch};
use crate::catalog::{Catalog, Connection, Mode};
use crate::engine::{Engine, Options};
use crate::home::{self, Home, NotSignedIn};
use crate::openlink::OpenLink;
use crate::pipe::Holds;
use crate::remote::{ItemKind, Remote, RemoteError, RemoteItem};
use crate::sharecraft::ShareCraftRemote;
use crate::site::Service;
use std::path::{Path, PathBuf};

/// A file brought down and ready to open.
#[derive(Debug, Clone)]
pub struct Opened {
    /// The file's name in ShareCraft (never the link's display name).
    pub name: String,
    pub path: PathBuf,
    pub read_only: bool,
    pub launch: Launch,
    pub conn_id: i64,
    /// `<server>/<library>/<item>`: how desktop GridCraft names the file when it asks
    /// DriveCraft for a room pass. It holds no secret.
    pub address: Option<String>,
}

#[derive(Debug)]
pub enum OpenError {
    /// DriveCraft has no sign-in for this server. Nothing was sent to it.
    NotSignedIn { server: url::Url },
    Folder,
    Gone,
    Refused(String),
    Other(anyhow::Error),
}

impl std::fmt::Display for OpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OpenError::NotSignedIn { server } => {
                let s = server.as_str().trim_end_matches('/');
                write!(f, "DriveCraft is not signed in to {s}, so it did not open the file. If you trust that server, run: drivecraft login {s}")
            }
            OpenError::Folder => write!(f, "Only files open on the desktop."),
            OpenError::Gone => write!(f, "This file is no longer in ShareCraft."),
            OpenError::Refused(why) => write!(f, "{why}"),
            OpenError::Other(e) => write!(f, "{e:#}"),
        }
    }
}

impl std::error::Error for OpenError {}

impl From<anyhow::Error> for OpenError {
    fn from(e: anyhow::Error) -> Self {
        OpenError::Other(e)
    }
}

fn other(e: impl Into<anyhow::Error>) -> OpenError {
    OpenError::Other(e.into())
}

fn from_remote(e: RemoteError) -> OpenError {
    match e {
        RemoteError::NotFound(_) => OpenError::Gone,
        RemoteError::Forbidden(_) => OpenError::Refused("You do not have access to this file in ShareCraft.".into()),
        RemoteError::Unauthorized(why) => OpenError::Refused(why),
        e => OpenError::Other(e.into()),
    }
}

/// The folder Craft apps are installed in: beside this program.
pub fn install_dir() -> PathBuf {
    std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)).unwrap_or_default()
}

/// Which app opens a file called `server_name`, given the Craft apps found in `install_dir`.
/// A Craft kind whose app is not installed falls back to the default app.
pub fn launch_decision(server_name: &str, install_dir: &Path) -> Launch {
    match apptable::launch_for(server_name) {
        Launch::Craft(app) if apptable::craft_exe(app, install_dir).is_none() => Launch::Default,
        l => l,
    }
}

/// The safer of two decisions: Reveal, then Default, then a Craft app.
fn stricter(a: Launch, b: Launch) -> Launch {
    let rank = |l: Launch| match l {
        Launch::Reveal => 0,
        Launch::Default => 1,
        Launch::Craft(_) => 2,
    };
    if rank(b) < rank(a) { b } else { a }
}

/// The name the CLI prints for a launch decision.
pub fn launch_word(l: Launch) -> &'static str {
    match l {
        Launch::Craft(CraftApp::GridCraft) => "craft:gridcraft",
        Launch::Craft(CraftApp::WordCraft) => "craft:wordcraft",
        Launch::Craft(CraftApp::PdfCraft) => "craft:pdfcraft",
        Launch::Craft(CraftApp::SolidCraft) => "craft:solidcraft",
        Launch::Default => "default",
        Launch::Reveal => "reveal",
    }
}

/// The command line for a Craft app: the file always comes after `--`, so a name that starts
/// with `-` is a file and never an option. Only SolidCraft has `--read-only` (P9); for the
/// other apps DriveCraft already refuses their saves for a file the person may only read.
/// GridCraft is also told the file's ShareCraft address, so it can join its live room (D443).
pub fn launch_args(app: CraftApp, path: &Path, read_only: bool, address: Option<&str>) -> Vec<std::ffi::OsString> {
    let mut args = Vec::new();
    if let Some(address) = address.filter(|_| app == CraftApp::GridCraft) {
        args.push("--sharecraft".into());
        args.push(address.into());
    }
    if read_only && app == CraftApp::SolidCraft {
        args.push("--read-only".into());
    }
    args.push("--".into());
    args.push(path.as_os_str().to_os_string());
    args
}

/// Starts the app the decision names. Reveal only shows the file in File Explorer.
pub fn launch(opened: &Opened) -> anyhow::Result<()> {
    match opened.launch {
        Launch::Craft(app) => {
            let exe = apptable::craft_exe(app, &install_dir()).ok_or_else(|| anyhow::anyhow!("{} is not installed", app.exe_name()))?;
            std::process::Command::new(exe).args(launch_args(app, &opened.path, opened.read_only, opened.address.as_deref())).spawn()?;
        }
        Launch::Default => open::that(&opened.path)?,
        Launch::Reveal => reveal(&opened.path)?,
    }
    Ok(())
}

#[cfg(windows)]
fn reveal(path: &Path) -> anyhow::Result<()> {
    use std::os::windows::process::CommandExt;
    std::process::Command::new("explorer").raw_arg(format!("/select,\"{}\"", path.display())).spawn()?;
    Ok(())
}

#[cfg(not(windows))]
fn reveal(path: &Path) -> anyhow::Result<()> {
    open::that(path.parent().unwrap_or(path))?;
    Ok(())
}

#[cfg(test)]
mod launch_args_tests {
    use super::*;
    use std::ffi::OsString;

    fn os(v: &[&str]) -> Vec<OsString> {
        v.iter().map(OsString::from).collect()
    }

    #[test]
    fn read_only_solidcraft_gets_flag_before_separator() {
        let p = Path::new("C:\\x\\Bracket.sc");
        assert_eq!(launch_args(CraftApp::SolidCraft, p, true, None), os(&["--read-only", "--", "C:\\x\\Bracket.sc"]));
        assert_eq!(launch_args(CraftApp::SolidCraft, p, false, None), os(&["--", "C:\\x\\Bracket.sc"]));
    }

    #[test]
    fn other_apps_never_get_read_only() {
        let p = Path::new("C:\\x\\a.xlsx");
        for app in [CraftApp::GridCraft, CraftApp::WordCraft, CraftApp::PdfCraft] {
            assert_eq!(launch_args(app, p, false, None), os(&["--", "C:\\x\\a.xlsx"]));
            assert_eq!(launch_args(app, p, true, None), os(&["--", "C:\\x\\a.xlsx"]));
        }
    }

    #[test]
    fn dash_leading_path_stays_after_separator() {
        let p = Path::new("-x.xlsx");
        assert_eq!(launch_args(CraftApp::GridCraft, p, false, None), os(&["--", "-x.xlsx"]));
        assert_eq!(launch_args(CraftApp::SolidCraft, Path::new("--read-only"), true, None), os(&["--read-only", "--", "--read-only"]));
    }
}

fn rel_to_path(base: &Path, rel: &str) -> PathBuf {
    base.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR))
}

/// Brings the file down and says how to open it. Nothing is sent to the server unless
/// DriveCraft is already signed in to it.
pub async fn open_link(home: &Home, link: &OpenLink, now: i64) -> Result<Opened, OpenError> {
    open_link_holding(home, link, now, &Holds::default()).await
}

/// `open_link` for the desktop app, which leaves alone the files being edited live.
pub async fn open_link_holding(home: &Home, link: &OpenLink, now: i64, holds: &Holds) -> Result<Opened, OpenError> {
    let server = link.server.as_str().trim_end_matches('/').to_string();
    let signed = home.sharecraft_signin(&server).map_err(|e| match e.downcast_ref::<NotSignedIn>() {
        Some(_) => OpenError::NotSignedIn { server: link.server.clone() },
        None => OpenError::Other(e),
    })?;
    let remote = ShareCraftRemote::new(signed.server, signed.key);

    let item = remote.item(&link.library, &link.item).await.map_err(from_remote)?;
    if item.deleted {
        return Err(OpenError::Gone);
    }
    if item.kind != ItemKind::File || item.is_root {
        return Err(OpenError::Folder);
    }

    let cat = home.catalog()?;
    let _lock = home.sync_lock_waiting().await.map_err(|_| {
        OpenError::Refused("DriveCraft is synchronizing right now. Try opening the file again in a moment.".into())
    })?;
    let existing = cat.connections().map_err(other)?;
    let connected = existing.iter().find(|c| {
        c.service == Service::ShareCraft && !c.opened_only && c.drive_id.eq_ignore_ascii_case(&link.library) && c.web_url.trim_end_matches('/') == server
    });

    let (path, read_only, conn_id) = match connected {
        Some(conn) => {
            let local = |cat: &Catalog| -> Result<Option<PathBuf>, OpenError> {
                let row = cat.local_get(conn.id, &item.id).map_err(other)?;
                Ok(row.map(|r| rel_to_path(&conn.local_path, &r.rel_path)).filter(|p| p.is_file()))
            };
            let path = match local(&cat)? {
                Some(p) => p,
                None => {
                    run_engine(&cat, &remote, conn, holds).await?;
                    local(&cat)?.ok_or_else(|| OpenError::Other(anyhow::anyhow!("The file could not be brought down from ShareCraft.")))?
                }
            };
            (path, conn.read_only, conn.id)
        }
        None => {
            let conn = opened_connection(home, &cat, &remote, &existing, link, &server).await?;
            let ancestors = ancestors_of(&remote, &link.library, &item).await?;
            cat.track_opened(conn.id, &item, &ancestors, now).map_err(other)?;
            run_engine(&cat, &remote, &conn, holds).await?;
            let kept = cat.opened_files(conn.id).map_err(other)?;
            let rel = kept.iter().find(|f| f.item_id == item.id).map(|f| f.rel_path.clone()).unwrap_or_default();
            let path = rel_to_path(&conn.local_path, &rel);
            if rel.is_empty() || !path.is_file() {
                return Err(OpenError::Other(anyhow::anyhow!("The file could not be brought down from ShareCraft.")));
            }
            (path, conn.read_only, conn.id)
        }
    };
    // The server's name decides, never the link's. The file actually opened is judged too:
    // when its name here differs from the server's (renamed since the last sync), only reveal it.
    let local_name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let launch = if local_name.eq_ignore_ascii_case(&item.name) {
        stricter(launch_decision(&item.name, &install_dir()), launch_decision(&local_name, &install_dir()))
    } else {
        Launch::Reveal
    };
    let address = Some(format!("{server}/{}/{}", link.library, item.id));
    Ok(Opened { name: item.name.clone(), path, read_only, launch, conn_id, address })
}

async fn run_engine(cat: &Catalog, remote: &ShareCraftRemote, conn: &Connection, holds: &Holds) -> Result<(), OpenError> {
    let conn = cat.connection_by_id(conn.id).map_err(other)?;
    Engine::new(cat, remote, conn, Options::default()).with_holds(holds.clone()).run().await.map_err(other)?;
    Ok(())
}

/// The folders above the file, nearest first, up to and including the library root.
async fn ancestors_of(remote: &ShareCraftRemote, library: &str, item: &RemoteItem) -> Result<Vec<RemoteItem>, OpenError> {
    let mut out = Vec::new();
    let mut next = item.parent_id.clone();
    while let Some(id) = next {
        if out.len() >= 100 {
            return Err(OpenError::Other(anyhow::anyhow!("The file is too deep in ShareCraft's folders to open.")));
        }
        let parent = remote.item(library, &id).await.map_err(from_remote)?;
        next = if parent.is_root { None } else { parent.parent_id.clone() };
        out.push(parent);
    }
    Ok(out)
}

/// The connection that keeps this library's opened files, made if there is none yet.
async fn opened_connection(
    home: &Home,
    cat: &Catalog,
    remote: &ShareCraftRemote,
    existing: &[Connection],
    link: &OpenLink,
    server: &str,
) -> Result<Connection, OpenError> {
    if let Some(c) = existing
        .iter()
        .find(|c| c.service == Service::ShareCraft && c.opened_only && c.drive_id.eq_ignore_ascii_case(&link.library) && c.web_url.trim_end_matches('/') == server)
    {
        return Ok(c.clone());
    }
    let libs = remote.libraries().await.map_err(from_remote)?;
    let lib = libs
        .iter()
        .find(|l| l.id.eq_ignore_ascii_case(&link.library))
        .ok_or_else(|| OpenError::Refused("You cannot open this library on that ShareCraft server.".into()))?;

    let host = link.server.host_str().unwrap_or("server");
    let host = match link.server.port() {
        Some(p) => format!("{host}_{p}"),
        None => host.to_string(),
    };
    let base = home.opened_root().join(home::folder_name(&host)).join(home::folder_name(&lib.site));
    let mut folder = base.join(home::folder_name(&lib.name));
    if existing.iter().any(|c| c.local_path == folder) {
        folder = base.join(home::folder_name(&format!("{} ({})", lib.name, lib.id.chars().take(8).collect::<String>())));
    }
    let mut name = format!("Opened files: {}/{} ({host})", lib.site, lib.name);
    if cat.connection(&name).map_err(other)?.is_some() {
        name = format!("{name} {}", lib.id);
    }
    if let Some(other_conn) = home::overlapping(existing, &folder) {
        return Err(OpenError::Refused(format!("{} overlaps the folder of the connection '{}', so the file was not opened.", folder.display(), other_conn.name)));
    }
    std::fs::create_dir_all(&folder).map_err(other)?;
    cat.add_connection_with(
        &name,
        &lib.id,
        server,
        &folder,
        Mode::Sync,
        Service::ShareCraft,
        crate::remote::HashKind::Sha256,
        lib.read_only,
        true,
    )
    .map_err(other)
}


// ---- tidying, listing and removing opened files -----------------------------------

/// Opened files not touched for this long are tidied away (D422).
pub const TIDY_AFTER_SECS: i64 = 30 * 86_400;

/// One opened file, as listed.
#[derive(Debug, Clone)]
pub struct OpenedListing {
    pub conn_id: i64,
    pub item_id: String,
    pub path: PathBuf,
    pub opened_at: i64,
    pub unsent: bool,
}

/// Every file the opened-files connections keep, with where it is on this computer.
pub fn list_opened(home: &Home) -> anyhow::Result<Vec<OpenedListing>> {
    let cat = home.catalog()?;
    let mut out = Vec::new();
    for conn in cat.connections()?.into_iter().filter(|c| c.opened_only) {
        for f in cat.opened_files(conn.id)? {
            let path = if f.rel_path.is_empty() { PathBuf::new() } else { rel_to_path(&conn.local_path, &f.rel_path) };
            out.push(OpenedListing { conn_id: conn.id, item_id: f.item_id, path, opened_at: f.opened_at, unsent: f.unsent });
        }
    }
    Ok(out)
}

/// A path for comparing: canonical, even when the file is gone (the nearest folder that
/// exists is canonicalized and the rest appended); lower case on Windows.
fn comparable(p: &Path) -> String {
    let abs = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    let mut tail = Vec::new();
    let mut base = abs.as_path();
    let canon = loop {
        if let Ok(c) = std::fs::canonicalize(base) {
            break c;
        }
        match (base.parent(), base.file_name()) {
            (Some(parent), Some(name)) => {
                tail.push(name.to_os_string());
                base = parent;
            }
            _ => break abs.clone(),
        }
    };
    let mut c = canon;
    for name in tail.into_iter().rev() {
        c.push(name);
    }
    let s = c.to_string_lossy().to_string();
    if cfg!(windows) { s.to_lowercase() } else { s }
}

/// Whether `p` is somewhere below the opened-files root (never the root itself).
fn inside_root(home: &Home, p: &Path) -> bool {
    let root = comparable(&home.opened_root());
    let c = comparable(p);
    c.len() > root.len() && c.starts_with(&root) && matches!(c.as_bytes()[root.len()], b'\\' | b'/')
}

/// Deletes an opened file's local copy, then the folders it leaves empty inside the
/// opened-files root. The root itself and anything outside it stay. A file that is already
/// gone is fine (`Ok(false)`); any other failure is an error and nothing else is touched.
fn delete_local(home: &Home, folder: &Path, path: &Path) -> anyhow::Result<bool> {
    if !inside_root(home, folder) || !inside_root(home, path) || path.as_os_str().is_empty() {
        anyhow::bail!("{} is not inside the opened files folder, so it is left alone", path.display());
    }
    let removed = match std::fs::remove_file(path) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(anyhow::Error::new(e).context(format!("could not delete {}", path.display()))),
    };
    let mut dir = path.parent();
    while let Some(d) = dir {
        if !inside_root(home, d) || std::fs::remove_dir(d).is_err() {
            break;
        }
        dir = d.parent();
    }
    Ok(removed)
}

/// Removes opened files that nobody has touched for 30 days: not opened, saved or changed
/// since (the later of the open and the file's own last change counts) and holding nothing
/// unsent. Only the copy on this computer goes, and the file is deleted before the library's
/// row is forgotten. A file that cannot be deleted (an app has it open) is skipped with a
/// warning; its row stays. The caller holds the sync lock. Returns the paths removed and
/// the warnings.
pub fn tidy(home: &Home, now: i64) -> anyhow::Result<(Vec<PathBuf>, Vec<String>)> {
    let cat = home.catalog()?;
    let (mut removed, mut warnings) = (Vec::new(), Vec::new());
    let stale = |f: &crate::catalog::OpenedFile| !f.unsent && now - f.opened_at.max(f.mtime.unwrap_or(0)) > TIDY_AFTER_SECS;
    for conn in cat.connections()?.into_iter().filter(|c| c.opened_only) {
        for f in cat.opened_files(conn.id)? {
            if !stale(&f) {
                continue;
            }
            // Judged again from the disk just before deleting.
            let Some(f) = cat.opened_file(conn.id, &f.item_id)?.filter(|f| stale(f)) else { continue };
            let path = if f.rel_path.is_empty() { PathBuf::new() } else { rel_to_path(&conn.local_path, &f.rel_path) };
            let step = (|| -> anyhow::Result<bool> {
                let gone = if path.as_os_str().is_empty() { false } else { delete_local(home, &conn.local_path, &path)? };
                cat.forget_opened(conn.id, &f.item_id)?;
                Ok(gone)
            })();
            match step {
                Ok(true) => removed.push(path),
                Ok(false) => {}
                Err(e) => warnings.push(format!("warning: could not tidy {}: {e:#}", path.display())),
            }
        }
    }
    Ok((removed, warnings))
}

/// Removes one opened file by its path: it must be a tracked opened file, with nothing
/// unsent. Takes the sync lock (waiting for a running synchronization).
pub async fn remove_opened(home: &Home, path: &Path) -> anyhow::Result<PathBuf> {
    let _lock = home.sync_lock_waiting().await.map_err(|e| match e.downcast_ref::<home::LockBusy>() {
        Some(_) => anyhow::anyhow!("DriveCraft is synchronizing right now. Try again in a moment."),
        None => e,
    })?;
    let want = comparable(path);
    let found = list_opened(home)?.into_iter().find(|f| !f.path.as_os_str().is_empty() && comparable(&f.path) == want);
    let Some(f) = found else {
        anyhow::bail!("{} is not a file kept from a ShareCraft link. See: drivecraft opened", path.display());
    };
    let cat = home.catalog()?;
    // Nothing unsent, judged just now from the disk; the file goes first, then the row.
    match cat.opened_file(f.conn_id, &f.item_id)? {
        Some(now) if now.unsent => anyhow::bail!("this file has unsent changes on this computer, so it is still kept"),
        Some(_) => {}
        None => anyhow::bail!("{} is no longer kept", f.path.display()),
    }
    let folder = cat.connection_by_id(f.conn_id)?.local_path;
    delete_local(home, &folder, &f.path)?;
    cat.forget_opened(f.conn_id, &f.item_id)?;
    Ok(f.path)
}