//! Checking GitHub for a newer version. Only asks for the public list of releases, through the system's
//! curl, and only tells you: nothing is downloaded or installed. Never done unless you said yes, or asked.
//! A release fixes a security problem if its notes have a "Security" section (.github/release.yml makes
//! one from pull requests labelled `security`).
use std::process::{Command, Stdio};

/// What to look for when bloatmap starts. `Ask`: not decided yet, so nothing is checked.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Check { Ask, All, Security, Never }

/// major, minor, patch, and the beta number (the finished version comes after all its betas).
type Version = (u32, u32, u32, u32);

#[derive(Clone, Debug, PartialEq)]
pub struct Update {
    pub version: String,
    pub security: bool, // it, or a version in between, fixes a security problem
}

impl Update {
    /// Its own page, not the list of releases: GitHub sorts the ones from the same day by name, beta.9 above
    /// beta.11. Built from the parsed version, so whatever the answer held, it can only be one of our pages.
    pub fn page(&self) -> String { format!("https://github.com/j-cardell/bloatmap/releases/tag/v{}", self.version) }
}

pub const LATEST: &str = "https://github.com/j-cardell/bloatmap/releases/latest";

fn version(s: &str) -> Option<Version> {
    let (base, beta) = match s.split_once("-beta.") { Some((b, n)) => (b, n.parse().ok()?), None => (s, u32::MAX) };
    let mut n = base.split('.').map(|p| p.parse::<u32>().ok());
    let v = (n.next()??, n.next()??, n.next()??, beta);
    n.next().is_none().then_some(v)
}

/// The newest version, if there's a newer one, or why we couldn't find out.
pub type Answer = Result<Option<Update>, String>;

/// The newest version, if it's newer than this one. Blocks: call it on a thread.
pub fn check() -> Answer {
    let out = Command::new("curl")
        .args(["-sSfL", "--proto", "=https", "--connect-timeout", "5", "--max-time", "15", "--max-filesize", "5000000", "-A", "bloatmap",
            "-H", "Accept: application/vnd.github+json", "https://api.github.com/repos/j-cardell/bloatmap/releases?per_page=100"])
        .stdin(Stdio::null()).output().map_err(|e| format!("couldn't run curl: {e}"))?;
    if !out.status.success() { return Err(String::from_utf8_lossy(&out.stderr).trim().to_string()); }
    newest(&out.stdout, env!("CARGO_PKG_VERSION"))
}

fn newest(json: &[u8], current: &str) -> Answer {
    let json: serde_json::Value = serde_json::from_slice(json).map_err(|_| "GitHub's answer made no sense")?;
    let list = json.as_array().ok_or("GitHub's answer made no sense")?;
    let current = version(current).expect("our own version");
    let mut newer: Vec<(Version, &str, &str)> = list.iter().filter(|r| r["draft"] == false && r["prerelease"] == false).filter_map(|r| {
        let v = r["tag_name"].as_str()?.strip_prefix('v')?;
        Some((version(v)?, v, r["body"].as_str().unwrap_or("")))
    }).filter(|r| r.0 > current).collect();
    newer.sort_by_key(|r| std::cmp::Reverse(r.0));
    let Some(first) = newer.first() else { return Ok(None) };
    let security = |notes: &str| notes.lines().any(|l| l.starts_with('#') && l.trim_start_matches('#').trim().eq_ignore_ascii_case("security"));
    Ok(Some(Update {
        version: first.1.to_string(),
        security: newer.iter().any(|r| security(r.2)),
    }))
}

/// Whether a check at startup should mention `u`.
pub fn worth_saying(u: &Update, check: Check, skipped: &str) -> bool {
    u.version != skipped && match check { Check::All => true, Check::Security => u.security, Check::Ask | Check::Never => false }
}

#[test]
fn versions_sort_betas_before_the_finished_one() {
    let order = ["0.1.0-beta.9", "0.1.0-beta.10", "0.1.0", "0.1.1-beta.1", "0.1.1", "0.2.0", "1.0.0"];
    assert!(order.windows(2).all(|w| version(w[0]).unwrap() < version(w[1]).unwrap()));
    for bad in ["", "1", "1.2", "1.2.3.4", "1.2.x", "1.2.3-rc.1", "1.2.3-beta.", "../../x"] { assert_eq!(version(bad), None, "{bad}"); }
    assert!(version(env!("CARGO_PKG_VERSION")).is_some());
}

#[test]
fn finds_updates_and_security_fixes_in_between() {
    let rel = |tag: &str, body: &str| serde_json::json!({ "tag_name": tag, "draft": false, "prerelease": false, "body": body });
    let ask = |rels: &[serde_json::Value], cur: &str| newest(serde_json::json!(rels).to_string().as_bytes(), cur).unwrap();
    let rels = [
        rel("v0.1.0-beta.11", "## What's Changed\r\n### Changes\r\n* Faster (#51)\r\n\r\n**Full Changelog**: https://x"),
        rel("v0.1.0-beta.9", "* Old (#46)"),
        rel("v0.1.0-beta.10", "## What's Changed\n### Security\n* Closed a hole (#50)"),
        rel("nightly", "### Security"),
        serde_json::json!({ "tag_name": "v9.9.9", "draft": true, "prerelease": false, "body": "" }),
        serde_json::json!({ "tag_name": "v9.9.8", "draft": false, "prerelease": true, "body": null }),
    ];
    let u = ask(&rels, "0.1.0-beta.9").unwrap();
    assert_eq!((u.version.as_str(), u.security), ("0.1.0-beta.11", true), "the hole was closed in the version between");
    assert_eq!(u.page(), "https://github.com/j-cardell/bloatmap/releases/tag/v0.1.0-beta.11");
    let later = ask(&rels, "0.1.0-beta.10").unwrap();
    assert!(!later.security, "already past the fix");
    assert_eq!((ask(&rels, "0.1.0-beta.11"), ask(&rels, "0.1.0"), ask(&[], "0.1.0")), (None, None, None));
    for (u, check, skipped, say) in [(&u, Check::All, "", true), (&u, Check::Security, "", true), (&later, Check::All, "", true), (&later, Check::Security, "", false),
        (&u, Check::All, "0.1.0-beta.11", false), (&u, Check::Security, "0.1.0-beta.11", false), (&u, Check::All, "0.1.0-beta.10", true), (&u, Check::Never, "", false), (&u, Check::Ask, "", false)] {
        assert_eq!(worth_saying(u, check, skipped), say, "{check:?}, skipped {skipped:?}, security {}", u.security);
    }
    for junk in ["", "<html>", "{\"message\":\"rate limit\"}", "7"] { assert!(newest(junk.as_bytes(), "0.1.0").is_err(), "{junk}"); }
    assert_eq!(newest(b"[{}, 3, {\"tag_name\": 4}]", "0.1.0"), Ok(None));
}
