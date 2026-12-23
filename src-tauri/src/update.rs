//! One check per launch: is there a newer release than this build?
//!
//! Deliberately small. It asks GitHub's public API for the latest release **once**, compares the tag
//! with the version compiled into this binary, and hands the answer to the window, which shows a line
//! of red text next to the version. There is no download, no installer, no signature check, no
//! background timer and nothing written to disk — the point is to tell a person that a newer build
//! exists, and to let them go and get it.
//!
//! Everything about the network part is allowed to fail: offline, DNS, a proxy, the rate limit (60
//! requests an hour per IP without a token) or a GitHub outage all mean "no badge", never an error
//! dialog. Nothing about the running app depends on the answer.

use std::time::Duration;

use serde::Serialize;

/// The one endpoint. `/releases/latest` never returns drafts, and returns the newest *stable*
/// release, which is what a person running a stable build wants to be told about.
const LATEST_RELEASE: &str = "https://api.github.com/repos/rzamidor/ambientWeaver/releases/latest";
/// Short on purpose: this runs while the window is already usable, and a slow answer is worth less
/// than a startup that never waits.
const TIMEOUT: Duration = Duration::from_secs(4);

/// What the window shows beside the version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UpdateInfo {
    /// The release's version without the `v`, e.g. `0.9.1`.
    pub version: String,
    /// The release page, for the link the badge opens.
    pub url: String,
}

/// Ask GitHub once and return the newer release, if there is one.
///
/// `current` is this build's version (`CARGO_PKG_VERSION`). Any failure is `None`.
pub fn check(current: &str) -> Option<UpdateInfo> {
    parse_release(&fetch()?, current)
}

/// One GET, with a user agent because the GitHub API refuses requests without one, and a timeout
/// because nothing here is worth waiting for.
fn fetch() -> Option<String> {
    let agent = ureq::AgentBuilder::new()
        .timeout(TIMEOUT)
        .user_agent(concat!("ambientWeaver/", env!("CARGO_PKG_VERSION")))
        .build();
    match agent.get(LATEST_RELEASE).call() {
        Ok(response) => response.into_string().ok(),
        Err(err) => {
            // Silent in the window, one line for anyone running it from a terminal.
            eprintln!("ambientWeaver: update check skipped ({err})");
            None
        }
    }
}

/// The newer release in GitHub's answer, or `None` when there is nothing to announce.
///
/// Pure, so the rules are testable without a network: only a **stable** release counts, its tag must
/// parse, and it must be strictly newer than what is running — a build made from source that is
/// ahead of the last tag stays quiet, which is what anyone developing wants.
pub fn parse_release(json: &str, current: &str) -> Option<UpdateInfo> {
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    if value.get("prerelease").and_then(serde_json::Value::as_bool) == Some(true) {
        return None;
    }
    if value.get("draft").and_then(serde_json::Value::as_bool) == Some(true) {
        return None;
    }
    let tag = value.get("tag_name")?.as_str()?;
    let url = value.get("html_url")?.as_str()?;
    let remote = parse_version(tag)?;
    let local = parse_version(current)?;
    (remote > local).then(|| UpdateInfo {
        version: format!("{}.{}.{}", remote.0, remote.1, remote.2),
        url: url.to_owned(),
    })
}

