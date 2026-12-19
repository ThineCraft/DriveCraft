//! The link a ShareCraft page hands to DriveCraft to open a file on this PC.
//!
//! The address looks like
//! `drivecraft:open?server=<origin>&library=<id>&item=<id>&name=<display name>`
//! and is at most 2,048 characters. Anything can follow such a link from any web page,
//! so this module only reads it, strictly: the server must be a bare web origin, the
//! identifiers plain, and the name is kept as text for display and never used as a path.

use std::fmt;

/// The address scheme ShareCraft pages use.
pub const SCHEME: &str = "drivecraft";

/// The longest link accepted, in characters.
pub const MAX_LEN: usize = 2048;

/// What an open link says.
#[derive(Clone, Debug, PartialEq)]
pub struct OpenLink {
    /// The ShareCraft server's origin only: scheme, host and port.
    pub server: url::Url,
    pub library: String,
    pub item: String,
    /// The file's display name, as shown on the page. Text only: the file kind and any
    /// path must never come from it. Read it with `display_name`.
    name: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum LinkError {
    /// A `drivecraft:` link whose verb this version does not know.
    UnknownVerb(String),
    Bad(&'static str),
}

impl fmt::Display for LinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LinkError::UnknownVerb(v) => {
                let shown: String = v.chars().filter(|c| !is_unsafe_char(*c)).take(40).collect();
                let what = if shown.is_empty() { "an empty request".to_string() } else { format!("\"{shown}\"") };
                write!(
                    f,
                    "This link asks DriveCraft for {what}, which this version does not know how to do. Update DriveCraft and try again."
                )
            }
            LinkError::Bad(why) => write!(f, "{why}"),
        }
    }
}

impl std::error::Error for LinkError {}

impl OpenLink {
    /// The name to show on screen. Display only: never use it for a path or to decide a file kind.
    pub fn display_name(&self) -> Option<&str> {
        self.name.as_deref()
    }
}

/// Control characters and bidi controls: never shown to a person.
fn is_unsafe_char(c: char) -> bool {
    c.is_control() || matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{200E}' | '\u{200F}')
}

fn clean_name(raw: &str) -> Option<String> {
    let kept: String = raw.chars().filter(|c| !is_unsafe_char(*c)).collect();
    let capped: String = kept.trim().chars().take(255).collect();
    let capped = capped.trim();
    if capped.is_empty() { None } else { Some(capped.to_string()) }
}

/// The server as a person is asked about it: scheme, host (punycode, as the URL parser makes
/// it) and port. Never the link's own text or display name.
pub fn origin_of(server: &url::Url) -> String {
    let port = server.port().map(|p| format!(":{p}")).unwrap_or_default();
    format!("{}://{}{}", server.scheme(), server.host_str().unwrap_or(""), port)
}

pub fn is_open_link(arg: &str) -> bool {
    arg.len() > SCHEME.len()
        && arg.is_char_boundary(SCHEME.len())
        && arg[..SCHEME.len()].eq_ignore_ascii_case(SCHEME)
        && arg.as_bytes()[SCHEME.len()] == b':'
}

