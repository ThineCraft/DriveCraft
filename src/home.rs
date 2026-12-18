//! Where DriveCraft keeps its settings, saved sign-in and catalog on this machine,
//! and the operations the command line and the desktop app both perform on them.

use crate::any_remote::AnyRemote;
use crate::auth::{AppConfig, Authenticator};
use crate::catalog::{Catalog, Connection, Mode};
use crate::graph::{DriveInfo, GraphClient};
use crate::sharecraft::{LibraryInfo, ShareCraftRemote};
use crate::site::Service;
use anyhow::{anyhow, bail, Context, Result};
use std::path::{Path, PathBuf};

/// Another synchronization holds the lock.
#[derive(Debug)]
pub struct LockBusy;

impl std::fmt::Display for LockBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "another DriveCraft synchronization is already running on this machine")
    }
}

impl std::error::Error for LockBusy {}

pub struct Home {
    pub dir: PathBuf,
}

impl Home {
    pub fn locate() -> Result<Self> {
        let dir = match std::env::var_os("DRIVECRAFT_HOME") {
            Some(d) => PathBuf::from(d),
            None => directories::ProjectDirs::from("io", "ThineCraft", "DriveCraft")
                .context("could not find a place to keep DriveCraft's data")?
                .data_local_dir()
                .to_path_buf(),
        };
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let home = Self { dir };
        crate::net::set_bind_address(home.bind_address());
        Ok(home)
    }

    fn network_path(&self) -> PathBuf {
        self.dir.join("network.json")
    }

    /// The local address DriveCraft sends from, if one has been chosen. The
    /// DRIVECRAFT_BIND_ADDRESS environment variable overrides the saved setting.
    pub fn bind_address(&self) -> Option<std::net::IpAddr> {
        if let Ok(v) = std::env::var("DRIVECRAFT_BIND_ADDRESS") {
            return v.trim().parse().ok();
        }
        let text = std::fs::read_to_string(self.network_path()).ok()?;
        let v: serde_json::Value = serde_json::from_str(&text).ok()?;
        v["bind_address"].as_str()?.parse().ok()
    }

    /// Choose, or clear, the local address DriveCraft sends from.
    pub fn save_bind_address(&self, addr: Option<std::net::IpAddr>) -> Result<()> {
        match addr {
            Some(ip) => std::fs::write(
                self.network_path(),
                serde_json::json!({ "bind_address": ip.to_string() }).to_string(),
            )?,
            None => {
                if self.network_path().exists() {
                    std::fs::remove_file(self.network_path())?;
                }
            }
        }
        crate::net::set_bind_address(addr);
        Ok(())
    }

    pub fn config_path(&self) -> PathBuf {
        self.dir.join("config.json")
    }

    /// The app registration DriveCraft signs in with, if it has been set up.
    pub fn app(&self) -> Result<AppConfig> {
        let text = std::fs::read_to_string(self.config_path()).map_err(|_| {
            anyhow!(
                "DriveCraft has not been set up yet. It needs the application ID of its app registration.\n\
                 See https://drive.thinecraft.io/setup.html for how to create one."
            )
        })?;
        Ok(serde_json::from_str(&text)?)
    }

    pub fn save_app(&self, client_id: &str, tenant: &str) -> Result<AppConfig> {
        self.save_app_at(client_id, tenant, None)
    }

    /// Saves the app registration, remembering the organization address the tenant
    /// was found from, if there was one.
    pub fn save_app_at(&self, client_id: &str, tenant: &str, address: Option<&str>) -> Result<AppConfig> {
        let app = AppConfig {
            client_id: client_id.trim().to_string(),
            tenant: if tenant.trim().is_empty() {
                crate::auth::DEFAULT_TENANT.to_string()
            } else {
                tenant.trim().to_string()
            },
            address: address.map(|a| a.trim().to_string()).filter(|a| !a.is_empty()),
        };
        if app.client_id.is_empty() {
            bail!("the application ID is empty");
        }
        std::fs::write(self.config_path(), serde_json::to_string_pretty(&app)?)?;
        Ok(app)
    }