/// `0.9.1`, `v0.9.1` and `V0.9.1` as three numbers. Anything else is `None`.
///
/// Not a semver implementation: releases are `MAJOR.MINOR.PATCH`, and a pre-release tag is ignored
/// by the caller rather than ordered — which is the whole comparison this app needs.
pub fn parse_version(text: &str) -> Option<(u32, u32, u32)> {
    let trimmed = text.trim().trim_start_matches(['v', 'V']);
    let mut parts = trimmed.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    // A patch may carry a suffix (`1-rc1`, `1+build`); the numbers before it are what matter.
    let patch = parts.next()?;
    let digits: String = patch.chars().take_while(char::is_ascii_digit).collect();
    let patch: u32 = digits.parse().ok()?;
    // No fourth component: `0.9.1.2` is not one of our tags.
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(tag: &str, prerelease: bool, draft: bool) -> String {
        format!(
            r#"{{"tag_name":"{tag}","html_url":"https://github.com/rzamidor/ambientWeaver/releases/tag/{tag}","prerelease":{prerelease},"draft":{draft}}}"#
        )
    }

    #[test]
    fn a_version_is_three_numbers_with_an_optional_v() {
        assert_eq!(parse_version("0.9.1"), Some((0, 9, 1)));
        assert_eq!(parse_version("v0.9.1"), Some((0, 9, 1)));
        assert_eq!(parse_version("V1.20.3"), Some((1, 20, 3)));
        assert_eq!(parse_version(" 0.10.0 "), Some((0, 10, 0)));
        // A suffix on the patch is ignored, extra components are not a version of ours.
        assert_eq!(parse_version("0.9.1-rc1"), Some((0, 9, 1)));
        assert_eq!(parse_version("0.9"), None);
        assert_eq!(parse_version("0.9.1.2"), None);
        assert_eq!(parse_version("latest"), None);
        assert_eq!(parse_version(""), None);
    }

    #[test]
    fn only_a_strictly_newer_stable_release_is_announced() {
        // The ordinary case: one patch ahead.
        let found = parse_release(&release("v0.9.2", false, false), "0.9.1").expect("newer");
        assert_eq!(found.version, "0.9.2");
        assert!(found.url.ends_with("/releases/tag/v0.9.2"));
        // The same version, or an older one, says nothing.
        assert_eq!(
            parse_release(&release("v0.9.1", false, false), "0.9.1"),
            None
        );
        assert_eq!(
            parse_release(&release("v0.9.0", false, false), "0.9.1"),
            None
        );
        // A build made from source that is already ahead of the last tag stays quiet.
        assert_eq!(
            parse_release(&release("v0.9.1", false, false), "0.10.0"),
            None
        );
        // A major bump counts.
        assert!(parse_release(&release("v1.0.0", false, false), "0.9.1").is_some());
    }

    #[test]
    fn pre_releases_and_drafts_are_never_announced() {
        // Someone on the stable build should not be told about a beta tag.
        assert_eq!(
            parse_release(&release("v0.9.2", true, false), "0.9.1"),
            None
        );
        assert_eq!(
            parse_release(&release("v0.9.2", false, true), "0.9.1"),
            None
        );
    }

    /// Not part of `cargo test`: this one talks to GitHub. Run it by hand —
    /// `cargo test -p ambientweaver update -- --ignored` — when the API changes or a release
    /// is published, to prove the request, the headers and the JSON shape still line up.
    #[test]
    #[ignore = "network"]
    fn the_real_api_answer_parses() {
        let body = fetch().expect("GitHub answered");
        let value: serde_json::Value = serde_json::from_str(&body).expect("json");
        let tag = value["tag_name"].as_str().expect("a tag");
        assert!(
            parse_version(tag).is_some(),
            "the latest release tag {tag:?} must parse as a version"
        );
        assert!(
            value["html_url"]
                .as_str()
                .is_some_and(|url| url.contains("/releases/tag/")),
            "and it names its release page"
        );
        // Whatever is published now, asking with an ancient version must announce it.
        assert!(parse_release(&body, "0.0.1").is_some());
    }

    #[test]
    fn a_broken_or_unexpected_answer_is_silence() {
        assert_eq!(parse_release("not json", "0.9.1"), None);
        assert_eq!(parse_release("{}", "0.9.1"), None);
        assert_eq!(
            parse_release(r#"{"tag_name":"nightly"}"#, "0.9.1"),
            None,
            "an unparsable tag is not an update"
        );
        assert_eq!(
            parse_release(r#"{"tag_name":"v9.9.9","prerelease":false}"#, "0.9.1"),
            None,
            "no release page means no link to offer"
        );
    }
}
