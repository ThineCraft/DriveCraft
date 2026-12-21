//! One table deciding which app opens a file brought down from ShareCraft:
//! one of our Craft apps, the Windows default app, or (for anything that could
//! run a program) only showing it in File Explorer.

use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CraftApp {
    GridCraft,
    WordCraft,
    PdfCraft,
    SolidCraft,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Launch {
    Craft(CraftApp),
    Default,
    Reveal,
}

impl CraftApp {
    pub fn exe_name(self) -> &'static str {
        match self {
            CraftApp::GridCraft => "gridcraft.exe",
            CraftApp::WordCraft => "wordcraft.exe",
            CraftApp::PdfCraft => "pdfcraft.exe",
            CraftApp::SolidCraft => "solidcraft.exe",
        }
    }
}

/// Kinds that could run a program (D420): never launched, only revealed.
const NEVER_RUN: &[&str] = &[
    "exe", "msi", "msix", "appx", "bat", "cmd", "ps1", "psm1", "vbs", "vbe", "js", "jse", "wsf",
    "wsh", "hta", "scr", "com", "pif", "lnk", "url", "reg", "cpl", "jar", "msc", "scf", "inf",
    "gadget", "application",
];

/// The only kinds opened in the Windows default app (inert: cannot run code).
/// This allow-list is the real security boundary; everything else is Reveal.
const INERT: &[&str] = &[
    "txt", "csv", "tsv", "md", "log", "json", "yaml", "yml", "png", "jpg",
    "jpeg", "gif", "bmp", "webp", "tif", "tiff", "heic", "mp3", "mp4", "m4a", "wav", "flac",
    "ogg", "webm", "mov", "mkv", "avi",
];

