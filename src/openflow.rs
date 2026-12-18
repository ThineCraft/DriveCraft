//! The decisions behind `drivecraft:` links that must hold whatever the window does:
//! which program arguments count, which waiting link a "yes" applies to, and how many
//! links are handled at once. Pure, so they are tested without the app.

use crate::openlink::is_open_link;

/// What a program's arguments ask for.
#[derive(Debug, PartialEq)]
pub enum Plan {
    /// A `drivecraft:` link: handle only this, every other argument is ignored.
    Link(String),
    /// No link: the other arguments apply as usual.
    Normal,
}

/// A link wins over everything else on the command line, so a link can never add
/// options such as `--uninstall-cleanup`.
pub fn plan(args: &[String]) -> Plan {
    match args.iter().skip(1).find(|a| is_open_link(a)) {
        Some(l) => Plan::Link(l.clone()),
        None => Plan::Normal,
    }
}

/// The one link waiting for the person's answer about signing in.
#[derive(Default)]
pub struct Pending {
    slot: Option<(String, String)>,
}

impl Pending {
    /// Keep `arg` waiting under `token`. Refused while another link waits: the first stays.
    pub fn offer(&mut self, arg: String, token: String) -> bool {
        if self.slot.is_some() {
            return false;
        }
        self.slot = Some((arg, token));
        true
    }
    /// The waiting link and its token.
    pub fn waiting(&self) -> Option<(&str, &str)> {
        self.slot.as_ref().map(|(a, t)| (a.as_str(), t.as_str()))
    }
    /// Take the waiting link, only when `token` is the one the question carried.
    pub fn take(&mut self, token: &str) -> Option<String> {
        match &self.slot {
            Some((_, t)) if t == token => self.slot.take().map(|(a, _)| a),
            _ => None,
        }
    }
}

/// Servers the person said "no" to signing in to, kept for this run of the app only, so the
/// same server is not asked about again by every later link.
#[derive(Default)]
pub struct Declined {
    origins: std::collections::HashSet<String>,
}

impl Declined {
    pub fn remember(&mut self, origin: &str) {
        self.origins.insert(origin.to_ascii_lowercase());
    }
    pub fn knows(&self, origin: &str) -> bool {
        self.origins.contains(&origin.to_ascii_lowercase())
    }
}

/// How long the same link, or a bad link's notification, is held back.
pub const QUIET_SECS: i64 = 5;

/// Limits a flood of links: one open at a time, a repeat of the same link ignored for a
/// few seconds, and at most one "bad link" notification in that time.
#[derive(Default)]
pub struct Throttle {
    running: bool,
    last: Option<(String, i64)>,
    last_bad: Option<i64>,
}

impl Throttle {
    /// May this link start now? Marks it running when it may.
    pub fn start(&mut self, arg: &str, now: i64) -> bool {
        if self.running || self.last.as_ref().is_some_and(|(a, t)| a == arg && now - t < QUIET_SECS) {
            return false;
        }
        self.running = true;
        self.last = Some((arg.to_string(), now));
        true
    }
    /// Continue a link the person said yes to (it was started before and finished asking).
    pub fn resume(&mut self) -> bool {
        if self.running {
            return false;
        }
        self.running = true;
        true
    }
    pub fn finish(&mut self) {
        self.running = false;
    }
    /// May a bad link be told to the person now?
    pub fn bad_may_notify(&mut self, now: i64) -> bool {
        if self.last_bad.is_some_and(|t| now - t < QUIET_SECS) {
            return false;
        }
        self.last_bad = Some(now);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn a_link_ignores_every_other_argument() {
        let args = s(&["app.exe", "drivecraft:x", "--uninstall-cleanup"]);
        assert_eq!(plan(&args), Plan::Link("drivecraft:x".into()));
        let args = s(&["app.exe", "--uninstall-cleanup", "--hidden", "drivecraft:open?server=a"]);
        assert!(matches!(plan(&args), Plan::Link(_)));
        assert_eq!(plan(&s(&["app.exe", "--uninstall-cleanup"])), Plan::Normal);
    }

    #[test]
    fn a_second_link_cannot_replace_the_first() {
        let mut p = Pending::default();
        assert!(p.offer("first".into(), "t1".into()));
        assert!(!p.offer("second".into(), "t2".into()));
        assert_eq!(p.waiting(), Some(("first", "t1")));
    }

    #[test]
    fn a_wrong_token_is_refused() {
        let mut p = Pending::default();
        p.offer("first".into(), "t1".into());
        assert_eq!(p.take("t2"), None);
        assert_eq!(p.waiting(), Some(("first", "t1")));
        assert_eq!(p.take("t1"), Some("first".into()));
        assert_eq!(p.take("t1"), None);
        assert!(p.offer("third".into(), "t3".into()));
    }

    #[test]
    fn one_open_at_a_time_and_repeats_dropped() {
        let mut t = Throttle::default();
        assert!(t.start("a", 100));
        assert!(!t.start("b", 100), "one at a time");
        t.finish();
        assert!(!t.start("a", 103), "same link within 5 s");
        assert!(t.start("b", 103));
        t.finish();
        assert!(t.start("a", 106));
    }

    #[test]
    fn a_declined_origin_is_not_asked_again() {
        let mut d = Declined::default();
        assert!(!d.knows("https://share.example.com"));
        d.remember("https://share.example.com");
        assert!(d.knows("https://share.example.com"));
        assert!(d.knows("HTTPS://Share.Example.com"), "case does not matter");
        assert!(!d.knows("https://other.example.com"));
        assert!(!d.knows("https://share.example.com:8443"), "another port is another origin");
    }

    #[test]
    fn bad_links_notify_once_in_five_seconds() {
        let mut t = Throttle::default();
        assert!(t.bad_may_notify(10));
        assert!(!t.bad_may_notify(14));
        assert!(t.bad_may_notify(15));
    }
}