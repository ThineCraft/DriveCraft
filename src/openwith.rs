//! Adding the four Craft apps to Windows' "Open with" lists, for the signed-in user
//! only (HKCU, no administrator needed).
//!
//! What is written, below `root` (normally `Software\Classes`), for each app and kind:
//!
//! * a ProgId `ThineCraft.<App>.<kind>` (the kind is the extension without its dot,
//!   e.g. `ThineCraft.GridCraft.xlsx`) with a friendly name and
//!   `shell\open\command` = `"<install dir>\<exe>" -- "%1"` (the `--` convention of
//!   `opener::launch_args`);
//! * the value `<ProgId>` in `.<kind>\OpenWithProgids`;
//! * `Applications\<exe>` with `FriendlyAppName`, a `SupportedTypes` key holding each
//!   `.<kind>`, and the same `shell\open\command`.
//!
//! The default value of an `.<kind>` key is never written or changed (design D419):
//! the apps are offered, never made the default.

use crate::apptable::CraftApp;
use anyhow::Result;
use std::path::Path;

/// Where file kinds and programs are registered for the current user.
pub const CLASSES_ROOT: &str = r"Software\Classes";

const ALL: [CraftApp; 4] = [
    CraftApp::GridCraft,
    CraftApp::WordCraft,
    CraftApp::PdfCraft,
    CraftApp::SolidCraft,
];

/// The name shown in "Open with" and the Start menu.
pub fn label(app: CraftApp) -> &'static str {
    match app {
        CraftApp::GridCraft => "GridCraft",
        CraftApp::WordCraft => "WordCraft",
        CraftApp::PdfCraft => "PdfCraft",
        CraftApp::SolidCraft => "SolidCraft",
    }
}

/// The kinds (extensions without the dot) each app lists in its own installer.
pub fn kinds(app: CraftApp) -> &'static [&'static str] {
    match app {
        CraftApp::GridCraft => &["xlsx", "xlsm", "xlsb", "ods", "csv", "tsv"],
        CraftApp::WordCraft => &[
            "docx", "docm", "dotx", "dotm", "doc", "dot", "rtf", "odt", "md", "txt",
        ],
        CraftApp::PdfCraft => &["pdf"],
        CraftApp::SolidCraft => &["sc", "scprt", "scasm", "scdwg"],
    }
}

/// The ProgId for one app and kind.
pub fn prog_id(app: CraftApp, kind: &str) -> String {
    format!("ThineCraft.{}.{kind}", label(app))
}

/// The open command: `"<dir>\<exe>" -- "%1"`.
pub fn open_command(install_dir: &Path, app: CraftApp) -> String {
    format!(
        "\"{}\" -- \"%1\"",
        install_dir.join(app.exe_name()).display()
    )
}

/// Whether `command` starts the app from `install_dir` (compared without regard to case).
fn points_into(command: &str, install_dir: &Path, app: CraftApp) -> bool {
    let ours = format!("\"{}\"", install_dir.join(app.exe_name()).display()).to_lowercase();
    command.to_lowercase().starts_with(&ours)
}

/// Put the four apps into "Open with", pointing at the exes in `install_dir`.
/// Safe to run again: the same values are written over themselves.
///
/// One failed write does not stop the rest: an app's own key or one kind's entries are
/// skipped on error and everything else is still tried. Gives back one line per failure
/// (empty when all went well), for the caller to log.
pub fn register(install_dir: &Path, root: &str) -> Vec<String> {
    register_with(
        install_dir,
        root,
        &|exe| imp::machine_key_exists(&format!(r"Software\Classes\Applications\{exe}")),
        &imp::set_text,
    )
}