pub fn launch_for(file_name: &str) -> Launch {
    // Control characters or ':' (alternate data streams, drive prefixes) anywhere.
    if file_name.chars().any(|c| c.is_control() && (c as u32) < 0x80 || c == ':') {
        return Launch::Reveal;
    }
    // Only the part after the last path separator counts.
    let base = file_name.rsplit(|c| c == '\\' || c == '/').next().unwrap_or("");
    // Windows ignores trailing dots and spaces.
    let name = base
        .trim_end_matches(|c| c == '.' || c == ' ')
        .to_ascii_lowercase();
    let last = name.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    // Explicit never-run check first (D420); the allow-list below is the real boundary.
    if NEVER_RUN.contains(&last) {
        return Launch::Reveal;
    }
    if name.ends_with(".solidcraft.json") {
        return Launch::Craft(CraftApp::SolidCraft);
    }
    match last {
        "sc" | "scprt" | "scasm" => Launch::Craft(CraftApp::SolidCraft),
        "xlsx" => Launch::Craft(CraftApp::GridCraft),
        "docx" => Launch::Craft(CraftApp::WordCraft),
        "pdf" => Launch::Craft(CraftApp::PdfCraft),
        e if INERT.contains(&e) => Launch::Default,
        _ => Launch::Reveal,
    }
}
/// The app's exe inside the install folder, only if it exists.
pub fn craft_exe(app: CraftApp, install_dir: &Path) -> Option<PathBuf> {
    let p = install_dir.join(app.exe_name());
    p.is_file().then_some(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn craft_kinds() {
        assert_eq!(launch_for("a.xlsx"), Launch::Craft(CraftApp::GridCraft));
        assert_eq!(launch_for("a.DOCX"), Launch::Craft(CraftApp::WordCraft));
        assert_eq!(launch_for("a.Pdf"), Launch::Craft(CraftApp::PdfCraft));
        assert_eq!(launch_for("a.solidcraft.json"), Launch::Craft(CraftApp::SolidCraft));
        assert_eq!(launch_for("A.SolidCraft.JSON"), Launch::Craft(CraftApp::SolidCraft));
        assert_eq!(launch_for("a.json"), Launch::Default);
    }

    #[test]
    fn solidcraft_kinds() {
        for n in ["Bracket.sc", "a.scprt", "a.scasm", "x.solidcraft.json", "A.SC", "a.ScAsm"] {
            assert_eq!(launch_for(n), Launch::Craft(CraftApp::SolidCraft), "{n}");
        }
        assert_eq!(launch_for("a.sc.exe"), Launch::Reveal);
    }

    #[test]
    fn never_run_kinds_revealed() {
        for ext in [
            "exe", "msi", "msix", "appx", "bat", "cmd", "ps1", "psm1", "vbs", "vbe", "js", "jse",
            "wsf", "wsh", "hta", "scr", "com", "pif", "lnk", "url", "reg", "cpl", "jar", "msc",
            "scf", "inf", "gadget", "application",
        ] {
            assert_eq!(launch_for(&format!("a.{ext}")), Launch::Reveal, "{ext}");
            assert_eq!(launch_for(&format!("a.{}", ext.to_uppercase())), Launch::Reveal, "{ext}");
        }
    }

    #[test]
    fn double_extension_revealed() {
        assert_eq!(launch_for("report.pdf.exe"), Launch::Reveal);
        assert_eq!(launch_for("a.docx.b.c.lnk"), Launch::Reveal);
    }

    #[test]
    fn trailing_dots_and_spaces() {
        assert_eq!(launch_for("run.EXE."), Launch::Reveal);
        assert_eq!(launch_for("run.exe "), Launch::Reveal);
        assert_eq!(launch_for("run.exe . "), Launch::Reveal);
        assert_eq!(launch_for("a.pdf. "), Launch::Craft(CraftApp::PdfCraft));
    }

    #[test]
    fn no_extension_default() {
        assert_eq!(launch_for("README"), Launch::Reveal);
        assert_eq!(launch_for(""), Launch::Reveal);
        
    }

    #[test]
    fn craft_exe_missing_is_none() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(craft_exe(CraftApp::GridCraft, dir.path()), None);
        std::fs::write(dir.path().join("gridcraft.exe"), b"x").unwrap();
        assert_eq!(
            craft_exe(CraftApp::GridCraft, dir.path()),
            Some(dir.path().join("gridcraft.exe"))
        );
        assert_eq!(craft_exe(CraftApp::WordCraft, dir.path()), None);
    }

    #[test]
    fn exe_names() {
        assert_eq!(CraftApp::PdfCraft.exe_name(), "pdfcraft.exe");
        assert_eq!(CraftApp::SolidCraft.exe_name(), "solidcraft.exe");
        assert_eq!(CraftApp::WordCraft.exe_name(), "wordcraft.exe");
    }

    #[test]
    fn ads_and_colon_revealed() {
        assert_eq!(launch_for("run.exe :x"), Launch::Reveal);
        assert_eq!(launch_for("a.pdf:x"), Launch::Reveal);
    }

    #[test]
    fn path_separators() {
        assert_eq!(launch_for("x.exe\\"), Launch::Reveal);
        assert_eq!(launch_for("dir/a.exe"), Launch::Reveal);
        assert_eq!(launch_for("dir\\a.txt"), Launch::Default);
    }

    #[test]
    fn nul_revealed() {
        assert_eq!(launch_for("a.exe\0.txt"), Launch::Reveal);
        assert_eq!(launch_for("a\x7f.txt"), Launch::Reveal);
    }

    #[test]
    fn only_extension() {
        assert_eq!(launch_for(".exe"), Launch::Reveal);
        assert_eq!(launch_for(".txt"), Launch::Default);
    }

    #[test]
    fn macro_and_web_kinds_revealed() {
        for n in ["a.docm", "a.xlsm", "a.html", "a.svg", "a.iso", "a.chm", "a.lnk", "a.doc", "a.xml", "a.vhd"] {
            assert_eq!(launch_for(n), Launch::Reveal, "{n}");
        }
    }

    #[test]
    fn inert_kinds_default() {
        for n in ["a.txt", "a.CSV", "a.md", "a.png", "a.JPG", "a.mp4", "a.yaml"] {
            assert_eq!(launch_for(n), Launch::Default, "{n}");
        }
    }

    #[test]
    fn container_and_office_like_kinds_revealed() {
        for n in ["a.rtf", "a.odt", "a.ods", "a.odp", "a.zip", "a.ZIP"] {
            assert_eq!(launch_for(n), Launch::Reveal, "{n}");
        }
    }
}