    pub fn authenticator(&self) -> Result<Authenticator> {
        Authenticator::new(self.app()?, self.dir.join("signin.bin"))
    }

    /// Where files opened from ShareCraft links are kept for libraries that are not connected.
    /// With DRIVECRAFT_HOME set (tests), opened files inside it; otherwise ShareCraft opened files.
    pub fn opened_root(&self) -> PathBuf {
        if std::env::var_os("DRIVECRAFT_HOME").is_some() {
            return self.dir.join("opened files");
        }
        directories::UserDirs::new()
            .map(|d| d.home_dir().join("ShareCraft opened files"))
            .unwrap_or_else(|| self.dir.join("opened files"))
    }

    /// Where the ShareCraft device keys are kept, beside `signin.bin`.
    pub fn sharecraft_store(&self) -> PathBuf {
        self.dir.join("sharecraft-signins.bin")
    }

    pub fn graph(&self) -> Result<GraphClient<Authenticator>> {
        Ok(GraphClient::new(self.authenticator()?))
    }

    /// Scratch space for files DriveCraft builds or unpacks, such as seeds.
    pub fn work_dir(&self) -> PathBuf {
        self.dir.join("work")
    }

    pub fn catalog(&self) -> Result<Catalog> {
        Catalog::open(&self.dir.join("catalog.db"))
    }

    /// Take the lock that keeps two synchronizations from running at once on this
    /// machine. It is released when the returned file is dropped.
    pub fn sync_lock(&self) -> Result<std::fs::File> {
        let lock = std::fs::File::create(self.dir.join("sync.lock"))?;
        match lock.try_lock() {
            Ok(()) => Ok(lock),
            Err(std::fs::TryLockError::WouldBlock) => Err(LockBusy.into()),
            Err(std::fs::TryLockError::Error(e)) => Err(anyhow::Error::new(e).context("could not take the synchronization lock")),
        }
    }

    /// Like `sync_lock`, but waits for a running synchronization to finish: tries every 250 ms
    /// for up to 60 s (tests shorten this with DRIVECRAFT_LOCK_WAIT_MS), then gives up.
    pub async fn sync_lock_waiting(&self) -> Result<std::fs::File> {
        let wait_ms = env_ms("DRIVECRAFT_LOCK_WAIT_MS", 60_000, 0, 60_000);
        let started = std::time::Instant::now();
        loop {
            match self.sync_lock() {
                Ok(l) => return Ok(l),
                // Only a lock that is held is waited for; any other failure is reported at once.
                Err(e) if e.downcast_ref::<LockBusy>().is_some() => {
                    if started.elapsed().as_millis() as u64 >= wait_ms {
                        return Err(e);
                    }
                }
                Err(e) => return Err(e),
            }
            tokio::time::sleep(std::time::Duration::from_millis(250.min(wait_ms.max(1)))).await;
        }
    }
}

/// A millisecond setting from the environment, kept inside `min..=max`; `default` when unset or unreadable.
pub(crate) fn env_ms(name: &str, default: u64, min: u64, max: u64) -> u64 {
    clamp_ms(std::env::var(name).ok().as_deref(), default, min, max)
}

pub(crate) fn clamp_ms(raw: Option<&str>, default: u64, min: u64, max: u64) -> u64 {
    raw.and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(default).clamp(min, max)
}

pub fn absolute(p: &Path) -> Result<PathBuf> {
    Ok(std::path::absolute(p)?)
}

pub fn folder_has_files(folder: &Path) -> bool {
    folder.is_dir() && std::fs::read_dir(folder).map(|mut d| d.next().is_some()).unwrap_or(false)
}