/// `register` with the check for a per-machine `Applications\<exe>` (HKLM, read only,
/// never written) given as `machine_has(exe)`, so tests don't depend on this PC's HKLM,
/// and the registry write given as `set(path, name, text)`, so a test can make one fail.
fn register_with(
    install_dir: &Path,
    root: &str,
    machine_has: &dyn Fn(&str) -> bool,
    set: &dyn Fn(&str, &str, &str) -> Result<()>,
) -> Vec<String> {
    let mut failures = Vec::new();
    for app in ALL {
        let command = open_command(install_dir, app);
        let exe = app.exe_name();
        let app_key = format!(r"{root}\Applications\{exe}");
        // The fork's own installer may already own this key: then it is left whole.
        // Ours only if absent everywhere, or readable and pointing into this folder; a key
        // in any other state (no command, an unreadable one, or a per-machine key) is foreign.
        let own_app_key = !machine_has(exe)
            && (!imp::key_exists(&app_key)
                || imp::get_text(&format!(r"{app_key}\shell\open\command"), "")
                    .is_some_and(|c| points_into(&c, install_dir, app)));
        if own_app_key {
            let wrote = set(&app_key, "FriendlyAppName", label(app))
                .and_then(|()| set(&format!(r"{app_key}\shell\open\command"), "", &command));
            if let Err(e) = wrote {
                failures.push(format!("{}: could not write its program entry: {e:#}", label(app)));
            }
        }
        for kind in kinds(app) {
            let id = prog_id(app, kind);
            let id_key = format!(r"{root}\{id}");
            let wrote = set(&id_key, "", &format!("{} .{kind} file", label(app)))
                .and_then(|()| set(&format!(r"{id_key}\shell\open\command"), "", &command))
                .and_then(|()| set(&format!(r"{root}\.{kind}\OpenWithProgids"), &id, ""))
                .and_then(|()| {
                    if own_app_key {
                        set(&format!(r"{app_key}\SupportedTypes"), &format!(".{kind}"), "")
                    } else {
                        Ok(())
                    }
                });
            if let Err(e) = wrote {
                failures.push(format!("{} .{kind}: {e:#}", label(app)));
            }
        }
    }
    failures
}

/// Tell Explorer that file associations changed, so "Open with" refreshes without a
/// restart. Called by the installer and uninstaller paths only (never by tests).
pub fn notify_changed() {
    imp::notify_assoc_changed();
}

/// Take out only what points into `install_dir`. A ProgId or `Applications\<exe>` that
/// starts the app from somewhere else, an Office ProgId, and every default value stay.
/// Gives back how many keys it removed.
pub fn unregister_if_ours(install_dir: &Path, root: &str) -> Result<usize> {
    let mut removed = 0;
    for app in ALL {
        let app_key = format!(r"{root}\Applications\{}", app.exe_name());
        let cmd = imp::get_text(&format!(r"{app_key}\shell\open\command"), "");
        if cmd
            .as_deref()
            .is_some_and(|c| points_into(c, install_dir, app))
        {
            imp::delete_tree(&app_key)?;
            removed += 1;
        }
        for kind in kinds(app) {
            let id = prog_id(app, kind);
            let id_key = format!(r"{root}\{id}");
            let cmd = imp::get_text(&format!(r"{id_key}\shell\open\command"), "");
            match cmd {
                Some(c) if points_into(&c, install_dir, app) => {
                    imp::delete_tree(&id_key)?;
                    imp::delete_value(&format!(r"{root}\.{kind}\OpenWithProgids"), &id)?;
                    removed += 1;
                }
                // The ProgId is gone but its listing was left behind: the name is ours.
                None => imp::delete_value(&format!(r"{root}\.{kind}\OpenWithProgids"), &id)?,
                Some(_) => {}
            }
        }
    }
    Ok(removed)
}

#[cfg(not(windows))]
mod imp {
    use anyhow::Result;
    pub fn set_text(_: &str, _: &str, _: &str) -> Result<()> {
        Ok(())
    }
    pub fn get_text(_: &str, _: &str) -> Option<String> {
        None
    }
    pub fn delete_tree(_: &str) -> Result<()> {
        Ok(())
    }
    pub fn delete_value(_: &str, _: &str) -> Result<()> {
        Ok(())
    }
    pub fn key_exists(_: &str) -> bool {
        false
    }
    pub fn machine_key_exists(_: &str) -> bool {
        false
    }
    pub fn notify_assoc_changed() {}
}

