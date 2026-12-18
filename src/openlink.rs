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
    /// The file's display name, as shown on the page. Text only: never a path.
    pub name: Option<String>,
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
            LinkError::UnknownVerb(v) => write!(
                f,
                "This link asks DriveCraft to \"{v}\", which this version does not know how to do. Update DriveCraft and try again."
            ),
            LinkError::Bad(why) => write!(f, "{why}"),
        }
    }
}

impl std::error::Error for LinkError {}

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
    let rest = &arg[SCHEME.len() + 1..];
    let (verb, query) = match rest.split_once('?') {
        Some((v, q)) => (v, q),
        None => (rest, ""),
    };
    let verb = verb.trim_matches('/').to_ascii_lowercase();
    if verb != "open" {
        return Err(LinkError::UnknownVerb(verb));
    }
    let get = |name: &str| {
        url::form_urlencoded::parse(query.as_bytes())
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.into_owned())
    };
    let server = origin_only(&get("server").ok_or(LinkError::Bad("The link does not say which server the file is on."))?)?;
    let id = |name: &'static str, missing: &'static str, bad: &'static str| -> Result<String, LinkError> {
        let v = get(name).ok_or(LinkError::Bad(missing))?;
        if plain_id(&v) { Ok(v) } else { Err(LinkError::Bad(bad)) }
    };
    let library = id("library", "The link does not say which library the file is in.", "The link's library is not readable.")?;
    let item = id("item", "The link does not say which file to open.", "The link's file is not readable.")?;
    let name = get("name").map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
    Ok(OpenLink { server, library, item, name })
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(l.name.as_deref(), Some("Q3 report.xlsx"));
        assert!(is_open_link("DriveCraft:open?x=1") && !is_open_link("drivecraftx://") && !is_open_link("drivecraft"));
        let no_name = parse("drivecraft:open?server=http%3A%2F%2Flocalhost%3A8080&library=a&item=b").unwrap();
        assert_eq!(no_name.name, None);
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

    #[test]
    fn name_is_display_only() {
        let l = parse("drivecraft:open?server=https%3A%2F%2Fs.example.com&library=a&item=b&name=..%5C..%5Cevil.exe").unwrap();
        // Kept as text. The type exposes it only as `name`; the file's place on disk comes from ids.
        assert_eq!(l.name.as_deref(), Some("..\\..\\evil.exe"));
        assert!(plain_id(&l.library) && plain_id(&l.item));
    }
}