/// What the user asked for when connecting a library.
pub struct ConnectRequest<'a> {
    pub address: &'a str,
    pub folder: &'a Path,
    pub mode: Mode,
    pub name: Option<&'a str>,
    /// Sync mode: accept a folder that already has files in it.
    pub merge: bool,
}

pub struct Connected {
    pub connection: Connection,
    pub drive: DriveInfo,
    pub folder_had_files: bool,
}

/// Check a connection request, find the library, and record the connection.
pub async fn connect_library(home: &Home, req: ConnectRequest<'_>) -> Result<Connected> {
    let folder = absolute(req.folder)?;
    let cat = home.catalog()?;
    let name = match req.name.map(str::trim).filter(|n| !n.is_empty()) {
        Some(n) => n.to_string(),
        None => folder
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .ok_or_else(|| anyhow!("give the connection a name"))?,
    };
    if cat.connection(&name)?.is_some() {
        bail!("a connection named '{name}' already exists; choose another name");
    }
    for other in cat.connections()? {
        if folder.starts_with(&other.local_path) || other.local_path.starts_with(&folder) {
            bail!(
                "{} overlaps the folder of the connection '{}'",
                folder.display(),
                other.name
            );
        }
    }
    let has_files = folder_has_files(&folder);
    match req.mode {
        Mode::Ingest if !folder.is_dir() => bail!("the source folder {} does not exist", folder.display()),
        Mode::Sync if has_files && !req.merge => bail!(
            "{} already has files in it. In Sync mode, files that are not in the library would be uploaded.\n\
             Use an empty folder, or allow merging if that is what you want.",
            folder.display()
        ),
        _ => {}
    }
    let drive = home.graph()?.resolve_library(req.address).await?;
    let connection = cat.add_connection(
        &name,
        &drive.id,
        &drive.web_url,
        &folder,
        req.mode,
        crate::site::Service::SharePoint,
        crate::remote::HashKind::QuickXor,
    )?;
    Ok(Connected {
        connection,
        drive,
        folder_had_files: has_files,
    })
}

/// There is no saved sign-in for a ShareCraft server. The command line says how to sign
/// in on the command line; the desktop app builds its own text from `server`.
#[derive(Debug)]
pub struct NotSignedIn {
    pub server: String,
}

impl NotSignedIn {
    fn host(&self) -> &str {
        self.server.trim_start_matches("https://").trim_start_matches("http://").trim_end_matches('/')
    }

    /// The wording for the desktop app.
    pub fn app_text(&self) -> String {
        format!("Not signed in to {}. Use the account menu, Sign in to another service.", self.host())
    }
}

impl std::fmt::Display for NotSignedIn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Not signed in to {0}. Run: drivecraft login {0}", self.server)
    }
}

impl std::error::Error for NotSignedIn {}

/// A ShareCraft server refused this computer's key during a run: the computer was
/// removed in ShareCraft, or its sign-in expired. The command line says how to sign in
/// again; the desktop app builds its own text from `server`.
#[derive(Debug)]
pub struct SignedOut {
    pub server: String,
}

impl SignedOut {
    fn host(&self) -> &str {
        self.server.trim_start_matches("https://").trim_start_matches("http://").trim_end_matches('/')
    }

    /// The wording for the desktop app.
    pub fn app_text(&self) -> String {
        format!(
            "Signed out of {}: this computer was removed in ShareCraft or its sign-in expired. \
             Use the account menu, Sign in to another service.",
            self.host()
        )
    }
}

impl std::fmt::Display for SignedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Signed out of {0}: this computer was removed in ShareCraft or its sign-in expired. Run: drivecraft login {0}",
            self.server.trim_end_matches('/')
        )
    }
}

impl std::error::Error for SignedOut {}

/// What is said when a Microsoft-only feature is asked of a ShareCraft library.
pub const NOT_FOR_SHARECRAFT: &str = "Not available for ShareCraft libraries yet.";

