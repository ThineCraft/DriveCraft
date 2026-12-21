//! Checks `bundle/apps.toml`, the list of Craft apps the desktop installer ships
//! and the release workflow builds. Run: `cargo test -p drivecraft bundle_manifest`.

use drivecraft::apptable::CraftApp;
use std::collections::BTreeSet;

fn manifest() -> toml::Table {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/bundle/apps.toml");
    let text = std::fs::read_to_string(path).expect("bundle/apps.toml is missing");
    text.parse::<toml::Table>().expect("bundle/apps.toml does not parse")
}

fn entries() -> Vec<toml::Table> {
    manifest()
        .get("app")
        .and_then(|v| v.as_array())
        .expect("apps.toml needs [[app]] entries")
        .iter()
        .map(|v| v.as_table().expect("[[app]] is a table").clone())
        .collect()
}

fn text<'a>(entry: &'a toml::Table, key: &str) -> &'a str {
    entry
        .get(key)
        .and_then(|v| v.as_str())
        .unwrap_or_else(|| panic!("{entry:?} needs a text field `{key}`"))
}

#[test]
fn bundle_manifest_lists_exactly_the_four_apps() {
    let all = entries();
    let names: BTreeSet<&str> = all.iter().map(|e| text(e, "name")).collect();
    let want: BTreeSet<&str> = ["GridCraft", "WordCraft", "PdfCraft", "SolidCraft"].into();
    assert_eq!(names, want);
    assert_eq!(all.len(), 4, "an app is listed twice");
}

#[test]
fn bundle_manifest_commits_are_full_lowercase_shas() {
    for e in entries() {
        let c = text(&e, "commit");
        assert_eq!(c.len(), 40, "{}: commit must be 40 characters", text(&e, "name"));
        assert!(
            c.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "{}: commit must be lowercase hex",
            text(&e, "name")
        );
    }
}

#[test]
fn bundle_manifest_exes_match_the_app_table() {
    let table = [
        ("GridCraft", CraftApp::GridCraft),
        ("WordCraft", CraftApp::WordCraft),
        ("PdfCraft", CraftApp::PdfCraft),
        ("SolidCraft", CraftApp::SolidCraft),
    ];
    for (name, app) in table {
        let e = entries()
            .into_iter()
            .find(|e| text(e, "name") == name)
            .unwrap_or_else(|| panic!("{name} is not in apps.toml"));
        assert_eq!(text(&e, "exe"), app.exe_name(), "{name}: exe differs from apptable");
        assert_eq!(text(&e, "repo"), format!("ThineCraft/{name}"));
        assert!(!text(&e, "package").is_empty());
        let lic = e.get("licences").and_then(|v| v.as_array()).expect("licences list");
        assert!(!lic.is_empty(), "{name}: ship at least one licence file");
        for l in lic {
            let l = l.as_str().expect("licence file name");
            assert!(!l.contains(['/', '\\']), "{name}: licence {l} must be a root file name");
        }
    }
}
#[test]
fn bundle_manifest_build_inputs_are_well_formed() {
    for e in entries() {
        let name = text(&e, "name");
        if let Some(r) = e.get("fonts_ref") {
            let r = r.as_str().expect("fonts_ref is text");
            assert!(
                r.len() == 40 && r.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
                "{name}: fonts_ref must be a full lowercase SHA of storytold/craft-fonts"
            );
        }
        if let Some(i) = e.get("i18n") {
            assert!(i.as_bool().is_some(), "{name}: i18n is true or false");
        }
        if let Some(v) = e.get("build_sha_env") {
            let v = v.as_str().expect("build_sha_env is text");
            assert_eq!(v, format!("{}_BUILD_SHA", name.to_uppercase()), "{name}: unexpected build-commit variable");
        }
    }
}

#[test]
fn bundle_manifest_matches_each_forks_release_inputs() {
    // What each fork's own release build uses (found in its release.yml / build.rs at the pinned commit).
    let want = [("GridCraft", true, false), ("WordCraft", true, true), ("PdfCraft", true, true), ("SolidCraft", false, false)];
    let all = entries();
    for (name, fonts, i18n) in want {
        let e = all.iter().find(|e| text(e, "name") == name).unwrap();
        assert_eq!(e.contains_key("fonts_ref"), fonts, "{name}: craft-fonts");
        assert_eq!(e.get("i18n").and_then(|v| v.as_bool()).unwrap_or(false), i18n, "{name}: craft-i18n");
    }
}