#[cfg(windows)]
mod imp {
    use anyhow::Result;
    use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS};
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, REG_SZ, RRF_NOEXPAND,
        RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ, RegCloseKey, RegCreateKeyW, RegDeleteKeyValueW,
        RegDeleteTreeW, RegGetValueW, RegOpenKeyExW, RegSetValueExW,
    };
    use windows::core::PCWSTR;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    /// Write a text value (`name` empty is the default value), creating the key.
    pub fn set_text(path: &str, name: &str, text: &str) -> Result<()> {
        let data: Vec<u8> = wide(text).iter().flat_map(|c| c.to_le_bytes()).collect();
        unsafe {
            let mut key = HKEY::default();
            RegCreateKeyW(HKEY_CURRENT_USER, PCWSTR(wide(path).as_ptr()), &mut key).ok()?;
            let out =
                RegSetValueExW(key, PCWSTR(wide(name).as_ptr()), None, REG_SZ, Some(&data)).ok();
            let _ = RegCloseKey(key);
            Ok(out?)
        }
    }

    /// A text value of a key (REG_SZ, or REG_EXPAND_SZ left unexpanded, of any length);
    /// `name` empty is the default value.
    pub fn get_text(path: &str, name: &str) -> Option<String> {
        let path_w = wide(path);
        let name_w = wide(name);
        let value = if name.is_empty() {
            PCWSTR::null()
        } else {
            PCWSTR(name_w.as_ptr())
        };
        let flags = RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_NOEXPAND;
        unsafe {
            let mut len = 0u32;
            let got = RegGetValueW(
                HKEY_CURRENT_USER,
                PCWSTR(path_w.as_ptr()),
                value,
                flags,
                None,
                None,
                Some(&mut len),
            );
            if got != ERROR_SUCCESS {
                return None;
            }
            let mut data = vec![0u16; len as usize / 2 + 1];
            let mut len = (data.len() * 2) as u32;
            let got = RegGetValueW(
                HKEY_CURRENT_USER,
                PCWSTR(path_w.as_ptr()),
                value,
                flags,
                None,
                Some(data.as_mut_ptr().cast()),
                Some(&mut len),
            );
            if got != ERROR_SUCCESS {
                return None;
            }
            let n = (len as usize / 2).saturating_sub(1);
            Some(String::from_utf16_lossy(&data[..n]))
        }
    }

    fn exists_in(hive: HKEY, path: &str) -> bool {
        unsafe {
            let mut key = HKEY::default();
            let got = RegOpenKeyExW(hive, PCWSTR(wide(path).as_ptr()), None, KEY_READ, &mut key);
            if got == ERROR_SUCCESS {
                let _ = RegCloseKey(key);
            }
            got == ERROR_SUCCESS
        }
    }

    /// Write a REG_EXPAND_SZ value (default value), for tests.
    #[cfg(test)]
    pub fn set_expand(path: &str, text: &str) {
        use windows::Win32::System::Registry::REG_EXPAND_SZ;
        let data: Vec<u8> = wide(text).iter().flat_map(|c| c.to_le_bytes()).collect();
        unsafe {
            let mut key = HKEY::default();
            RegCreateKeyW(HKEY_CURRENT_USER, PCWSTR(wide(path).as_ptr()), &mut key)
                .ok()
                .unwrap();
            RegSetValueExW(key, PCWSTR::null(), None, REG_EXPAND_SZ, Some(&data))
                .ok()
                .unwrap();
            let _ = RegCloseKey(key);
        }
    }

    /// Whether a key exists below HKCU.
    pub fn key_exists(path: &str) -> bool {
        exists_in(HKEY_CURRENT_USER, path)
    }

    /// `SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, null, null)`.
    pub fn notify_assoc_changed() {
        use windows::Win32::UI::Shell::{SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify};
        unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None) };
    }

    /// Whether a key exists below HKLM (read only; HKLM is never written).
    pub fn machine_key_exists(path: &str) -> bool {
        exists_in(HKEY_LOCAL_MACHINE, path)
    }
    pub fn delete_tree(path: &str) -> Result<()> {
        let got = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(wide(path).as_ptr())) };
        if got == ERROR_SUCCESS || got == ERROR_FILE_NOT_FOUND || got == ERROR_PATH_NOT_FOUND {
            Ok(())
        } else {
            Err(anyhow::anyhow!("could not remove registry key {path}"))
        }
    }

    pub fn delete_value(path: &str, name: &str) -> Result<()> {
        let got = unsafe {
            RegDeleteKeyValueW(
                HKEY_CURRENT_USER,
                PCWSTR(wide(path).as_ptr()),
                PCWSTR(wide(name).as_ptr()),
            )
        };
        if got == ERROR_SUCCESS || got == ERROR_FILE_NOT_FOUND || got == ERROR_PATH_NOT_FOUND {
            Ok(())
        } else {
            Err(anyhow::anyhow!(
                "could not remove registry value {name} of {path}"
            ))
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    /// A scratch registry tree below HKCU, removed afterwards. Never the real `Software\Classes`.
    struct TestRoot(String);
    impl TestRoot {
        fn new() -> Self {
            let n = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            TestRoot(format!(
                r"Software\DriveCraftTest\{}-{n}",
                std::process::id()
            ))
        }
    }
    impl Drop for TestRoot {
        fn drop(&mut self) {
            imp::delete_tree(&self.0).unwrap();
        }
    }

    const DIR: &str = r"C:\Apps\DriveCraft";

    /// `register` with no per-machine key anywhere: tests never read the real HKLM.
    fn register(install_dir: &Path, root: &str) -> Vec<String> {
        register_with(install_dir, root, &|_| false, &imp::set_text)
    }

    fn text(root: &str, rel: &str, name: &str) -> Option<String> {
        imp::get_text(&format!(r"{root}\{rel}"), name)
    }

    #[test]
    fn register_writes_prog_ids_and_open_with() {
        let r = TestRoot::new();
        assert!(register(Path::new(DIR), &r.0).is_empty());
        let cmd = r#""C:\Apps\DriveCraft\gridcraft.exe" -- "%1""#;
        assert_eq!(
            text(&r.0, "ThineCraft.GridCraft.xlsx", "").unwrap(),
            "GridCraft .xlsx file"
        );
        assert_eq!(
            text(&r.0, r"ThineCraft.GridCraft.xlsx\shell\open\command", "").unwrap(),
            cmd
        );
        assert_eq!(
            text(&r.0, r".xlsx\OpenWithProgids", "ThineCraft.GridCraft.xlsx").unwrap(),
            ""
        );
        assert_eq!(
            text(&r.0, r"Applications\gridcraft.exe", "FriendlyAppName").unwrap(),
            "GridCraft"
        );
        assert_eq!(
            text(&r.0, r"Applications\gridcraft.exe\shell\open\command", "").unwrap(),
            cmd
        );
        assert!(text(&r.0, r"Applications\gridcraft.exe\SupportedTypes", ".tsv").is_some());
        // The other three apps, one kind each.
        assert!(text(&r.0, r".txt\OpenWithProgids", "ThineCraft.WordCraft.txt").is_some());
        assert!(text(&r.0, r".pdf\OpenWithProgids", "ThineCraft.PdfCraft.pdf").is_some());
        assert_eq!(
            text(&r.0, r"Applications\solidcraft.exe\shell\open\command", "").unwrap(),
            r#""C:\Apps\DriveCraft\solidcraft.exe" -- "%1""#
        );
        assert!(
            text(
                &r.0,
                r".scdwg\OpenWithProgids",
                "ThineCraft.SolidCraft.scdwg"
            )
            .is_some()
        );
    }

    #[test]
    fn register_never_touches_a_default() {
        let r = TestRoot::new();
        imp::set_text(&format!(r"{}\.xlsx", r.0), "", "Excel.Sheet.12").unwrap();
        assert!(register(Path::new(DIR), &r.0).is_empty());
        assert_eq!(text(&r.0, ".xlsx", "").unwrap(), "Excel.Sheet.12");
        // A kind with no default stays without one.
        assert!(text(&r.0, ".pdf", "").is_none());
        assert!(text(&r.0, ".csv", "").is_none());
        // And again after removing.
        unregister_if_ours(Path::new(DIR), &r.0).unwrap();
        assert_eq!(text(&r.0, ".xlsx", "").unwrap(), "Excel.Sheet.12");
        assert!(text(&r.0, ".pdf", "").is_none());
    }

    #[test]
    fn register_twice_changes_nothing() {
        let r = TestRoot::new();
        assert!(register(Path::new(DIR), &r.0).is_empty());
        let probe = |r: &str| {
            vec![
                text(r, "ThineCraft.WordCraft.docx", ""),
                text(r, r"ThineCraft.WordCraft.docx\shell\open\command", ""),
                text(r, r".docx\OpenWithProgids", "ThineCraft.WordCraft.docx"),
                text(r, r"Applications\wordcraft.exe\SupportedTypes", ".md"),
                text(r, r"Applications\wordcraft.exe\shell\open\command", ""),
            ]
        };
        let first = probe(&r.0);
        assert!(register(Path::new(DIR), &r.0).is_empty());
        assert_eq!(probe(&r.0), first);
        assert!(first.iter().all(|v| v.is_some()));
    }

    #[test]
    fn unregister_removes_ours_and_leaves_others() {
        let r = TestRoot::new();
        imp::set_text(
            &format!(r"{}\.xlsx\OpenWithProgids", r.0),
            "Excel.Sheet.12",
            "",
        )
        .unwrap();
        imp::set_text(
            &format!(r"{}\Applications\EXCEL.EXE\shell\open\command", r.0),
            "",
            r#""C:\O\EXCEL.EXE" "%1""#,
        )
        .unwrap();
        assert!(register(Path::new(DIR), &r.0).is_empty());
        let removed = unregister_if_ours(Path::new(r"c:\apps\drivecraft"), &r.0).unwrap();
        assert!(removed > 4);
        assert!(text(&r.0, "ThineCraft.GridCraft.xlsx", "").is_none());
        assert!(text(&r.0, r".xlsx\OpenWithProgids", "ThineCraft.GridCraft.xlsx").is_none());
        assert!(text(&r.0, r"Applications\gridcraft.exe\shell\open\command", "").is_none());
        assert!(text(&r.0, r"Applications\gridcraft.exe\SupportedTypes", ".csv").is_none());
        assert!(text(&r.0, r".pdf\OpenWithProgids", "ThineCraft.PdfCraft.pdf").is_none());
        assert_eq!(
            text(&r.0, r".xlsx\OpenWithProgids", "Excel.Sheet.12").unwrap(),
            ""
        );
        assert!(text(&r.0, r"Applications\EXCEL.EXE\shell\open\command", "").is_some());
        // Removing again is fine and removes nothing.
        assert_eq!(unregister_if_ours(Path::new(DIR), &r.0).unwrap(), 0);
    }

    #[test]
    fn a_fork_installers_applications_key_is_left_whole() {
        let r = TestRoot::new();
        let msi = r#""C:\Program Files\PdfCraft\pdfcraft.exe" "%1""#;
        let icon = r"C:\Program Files\PdfCraft\pdfcraft.exe,0";
        let key = format!(r"{}\Applications\pdfcraft.exe", r.0);
        imp::set_text(&format!(r"{key}\shell\open\command"), "", msi).unwrap();
        imp::set_text(&format!(r"{key}\DefaultIcon"), "", icon).unwrap();
        imp::set_text(&key, "FriendlyAppName", "PdfCraft MSI").unwrap();
        let check = || {
            let app = r"Applications\pdfcraft.exe";
            assert_eq!(
                text(&r.0, &format!(r"{app}\shell\open\command"), "").unwrap(),
                msi
            );
            assert_eq!(
                text(&r.0, &format!(r"{app}\DefaultIcon"), "").unwrap(),
                icon
            );
            assert_eq!(text(&r.0, app, "FriendlyAppName").unwrap(), "PdfCraft MSI");
            assert!(text(&r.0, &format!(r"{app}\SupportedTypes"), ".pdf").is_none());
        };
        assert!(register(Path::new(DIR), &r.0).is_empty());
        check();
        // Still offered through its ProgId.
        assert!(text(&r.0, r".pdf\OpenWithProgids", "ThineCraft.PdfCraft.pdf").is_some());
        unregister_if_ours(Path::new(DIR), &r.0).unwrap();
        check();
        assert!(text(&r.0, r".pdf\OpenWithProgids", "ThineCraft.PdfCraft.pdf").is_none());
    }

    #[test]
    fn a_key_with_no_command_is_left_whole() {
        let r = TestRoot::new();
        let icon = r"C:\Program Files\PdfCraft\pdfcraft.exe,0";
        imp::set_text(
            &format!(r"{}\Applications\pdfcraft.exe\DefaultIcon", r.0),
            "",
            icon,
        )
        .unwrap();
        assert!(register(Path::new(DIR), &r.0).is_empty());
        let app = r"Applications\pdfcraft.exe";
        assert!(text(&r.0, &format!(r"{app}\shell\open\command"), "").is_none());
        assert!(text(&r.0, app, "FriendlyAppName").is_none());
        unregister_if_ours(Path::new(DIR), &r.0).unwrap();
        assert_eq!(
            text(&r.0, &format!(r"{app}\DefaultIcon"), "").unwrap(),
            icon
        );
        assert!(text(&r.0, r".pdf\OpenWithProgids", "ThineCraft.PdfCraft.pdf").is_none());
    }

    #[test]
    fn an_expand_sz_foreign_command_is_left_whole() {
        let r = TestRoot::new();
        let cmd = r#""%ProgramFiles%\WordCraft\wordcraft.exe" "%1""#;
        let key = format!(r"{}\Applications\wordcraft.exe", r.0);
        imp::set_expand(&format!(r"{key}\shell\open\command"), cmd);
        imp::set_text(&format!(r"{key}\DefaultIcon"), "", "icon").unwrap();
        // Read back unexpanded, not as absent.
        assert_eq!(
            text(&r.0, r"Applications\wordcraft.exe\shell\open\command", "").unwrap(),
            cmd
        );
        assert!(register(Path::new(DIR), &r.0).is_empty());
        unregister_if_ours(Path::new(DIR), &r.0).unwrap();
        let app = r"Applications\wordcraft.exe";
        assert_eq!(
            text(&r.0, &format!(r"{app}\shell\open\command"), "").unwrap(),
            cmd
        );
        assert_eq!(
            text(&r.0, &format!(r"{app}\DefaultIcon"), "").unwrap(),
            "icon"
        );
        assert!(text(&r.0, app, "FriendlyAppName").is_none());
    }

    #[test]
    fn a_long_command_reads_whole() {
        let r = TestRoot::new();
        let cmd = format!("\"C:\\{}\\x.exe\"", "a".repeat(3000));
        imp::set_text(&format!(r"{}\K\shell\open\command", r.0), "", &cmd).unwrap();
        assert_eq!(text(&r.0, r"K\shell\open\command", "").unwrap(), cmd);
    }

    #[test]
    fn a_per_machine_applications_key_makes_register_skip_ours() {
        let r = TestRoot::new();
        // A stand-in for HKLM: a key in the scratch tree.
        let machine = format!(r"{}\FakeHklm", r.0);
        imp::set_text(
            &format!(r"{machine}\pdfcraft.exe\shell\open\command"),
            "",
            "msi",
        )
        .unwrap();
        let probe = |exe: &str| imp::key_exists(&format!(r"{machine}\{exe}"));
        assert!(register_with(Path::new(DIR), &r.0, &probe, &imp::set_text).is_empty());
        assert!(text(&r.0, r"Applications\pdfcraft.exe\shell\open\command", "").is_none());
        // Still offered through its ProgId; the other apps get their keys.
        assert!(text(&r.0, r".pdf\OpenWithProgids", "ThineCraft.PdfCraft.pdf").is_some());
        assert!(text(&r.0, r"ThineCraft.PdfCraft.pdf\shell\open\command", "").is_some());
        assert!(text(&r.0, r"Applications\gridcraft.exe\shell\open\command", "").is_some());
    }
    #[test]
    fn a_failed_write_is_reported_and_the_rest_is_still_registered() {
        let r = TestRoot::new();
        // Writes for PdfCraft's program entry and WordCraft's .md kind fail.
        let set = |path: &str, name: &str, text: &str| -> Result<()> {
            if path.contains(r"Applications\pdfcraft.exe") || path.contains("ThineCraft.WordCraft.md") {
                anyhow::bail!("injected failure for {path}");
            }
            imp::set_text(path, name, text)
        };
        let failures = register_with(Path::new(DIR), &r.0, &|_| false, &set);
        // WordCraft .md, PdfCraft program entry, and PdfCraft .pdf (its SupportedTypes write).
        assert_eq!(failures.len(), 3, "{failures:?}");
        assert!(failures.iter().any(|f| f.starts_with("PdfCraft:")));
        assert!(failures.iter().any(|f| f.starts_with("WordCraft .md:")));
        // Everything else went in, including what comes after each failure.
        assert!(text(&r.0, r"Applications\gridcraft.exe\shell\open\command", "").is_some());
        assert!(text(&r.0, r".pdf\OpenWithProgids", "ThineCraft.PdfCraft.pdf").is_some());
        assert!(text(&r.0, r".txt\OpenWithProgids", "ThineCraft.WordCraft.txt").is_some());
        assert!(text(&r.0, r".md\OpenWithProgids", "ThineCraft.WordCraft.md").is_none());
        assert!(text(&r.0, r".scdwg\OpenWithProgids", "ThineCraft.SolidCraft.scdwg").is_some());
    }

    #[test]
    fn unregister_leaves_another_install_alone() {
        let r = TestRoot::new();
        assert!(register(Path::new(r"C:\Other\DriveCraft"), &r.0).is_empty());
        assert_eq!(unregister_if_ours(Path::new(DIR), &r.0).unwrap(), 0);
        // A folder that only starts the same way is not ours either.
        assert_eq!(
            unregister_if_ours(Path::new(r"C:\Other\Drive"), &r.0).unwrap(),
            0
        );
        assert!(text(&r.0, r".docx\OpenWithProgids", "ThineCraft.WordCraft.docx").is_some());
        assert!(text(&r.0, r"Applications\pdfcraft.exe\shell\open\command", "").is_some());
    }
}