/// Stops a feature that only works with Microsoft 365 libraries (seeds, permissions,
/// check-out, the recycle bin, details) from being used on a ShareCraft one.
pub fn microsoft_only(conn: &Connection) -> Result<()> {
    if conn.service == Service::ShareCraft {
        bail!("{NOT_FOR_SHARECRAFT}");
    }
    Ok(())
}

/// The server a ShareCraft connection belongs to, as the connection keeps it. Never a key.
fn server_of(conn: &Connection) -> &str {
    conn.web_url.trim_end_matches('/')
}

impl Home {
    /// The saved sign-in for a ShareCraft server.
    pub fn sharecraft_signin(&self, server: &str) -> Result<crate::sharecraft_auth::ShareCraftSignIn> {
        let server = server.trim_end_matches('/');
        crate::sharecraft_auth::load(&self.sharecraft_store())?
            .into_iter()
            .find(|s| s.server.as_str().trim_end_matches('/') == server)
            .ok_or_else(|| NotSignedIn { server: server.to_string() }.into())
    }

    /// The server a person typed, as it is stored. With a scheme typed, exactly that.
    /// Without one, a server this computer is signed in to that has the same host (and
    /// the same port, if one was typed), https first; otherwise `https://` as typed.
    pub fn resolve_sharecraft(&self, typed: &str) -> Result<url::Url> {
        let asked = crate::site::sharecraft_server(typed)?;
        if typed.contains("://") {
            return Ok(asked);
        }
        let signed = crate::sharecraft_auth::load(&self.sharecraft_store()).unwrap_or_default();
        let mut found: Vec<url::Url> = signed
            .into_iter()
            .map(|s| s.server)
            .filter(|s| {
                s.host_str() == asked.host_str()
                    && (asked.port().is_none() || s.port_or_known_default() == asked.port_or_known_default())
            })
            .collect();
        found.sort_by_key(|s| s.scheme() != "https");
        Ok(found.into_iter().next().unwrap_or(asked))
    }

    /// A ShareCraft connection's server, with this computer's key for it.
    pub fn sharecraft_remote(&self, conn: &Connection) -> Result<ShareCraftRemote> {
        let signed = self.sharecraft_signin(server_of(conn))?;
        Ok(ShareCraftRemote::new(signed.server, signed.key))
    }

    /// The server a connection talks to. Microsoft connections share `graph`.
    pub fn remote_for(&self, conn: &Connection) -> Result<AnyRemote<Authenticator>> {
        match conn.service {
            Service::SharePoint => Ok(AnyRemote::Graph(self.graph()?)),
            Service::ShareCraft => Ok(AnyRemote::ShareCraft(self.sharecraft_remote(conn)?)),
        }
    }
}

/// What the user asked for when connecting a ShareCraft library.
pub struct ShareCraftConnect<'a> {
    pub server: &'a url::Url,
    /// `<site>/<library>` as the server lists them, or the library's id.
    pub library: &'a str,
    /// The local folder. When absent, one named for the library is made inside `parent`.
    pub folder: Option<&'a Path>,
    pub parent: &'a Path,
    pub mode: Mode,
    pub name: Option<&'a str>,
    pub merge: bool,
    /// The person already agreed to an on-demand library's size (`--yes`).
    pub yes: bool,
}

pub struct ShareCraftConnected {
    pub connection: Connection,
    pub library: LibraryInfo,
    pub folder_had_files: bool,
    /// The folder holding the copies opened from links, when an opened-files connection of this
    /// library was replaced by this one: they stay on disk but are no longer kept in step.
    pub old_opened_folder: Option<PathBuf>,
}

/// A connection that only keeps files opened from links has no mode of its own to change.
pub fn refuse_mode_change(conn: &Connection) -> Result<()> {
    if conn.opened_only {
        bail!("'{}' only keeps files you opened from ShareCraft links, so its mode cannot be changed. Connect the library to keep it in step.", conn.name);
    }
    Ok(())
}