fn plain_id(v: &str) -> bool {
    (1..=100).contains(&v.len()) && v.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn origin_only(text: &str) -> Result<url::Url, LinkError> {
    let url = url::Url::parse(text.trim()).map_err(|_| LinkError::Bad("The link does not name a web address for the server."))?;
    if url.scheme() != "http" && url.scheme() != "https" {
        return Err(LinkError::Bad("The link's server must be a web address (http or https)."));
    }
    if url.host_str().is_none() {
        return Err(LinkError::Bad("The link's server has no host name."));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(LinkError::Bad("The link's server address may not carry a user name or password."));
    }
    if (url.path() != "" && url.path() != "/") || url.query().is_some() || url.fragment().is_some() {
        return Err(LinkError::Bad("The link's server address must be just the server, with no path or extras."));
    }
    if url.scheme() == "http" {
        let loopback = match url.host() {
            Some(url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
            Some(url::Host::Ipv4(a)) => a.is_loopback(),
            Some(url::Host::Ipv6(a)) => a.is_loopback(),
            None => false,
        };
        if !loopback {
            return Err(LinkError::Bad("The link's server address must use https (plain http is only allowed for this computer)."));
        }
    }
    let mut origin = url;
    origin.set_path("");
    Ok(origin)
}

pub fn parse(arg: &str) -> Result<OpenLink, LinkError> {
    if !is_open_link(arg) {
        return Err(LinkError::Bad("This is not a DriveCraft link."));
    }
    if arg.chars().count() > MAX_LEN {
        return Err(LinkError::Bad("The link is too long."));
    }
    let body = arg.split('#').next().unwrap_or(arg);
    let body = body.strip_suffix('/').unwrap_or(body);
    let rest = &body[SCHEME.len() + 1..];
    let (verb, query) = match rest.split_once('?') {
        Some((v, q)) => (v, q),
        None => (rest, ""),
    };
    let verb = verb.trim_matches('/').to_ascii_lowercase();
    if verb != "open" {
        return Err(LinkError::UnknownVerb(verb));
    }
    let pairs: Vec<(String, String)> =
        url::form_urlencoded::parse(query.as_bytes()).map(|(k, v)| (k.into_owned(), v.into_owned())).collect();
    for key in ["server", "library", "item", "name"] {
        let same: Vec<&str> = pairs.iter().map(|(k, _)| k.as_str()).filter(|k| k.eq_ignore_ascii_case(key)).collect();
        if same.len() > 1 {
            return Err(LinkError::Bad("The link repeats a setting, so it is not trusted."));
        }
        if same.len() == 1 && same[0] != key {
            return Err(LinkError::Bad("The link has a setting name DriveCraft does not recognise."));
        }
    }
    let get = |name: &str| pairs.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone());
    let server = origin_only(&get("server").ok_or(LinkError::Bad("The link does not say which server the file is on."))?)?;
    let id = |name: &'static str, missing: &'static str, bad: &'static str| -> Result<String, LinkError> {
        let v = get(name).ok_or(LinkError::Bad(missing))?;
        if plain_id(&v) { Ok(v) } else { Err(LinkError::Bad(bad)) }
    };
    let library = id("library", "The link does not say which library the file is in.", "The link's library is not readable.")?;
    let item = id("item", "The link does not say which file to open.", "The link's file is not readable.")?;
    let name = get("name").and_then(|n| clean_name(&n));
    Ok(OpenLink { server, library, item, name })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origin_shows_punycode_host_and_port_only() {
        let l = parse("drivecraft:open?server=https%3A%2F%2Fb%C3%BCcher.example%3A8443&library=L&item=I&name=https%3A%2F%2Fevil.test").unwrap();
        assert_eq!(origin_of(&l.server), "https://xn--bcher-kva.example:8443");
    }

    const LINK: &str = "drivecraft:open?server=https%3A%2F%2Fshare.example.com&library=lib_1&item=It-em9&name=Q3%20report.xlsx";

    fn bad(l: &str) -> bool {
        matches!(parse(l), Err(LinkError::Bad(_)))
    }

    #[test]
    fn parses_open_link() {
        let l = parse(LINK).unwrap();
        assert_eq!(l.server.as_str(), "https://share.example.com/");
        assert_eq!(l.library, "lib_1");
        assert_eq!(l.item, "It-em9");
        assert_eq!(l.display_name(), Some("Q3 report.xlsx"));
        assert!(is_open_link("DriveCraft:open?x=1") && !is_open_link("drivecraftx://") && !is_open_link("drivecraft"));
        let no_name = parse("drivecraft:open?server=http%3A%2F%2Flocalhost%3A8080&library=a&item=b").unwrap();
        assert_eq!(no_name.display_name(), None);
        assert_eq!(no_name.server.port(), Some(8080));
    }

    #[test]
    fn server_is_origin_only() {
        for s in [
            "https%3A%2F%2Fshare.example.com%2Fsub",
            "https%3A%2F%2Fshare.example.com%3Fx%3D1",
            "https%3A%2F%2Fshare.example.com%2F%23frag",
            "https%3A%2F%2Fpat%40share.example.com",
            "https%3A%2F%2Fpat%3Apw%40share.example.com",
        ] {
            let l = format!("drivecraft:open?server={s}&library=a&item=b");
            assert!(bad(&l), "{s} should be refused");
        }
        assert!(parse("drivecraft:open?server=https%3A%2F%2Fshare.example.com%2F&library=a&item=b").is_ok());
    }

    #[test]
    fn server_http_or_https_only() {
        for s in ["file%3A%2F%2F%2FC%3A%2Fx", "javascript%3Aalert(1)", "ftp%3A%2F%2Fshare.example.com", "share.example.com"] {
            let l = format!("drivecraft:open?server={s}&library=a&item=b");
            assert!(bad(&l), "{s} should be refused");
        }
    }

    #[test]
    fn ids_are_plain() {
        for v in ["", "a%2Fb", "..", "a%20b", "a%5Cb", "a.b", "%E2%82%AC"] {
            assert!(bad(&format!("drivecraft:open?server=https%3A%2F%2Fs.example.com&library={v}&item=b")), "library {v:?}");
            assert!(bad(&format!("drivecraft:open?server=https%3A%2F%2Fs.example.com&library=a&item={v}")), "item {v:?}");
        }
        let long = "a".repeat(101);
        assert!(bad(&format!("drivecraft:open?server=https%3A%2F%2Fs.example.com&library={long}&item=b")));
        let ok = "a".repeat(100);
        assert!(parse(&format!("drivecraft:open?server=https%3A%2F%2Fs.example.com&library={ok}&item=b")).is_ok());
    }

    #[test]
    fn missing_item_refused() {
        assert!(bad("drivecraft:open?server=https%3A%2F%2Fs.example.com&library=a"));
        assert!(bad("drivecraft:open?server=https%3A%2F%2Fs.example.com&item=b"));
        assert!(bad("drivecraft:open?library=a&item=b"));
        assert!(bad("drivecraft:open"));
    }

    #[test]
    fn unknown_verb_named() {
        let e = parse("drivecraft:join?server=https%3A%2F%2Fs.example.com&library=a&item=b").unwrap_err();
        assert_eq!(e, LinkError::UnknownVerb("join".into()));
        assert!(e.to_string().contains("Update DriveCraft"));
    }

    #[test]
    fn too_long_refused() {
        let base = "drivecraft:open?server=https%3A%2F%2Fs.example.com&library=a&item=b&name=";
        let at_limit = format!("{base}{}", "x".repeat(MAX_LEN - base.len()));
        assert_eq!(at_limit.len(), MAX_LEN);
        assert!(parse(&at_limit).is_ok());
        let over = format!("{at_limit}x");
        assert_eq!(over.len(), 2049);
        assert!(bad(&over));
    }

    const BASE: &str = "drivecraft:open?server=https%3A%2F%2Fs.example.com&library=a&item=b";

    #[test]
    fn duplicates_refused() {
        assert!(bad(&format!("{BASE}&server=https%3A%2F%2Fother.example.com")));
        assert!(bad("drivecraft:open?server=https%3A%2F%2Fa.example.com&SERVER=https%3A%2F%2Fb.example.com&library=a&item=b"));
        assert!(bad(&format!("{BASE}&name=a&name=b")));
        assert!(parse(&format!("{BASE}&other=1&other=2")).is_ok());
    }

    #[test]
    fn mixed_case_key_refused() {
        assert!(bad("drivecraft:open?Server=https%3A%2F%2Fs.example.com&library=a&item=b"));
        assert!(bad("drivecraft:open?server=https%3A%2F%2Fs.example.com&library=a&ITEM=b"));
        assert!(parse(&format!("{BASE}&Extra=1")).is_ok());
    }

    #[test]
    fn name_bidi_and_controls_removed() {
        let l = parse(&format!("{BASE}&name=%20a%00b%0D%0Ac%09d%E2%80%AEexe.%E2%81%A6x%E2%80%8F%E2%80%8E%E2%81%A9%20")).unwrap();
        assert_eq!(l.display_name(), Some("abcdexe.x"));
        assert_eq!(parse(&format!("{BASE}&name=%00%E2%80%AE%20")).unwrap().display_name(), None);
    }

    #[test]
    fn http_only_for_loopback() {
        for s in ["http%3A%2F%2Fshare.example.com", "http%3A%2F%2F192.168.1.5%3A8080", "http%3A%2F%2Flocalhost.example.com"] {
            match parse(&format!("drivecraft:open?server={s}&library=a&item=b")) {
                Err(LinkError::Bad(m)) => assert!(m.contains("https"), "{s}: {m}"),
                other => panic!("{s} should be refused: {other:?}"),
            }
        }
        for s in ["http%3A%2F%2Flocalhost%3A8080", "http%3A%2F%2F127.0.0.1%3A3000", "http%3A%2F%2F%5B%3A%3A1%5D%3A8080", "https%3A%2F%2Fshare.example.com"] {
            assert!(parse(&format!("drivecraft:open?server={s}&library=a&item=b")).is_ok(), "{s}");
        }
    }

    #[test]
    fn unknown_verb_strips_bidi() {
        let e = LinkError::UnknownVerb("jo\u{202E}in\u{2066}x".into()).to_string();
        assert!(e.contains("\"joinx\""), "{e}");
    }

    #[test]
    fn name_capped_at_255() {
        let l = parse(&format!("{BASE}&name={}", "é".repeat(300))).unwrap();
        assert_eq!(l.display_name().unwrap().chars().count(), 255);
    }

    #[test]
    fn fragment_ignored() {
        let l = parse(&format!("{BASE}#server=https%3A%2F%2Fevil.example.com")).unwrap();
        assert_eq!(l.server.as_str(), "https://s.example.com/");
        assert!(parse(&format!("{BASE}&name=x#y")).unwrap().display_name() == Some("x"));
    }

    #[test]
    fn trailing_slash_tolerated() {
        assert!(parse(&format!("{BASE}/")).is_ok());
        assert_eq!(parse(&format!("{BASE}&name=x/")).unwrap().display_name(), Some("x"));
    }

    #[test]
    fn empty_verb() {
        let e = parse("drivecraft:?server=https%3A%2F%2Fs.example.com&library=a&item=b").unwrap_err();
        assert_eq!(e, LinkError::UnknownVerb(String::new()));
        assert!(e.to_string().contains("an empty request") && e.to_string().contains("Update DriveCraft"));
        let long = format!("drivecraft:j\u{7}{}?x=1", "z".repeat(60));
        let m = parse(&long).unwrap_err().to_string();
        assert!(m.contains(&format!("\"j{}\"", "z".repeat(39))) && !m.contains('\u{7}'), "{m}");
    }

    #[test]
    fn other_forms_accepted() {
        assert!(parse("drivecraft://open?server=https%3A%2F%2Fs.example.com&library=a&item=b").is_ok());
        assert!(parse("DRIVECRAFT:OPEN?server=https%3A%2F%2Fs.example.com&library=a&item=b").is_ok());
        let l = parse("drivecraft:open?server=http%3A%2F%2F%5B%3A%3A1%5D%3A8080&library=a&item=b").unwrap();
        assert_eq!(l.server.as_str(), "http://[::1]:8080/");
    }

    #[test]
    fn plus_in_id_refused() {
        assert!(bad("drivecraft:open?server=https%3A%2F%2Fs.example.com&library=a%2Bb&item=b"));
        assert!(bad("drivecraft:open?server=https%3A%2F%2Fs.example.com&library=a&item=b+c"));
    }

    #[test]
    fn name_is_display_only() {
        let l = parse("drivecraft:open?server=https%3A%2F%2Fs.example.com&library=a&item=b&name=..%5C..%5Cevil.exe").unwrap();
        // Kept as text. The type exposes it only as `name`; the file's place on disk comes from ids.
        assert_eq!(l.display_name(), Some("..\\..\\evil.exe"));
        assert!(plain_id(&l.library) && plain_id(&l.item));
    }
}