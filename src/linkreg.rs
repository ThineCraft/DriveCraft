//! Registering the `drivecraft:` link with Windows, for the signed-in user only (HKCU,
//! no administrator needed), so a ShareCraft page's "Open in desktop" reaches DriveCraft.

use anyhow::Result;
use std::path::Path;

/// Where the app registers itself.
pub const APP_ROOT: &str = r"Software\Classes\drivecraft";

/// Point the `drivecraft:` link at `app_exe`. `root` is the registry key below HKCU.
pub fn register(app_exe: &Path, root: &str) -> Result<()> {
    imp::register(app_exe, root)
}

/// Remove the registration (the whole key).
pub fn unregister(root: &str) -> Result<()> {
    imp::unregister(root)
}

/// Remove the registration only when it points at `app_exe` (compared without regard to
/// case), so another install's registration is left alone. Gives back whether it removed.
pub fn unregister_if_ours(root: &str, app_exe: &Path) -> Result<bool> {
    let ours = app_exe.to_string_lossy().to_lowercase();
    match registered_command(root) {
        Some(c) if !ours.is_empty() && c.to_lowercase().contains(&ours) => {
            unregister(root)?;
            Ok(true)
        }
        _ => Ok(false),
    }
}
/// The `shell\open\command` value, if registered.
pub fn registered_command(root: &str) -> Option<String> {
    imp::registered_command(root)
}

#[cfg(not(windows))]
mod imp {
    use super::*;
    pub fn register(_: &Path, _: &str) -> Result<()> {
        Ok(())
    }
    pub fn unregister(_: &str) -> Result<()> {
        Ok(())
    }
    pub fn registered_command(_: &str) -> Option<String> {
        None
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyW, RegDeleteTreeW, RegGetValueW, RegSetValueExW, HKEY, HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ,
    };

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    fn set_text(path: &str, name: &str, text: &str) -> Result<()> {
        let data: Vec<u8> = wide(text).iter().flat_map(|c| c.to_le_bytes()).collect();
        unsafe {
            let mut key = HKEY::default();
            RegCreateKeyW(HKEY_CURRENT_USER, PCWSTR(wide(path).as_ptr()), &mut key).ok()?;
            let out = RegSetValueExW(key, PCWSTR(wide(name).as_ptr()), None, REG_SZ, Some(&data)).ok();
            let _ = RegCloseKey(key);
            Ok(out?)
        }
    }

    /// A text value of a key; `name` empty is the default value.
    pub fn get_text(path: &str, name: &str) -> Option<String> {
        unsafe {
            let mut data = vec![0u16; 2048];
            let mut len = (data.len() * 2) as u32;
            let name_w = wide(name);
            let got = RegGetValueW(
                HKEY_CURRENT_USER,
                PCWSTR(wide(path).as_ptr()),
                if name.is_empty() { PCWSTR::null() } else { PCWSTR(name_w.as_ptr()) },
                RRF_RT_REG_SZ,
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

    pub fn register(app_exe: &Path, root: &str) -> Result<()> {
        let app = app_exe.to_string_lossy();
        set_text(root, "", "URL: DriveCraft (open from ShareCraft)")?;
        set_text(root, "URL Protocol", "")?;
        set_text(&format!(r"{root}\DefaultIcon"), "", &format!("{app},0"))?;
        set_text(&format!(r"{root}\shell\open\command"), "", &format!("\"{app}\" \"%1\""))
    }

    pub fn unregister(root: &str) -> Result<()> {
        let got = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(wide(root).as_ptr())) };
        if got == ERROR_SUCCESS || got == ERROR_FILE_NOT_FOUND {
            Ok(())
        } else {
            Err(anyhow::anyhow!("could not remove the drivecraft: link registration"))
        }
    }

    pub fn registered_command(root: &str) -> Option<String> {
        get_text(&format!(r"{root}\shell\open\command"), "")
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    struct TestRoot(String);
    impl TestRoot {
        fn new() -> Self {
            let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
            TestRoot(format!(r"Software\DriveCraftTest\{}-{n}", std::process::id()))
        }
    }
    impl Drop for TestRoot {
        fn drop(&mut self) {
            let _ = unregister(&self.0);
        }
    }

    #[test]
    fn register_writes_url_protocol() {
        let r = TestRoot::new();
        register(Path::new(r"C:\Apps\DriveCraft\drivecraft-app.exe"), &r.0).unwrap();
        assert!(imp::get_text(&r.0, "").unwrap().starts_with("URL:"));
        assert!(imp::get_text(&r.0, "URL Protocol").is_some());
        assert_eq!(
            registered_command(&r.0).unwrap(),
            r#""C:\Apps\DriveCraft\drivecraft-app.exe" "%1""#
        );
    }

    #[test]
    fn register_again_repoints() {
        let r = TestRoot::new();
        register(Path::new(r"C:\Old\app.exe"), &r.0).unwrap();
        register(Path::new(r"D:\New Place\app.exe"), &r.0).unwrap();
        assert_eq!(registered_command(&r.0).unwrap(), r#""D:\New Place\app.exe" "%1""#);
    }

    #[test]
    fn unregister_removes_key() {
        let r = TestRoot::new();
        register(Path::new(r"C:\Apps\app.exe"), &r.0).unwrap();
        unregister(&r.0).unwrap();
        assert!(registered_command(&r.0).is_none());
        assert!(imp::get_text(&r.0, "").is_none());
        // Removing again is fine.
        unregister(&r.0).unwrap();
    }

    #[test]
    fn unregister_if_ours_leaves_another_program_alone() {
        let r = TestRoot::new();
        register(Path::new(r"C:\Other\app.exe"), &r.0).unwrap();
        assert!(!unregister_if_ours(&r.0, Path::new(r"C:\Mine\app.exe")).unwrap());
        assert!(registered_command(&r.0).is_some());
        assert!(unregister_if_ours(&r.0, Path::new(r"c:\other\APP.exe")).unwrap());
        assert!(registered_command(&r.0).is_none());
        // Nothing registered: nothing to do.
        assert!(!unregister_if_ours(&r.0, Path::new(r"C:\Mine\app.exe")).unwrap());
    }
}