/// Before an opened-files connection is removed: waits for a running synchronization, then
/// refuses while any opened file in it has changes not yet sent. Returns the lock to hold
/// until the connection is removed (None for other connections). Disk files are never touched.
pub async fn guard_disconnect(home: &Home, cat: &crate::catalog::Catalog, conn: &Connection) -> Result<Option<std::fs::File>> {
    if !conn.opened_only {
        return Ok(None);
    }
    let lock = home.sync_lock_waiting().await.map_err(|e| match e.downcast_ref::<LockBusy>() {
        Some(_) => anyhow!("DriveCraft is synchronizing right now. Try again in a moment."),
        None => e,
    })?;
    if cat.opened_files(conn.id)?.iter().any(|f| f.unsent) {
        bail!("Some files you opened from ShareCraft have changes that have not been sent yet. Open them again from ShareCraft so they are sent, then disconnect.");
    }
    Ok(Some(lock))
}

pub fn folder_name(s: &str) -> String {
    let n: String = s
        .chars()
        .map(|c| if matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || c.is_control() { '_' } else { c })
        .collect();
    let n = n.trim().trim_end_matches('.').to_string();
    if n.is_empty() { "library".into() } else { n }
}

pub(crate) fn overlapping<'c>(all: &'c [Connection], folder: &Path) -> Option<&'c Connection> {
    all.iter().find(|o| folder.starts_with(&o.local_path) || o.local_path.starts_with(folder))
}

fn pick_library<'l>(libs: &'l [LibraryInfo], asked: &str, server: &str) -> Result<&'l LibraryInfo> {
    let asked = asked.trim();
    if let Some(l) = libs.iter().find(|l| l.id.eq_ignore_ascii_case(asked)) {
        return Ok(l);
    }
    let named: Vec<&LibraryInfo> = libs
        .iter()
        .filter(|l| format!("{}/{}", l.site, l.name).eq_ignore_ascii_case(asked))
        .collect();
    match named.as_slice() {
        [one] => Ok(one),
        [] => {
            let mut said = format!("{server} has no library '{asked}' that you can open.");
            if libs.is_empty() {
                said.push_str(" You can open no libraries there.");
            } else {
                said.push_str(" Libraries you can open:");
                for l in libs {
                    said.push_str(&format!("\n  {}/{}", l.site, l.name));
                }
            }
            bail!("{said}")
        }
        many => {
            let mut said = format!("More than one library is called '{asked}'. Choose one by its id, as in --library <id>:");
            for l in many {
                said.push_str(&format!("\n  {}  ({} files, {})", l.id, l.files, crate::sysinfo::human_bytes(l.size)));
            }
            bail!("{said}")
        }
    }
}

/// Find the library on a ShareCraft server, check the request, and record the connection.
/// `ask` puts a question to the person at a terminal, if there is one; it is used only for
/// an on-demand library, before the first sync of which the person must agree (D258).
pub async fn connect_sharecraft(
    home: &Home,
    req: ShareCraftConnect<'_>,
    ask: Option<&dyn Fn(&LibraryInfo) -> bool>,
) -> Result<ShareCraftConnected> {
    let server = req.server.as_str().trim_end_matches('/').to_string();
    if req.mode == Mode::Ingest {
        bail!("Ingest mode is not available for ShareCraft libraries yet.");
    }
    let remote = ShareCraftRemote::new(req.server.clone(), home.sharecraft_signin(&server)?.key);
    let libs = remote.libraries().await.map_err(|e| anyhow!("could not list the libraries on {server}: {e}"))?;
    let lib = pick_library(&libs, req.library, &server)?.clone();

    // Held until the connection is recorded, so an open from a link cannot slip in between
    // the check for unsent files and the removal of the opened-files connection.
    let _lock = home.sync_lock_waiting().await.map_err(|e| match e.downcast_ref::<LockBusy>() {
        Some(_) => anyhow!("DriveCraft is synchronizing right now. Try again in a moment."),
        None => e,
    })?;
    let cat = home.catalog()?;
    let existing = cat.connections()?;
    // A library that only keeps files opened from links is not a connection of the library.
    let same = |c: &Connection| c.service == Service::ShareCraft && c.drive_id.eq_ignore_ascii_case(&lib.id) && server_of(c) == server;
    if let Some(c) = existing.iter().find(|c| same(c) && !c.opened_only) {
        bail!("{}/{} is already connected as '{}'", lib.site, lib.name, c.name);
    }

    // Where it goes, and what it is called.
    let (folder, default_name) = match req.folder {
        Some(f) => {
            let f = absolute(f)?;
            let n = f.file_name().map(|s| s.to_string_lossy().to_string());
            (f, n)
        }
        None => {
            let parent = absolute(req.parent)?;
            let plain = folder_name(&lib.name);
            let with_site = folder_name(&format!("{} ({})", lib.name, lib.site));
            let free = |n: &str| cat.connection(n).ok().flatten().is_none() && overlapping(&existing, &parent.join(n)).is_none();
            let n = if free(&plain) {
                plain
            } else if free(&with_site) {
                with_site
            } else {
                bail!("This computer already has connections named '{plain}' and '{with_site}'. Choose a folder with --folder.");
            };
            (parent.join(&n), Some(n))
        }
    };
    let name = match req.name.map(str::trim).filter(|n| !n.is_empty()) {
        Some(n) => n.to_string(),
        None => default_name.ok_or_else(|| anyhow!("give the connection a name"))?,
    };
    if cat.connection(&name)?.is_some() {
        bail!("a connection named '{name}' already exists; choose another name");
    }
    let kept_opened: Vec<&Connection> = existing.iter().filter(|c| same(c) && c.opened_only).collect();
    for k in &kept_opened {
        if cat.opened_files(k.id)?.iter().any(|f| f.unsent) {
            bail!("Some files you opened from {}/{} have changes that have not been sent to ShareCraft yet. Open them again from ShareCraft so they are sent, then connect the library.", lib.site, lib.name);
        }
    }
    let others: Vec<Connection> = existing.iter().filter(|c| !kept_opened.iter().any(|k| k.id == c.id)).cloned().collect();
    if let Some(other) = overlapping(&others, &folder) {
        bail!("{} overlaps the folder of the connection '{}'", folder.display(), other.name);
    }
    let has_files = folder_has_files(&folder);
    if req.mode == Mode::Sync && has_files && !req.merge && !lib.read_only {
        bail!(
            "{} already has files in it. In Sync mode, files that are not in the library would be uploaded.\n\
             Use an empty folder, or allow merging if that is what you want.",
            folder.display()
        );
    }

    if lib.on_demand && !req.yes {
        let size = crate::sysinfo::human_bytes(lib.size);
        match ask {
            None => bail!(
                "{}/{} is an on-demand library ({size}, {} files): DriveCraft would copy all of it to this computer. \
                 Run again with --yes to connect it.",
                lib.site,
                lib.name,
                lib.files
            ),
            Some(ask) if !ask(&lib) => bail!("Not connected."),
            Some(_) => {}
        }
    }

    // The files opened from links stay on disk; the synced copy takes over from here.
    for k in &kept_opened {
        cat.remove_connection(k.id)?;
    }

    // One write: a connection is never seen without its read-only flag.
    let connection = cat.add_connection_with(
        &name,
        &lib.id,
        &server,
        &folder,
        req.mode,
        Service::ShareCraft,
        crate::remote::HashKind::Sha256,
        lib.read_only,
        false,
    )?;
    let old_opened_folder = kept_opened.first().map(|k| k.local_path.clone());
    Ok(ShareCraftConnected { connection, library: lib, folder_had_files: has_files, old_opened_folder })
}

/// Find which connection a local file belongs to, its identifier on the server, and
/// its path inside the library. A file in a ShareCraft library is refused: what the
/// callers do with the answer is only possible on Microsoft 365.
pub fn locate_file(home: &Home, file: &Path) -> Result<(Connection, String, String)> {
    let file = absolute(file)?;
    let cat = home.catalog()?;
    for c in cat.connections()? {
        if let Ok(rel) = file.strip_prefix(&c.local_path) {
            microsoft_only(&c)?;
            let rel: Vec<String> = rel
                .components()
                .map(|p| p.as_os_str().to_string_lossy().to_string())
                .collect();
            let rel = rel.join("/");
            let row = cat
                .local_by_path(c.id, &rel)?
                .ok_or_else(|| anyhow!("{rel} has not been synchronized yet, so the server does not know it"))?;
            return Ok((c, row.id, rel));
        }
    }
    bail!("{} is not inside a connected folder", file.display())
}


#[cfg(test)]
mod tests {
    use super::*;

    fn signed(server: &str) -> crate::sharecraft_auth::ShareCraftSignIn {
        crate::sharecraft_auth::ShareCraftSignIn {
            server: url::Url::parse(server).unwrap(),
            key: "k".into(),
            key_id: "id".into(),
            person: crate::remote::Identity { user_id: "u".into(), name: "Alex".into(), groups: None },
        }
    }

    #[test]
    fn millisecond_settings_are_clamped() {
        assert_eq!(clamp_ms(None, 60_000, 0, 60_000), 60_000);
        assert_eq!(clamp_ms(Some("abc"), 60_000, 0, 60_000), 60_000);
        assert_eq!(clamp_ms(Some("0"), 60_000, 0, 60_000), 0);
        assert_eq!(clamp_ms(Some("999999999"), 60_000, 0, 60_000), 60_000);
        assert_eq!(clamp_ms(Some("5"), 5_000, 100, 30_000), 100);
        assert_eq!(clamp_ms(Some("31000"), 5_000, 100, 30_000), 30_000);
        assert_eq!(clamp_ms(Some(" 2500 "), 5_000, 100, 30_000), 2_500);
    }

    #[test]
    fn not_signed_in_texts_are_pinned() {
        let e = NotSignedIn { server: "http://192.168.1.5:8080".into() };
        assert_eq!(e.to_string(), "Not signed in to http://192.168.1.5:8080. Run: drivecraft login http://192.168.1.5:8080");
        assert_eq!(e.app_text(), "Not signed in to 192.168.1.5:8080. Use the account menu, Sign in to another service.");
    }

    #[test]
    fn missing_sign_in_is_a_not_signed_in_error() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home { dir: dir.path().to_path_buf() };
        let err = home.sharecraft_signin("https://x.example/").unwrap_err();
        assert_eq!(err.downcast_ref::<NotSignedIn>().unwrap().server, "https://x.example");
    }

    #[test]
    fn typed_without_scheme_finds_the_stored_http_server() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home { dir: dir.path().to_path_buf() };
        crate::sharecraft_auth::save(&home.sharecraft_store(), &signed("http://192.168.1.5:8080")).unwrap();
        crate::sharecraft_auth::save(&home.sharecraft_store(), &signed("https://corp.example")).unwrap();
        let r = |t: &str| home.resolve_sharecraft(t).unwrap().to_string();
        assert_eq!(r("192.168.1.5:8080"), "http://192.168.1.5:8080/");
        // A typed scheme is respected, stored or not.
        assert_eq!(r("https://192.168.1.5:8080"), "https://192.168.1.5:8080/");
        assert_eq!(r("corp.example"), "https://corp.example/");
        // Nothing stored: https, as before.
        assert_eq!(r("other.example"), "https://other.example/");
        // A different port is a different server.
        assert_eq!(r("192.168.1.5:9000"), "https://192.168.1.5:9000/");
    }
}