//! The last image a site answered Ready on, and the local tag that keeps it
//! (DECISIONS 0562).
//!
//! A failed update rolls back to the version the site's DATA matches, not to
//! "whatever ran before": converge restores the database when an upgrade fails,
//! so the data is back on the last version that converged it, and only the image
//! the site was last Ready on is known to run that data. At OSS Kerala
//! (2026-12-12) the image that ran before the 0.38.0 attempt was 0.37.0, which
//! had itself failed and never ran the 0.36.1 data; putting it back would have
//! re-run the same failing upgrade.
//!
//! The record (`<home>/.last-ready`) is written every time a wait for the site
//! ends Ready (an install, a start, an update, a restore); the image is tagged
//! `atelier-keep/<project>:last-ready` at the same moment, so neither the
//! clean-up after another site's update nor a moving tag (`:latest`) takes the
//! way back away. The tag moves on with the next Ready, which leaves the older
//! image untagged for the clean-up to take.

use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::stack::{Stack, IMAGE_REPO, LEGACY_IMAGE_REPO};

/// Where the record lives in a site's home.
pub const LAST_READY_FILE: &str = ".last-ready";

/// The repository the kept tags live under. Never an Atelier repository, so the
/// clean-up after an update (untagged Atelier images only) can't take one.
pub const KEEP_REPO: &str = "atelier-keep";

/// The tag every kept image carries.
const KEEP_TAG: &str = "last-ready";

/// The image a site last answered Ready on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastReady {
    /// Docker's image ID (`sha256:…`).
    pub id: String,
    /// `repo@sha256:…`, when the image came from a registry: what `.env` is
    /// pinned to after a rollback, and what is pulled again if the image is gone.
    /// `None` for a build made on this computer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// `org.opencontainers.image.version` of that image, when it says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

impl LastReady {
    /// What `.env` names to run it: the digest when there is one (it can be
    /// pulled again), the kept tag otherwise.
    pub fn reference(&self, stack: &Stack) -> String {
        self.image.clone().unwrap_or_else(|| keep_tag(stack))
    }

    /// Its version for a sentence: "0.36.1", or "the version it ran before".
    pub fn named(&self) -> String {
        match self.version.as_deref().filter(|v| !v.is_empty()) {
            Some(v) => v.trim_start_matches('v').to_string(),
            None => "the version it ran before".to_string(),
        }
    }
}

pub fn path(stack: &Stack) -> PathBuf {
    stack.home.join(LAST_READY_FILE)
}

/// The record, if this site has ever answered Ready since it was kept.
pub fn read(stack: &Stack) -> Option<LastReady> {
    let raw = std::fs::read_to_string(path(stack)).ok()?;
    let r: LastReady = serde_json::from_str(&raw).ok()?;
    r.id.starts_with("sha256:").then_some(r)
}

pub fn write(stack: &Stack, r: &LastReady) -> Result<()> {
    let p = path(stack);
    let json = serde_json::to_string_pretty(r)?;
    // Written whole and renamed, so a crash never leaves half a record.
    let tmp = p.with_extension("tmp");
    // scenario: update_that_rolls_back_returns_to_the_last_ready_version
    std::fs::write(&tmp, format!("{json}\n"))
        .with_context(|| format!("could not write {}", tmp.display()))?;
    // scenario: update_that_rolls_back_returns_to_the_last_ready_version
    std::fs::rename(&tmp, &p).with_context(|| format!("could not write {}", p.display()))
}

/// `atelier-keep/<project>:last-ready`. A compose project name allows `_`
/// and a trailing `-`, a repository path component neither, so both are
/// folded away.
pub fn keep_tag(stack: &Stack) -> String {
    format!(
        "{KEEP_REPO}/{}:{KEEP_TAG}",
        keep_name(&stack.project_name())
    )
}

fn keep_name(project: &str) -> String {
    let mapped: String = project
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let mut out = String::new();
    for c in mapped.chars() {
        if c == '-' && (out.is_empty() || out.ends_with('-')) {
            continue;
        }
        out.push(c);
    }
    let out = out.trim_end_matches('-');
    if out.is_empty() {
        "atelier".to_string()
    } else {
        out.to_string()
    }
}

/// Whether `repo` (as `docker image ls` shows it) is a kept tag's repository.
pub fn is_keep_repo(repo: &str) -> bool {
    repo.strip_prefix(KEEP_REPO)
        .is_some_and(|rest| rest.starts_with('/'))
}

/// The `repo@sha256:…` to record from an image's `RepoDigests`: Atelier's
/// own repository first (an image pulled under two names lists both), then the
/// repository `.env` names, then any.
pub fn pick_repo_digest(repo_digests: &[String], configured: &str) -> Option<String> {
    let repo_of = |d: &String| d.split('@').next().unwrap_or_default().to_string();
    let configured_repo = {
        let name = configured.split('@').next().unwrap_or(configured);
        match name.rsplit_once(':') {
            Some((r, tag)) if !tag.contains('/') => r.to_string(),
            _ => name.to_string(),
        }
    };
    let ours = |d: &&String| {
        let r = repo_of(d);
        r == IMAGE_REPO || r == LEGACY_IMAGE_REPO
    };
    repo_digests
        .iter()
        .find(ours)
        .or_else(|| repo_digests.iter().find(|d| repo_of(d) == configured_repo))
        .or_else(|| repo_digests.first())
        .filter(|d| d.contains("@sha256:"))
        .cloned()
}

/// The health check's verdict in a converge log: the last `[health] FAIL:`
/// line, its known causes in plain words and any other quoted. `None` when the
/// health check didn't fail (a converge can fail before it runs).
pub fn health_reason(log: &str) -> Option<String> {
    let fail = log
        .lines()
        .filter_map(|l| l.split_once("[health] FAIL:").map(|(_, w)| w.trim()))
        .next_back()?;
    Some(word_health_fail(fail))
}

fn http_status(s: &str) -> Option<&str> {
    let at = s.find("HTTP ")? + 5;
    let code: &str = s[at..].split(|c: char| !c.is_ascii_digit()).next()?;
    (!code.is_empty()).then_some(code)
}

fn word_health_fail(fail: &str) -> String {
    if fail.contains("Drupal does not bootstrap") {
        "the new version couldn't start on your site's data".to_string()
    } else if fail.contains("pending database updates remain") {
        "some of the new version's database updates didn't finish".to_string()
    } else if let Some(m) = fail.strip_prefix("module not enabled:") {
        format!(
            "a part of Atelier the new version needs ({}) wasn't switched on",
            m.trim()
        )
    } else if fail.starts_with("front page did not render") {
        "your front page didn't render for visitors".to_string()
    } else if fail.starts_with("front page returns") {
        match http_status(fail) {
            Some(code) => format!("your front page answered visitors with an error (HTTP {code})"),
            None => "your front page answered visitors with an error".to_string(),
        }
    } else if fail.contains("/user/login") || fail.starts_with("dynamic route") {
        "the login page didn't work for visitors".to_string()
    } else {
        format!("the site's health check said \"{fail}\"")
    }
}

/// The health check's front-page warning (a content setting, not a broken
/// site: cms 0.38.1, DECISIONS 0562), in the owner's words. `None` without one.
pub fn front_page_warning(stderr: &str) -> Option<String> {
    let line = stderr
        .lines()
        .filter_map(|l| {
            l.split_once("[health] WARN: front page")
                .map(|(_, w)| w.trim())
        })
        .next_back()?;
    if line.contains("HTTP 403") {
        // `… because "Home" (page.front = /node/2) is not published …`
        let title = line
            .split_once('"')
            .and_then(|(_, rest)| rest.split_once('"'))
            .map(|(t, _)| t);
        let page = match title {
            Some(t) if !t.is_empty() => format!("Your front page ({t})"),
            _ => "Your front page".to_string(),
        };
        Some(format!(
            "{page} isn't published, so visitors get the access-denied page. Publish it, or \
             choose another page in Navigation & Pages → Special pages."
        ))
    } else if line.contains("HTTP 404") {
        Some(
            "The page chosen as your front page no longer exists, so visitors get the \
             not-found page. Choose another page in Navigation & Pages → Special pages."
                .to_string(),
        )
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_keep_tag_is_a_valid_repository_for_every_project_name() {
        for (project, want) in [
            ("atelier", "atelier-keep/atelier:last-ready"),
            (
                "atelier-oss-kerala",
                "atelier-keep/atelier-oss-kerala:last-ready",
            ),
            ("my-stack-", "atelier-keep/my-stack:last-ready"),
            ("a__b", "atelier-keep/a-b:last-ready"),
            ("---", "atelier-keep/atelier:last-ready"),
        ] {
            let mut s = Stack::at("/tmp/x");
            s.project = Some(project.to_string());
            assert_eq!(keep_tag(&s), want, "{project}");
        }
    }

    #[test]
    fn keep_repos_are_told_apart_from_lookalikes() {
        assert!(is_keep_repo("atelier-keep/blog"));
        assert!(!is_keep_repo("atelier-keeper/blog"));
        assert!(!is_keep_repo(IMAGE_REPO));
    }

    #[test]
    fn the_recorded_digest_prefers_atelier_then_the_configured_repository() {
        let ours = format!("{IMAGE_REPO}@sha256:aaa");
        let mirror = "registry.example/atelier-cms@sha256:aaa".to_string();
        assert_eq!(
            pick_repo_digest(&[mirror.clone(), ours.clone()], "x:latest"),
            Some(ours)
        );
        assert_eq!(
            pick_repo_digest(
                std::slice::from_ref(&mirror),
                "registry.example/atelier-cms:latest"
            ),
            Some(mirror)
        );
        assert_eq!(pick_repo_digest(&[], "x"), None);
    }

    #[test]
    fn a_record_reads_back_and_a_broken_one_is_none() {
        let dir = std::env::temp_dir().join(format!("atelier-last-ready-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let s = Stack::at(&dir);
        assert!(read(&s).is_none());
        let r = LastReady {
            id: "sha256:1".into(),
            image: Some(format!("{IMAGE_REPO}@sha256:d237")),
            version: Some("0.36.1".into()),
        };
        write(&s, &r).unwrap();
        assert_eq!(read(&s), Some(r.clone()));
        assert_eq!(r.reference(&s), format!("{IMAGE_REPO}@sha256:d237"));
        assert_eq!(r.named(), "0.36.1");
        std::fs::write(path(&s), "{nope").unwrap();
        assert!(read(&s).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_local_build_is_run_by_its_kept_tag() {
        let mut s = Stack::at("/tmp/x");
        s.project = Some("blog".into());
        let r = LastReady {
            id: "sha256:1".into(),
            image: None,
            version: None,
        };
        assert_eq!(r.reference(&s), "atelier-keep/blog:last-ready");
        assert_eq!(r.named(), "the version it ran before");
    }

    #[test]
    fn the_health_checks_known_failures_are_worded() {
        // OSS Kerala's 0.38.0 update log, 2026-12-12.
        let log = "[converge] running health check\n[health] FAIL: front page returns \
                   HTTP 403 for an anonymous visitor (page.front = /node/2) — the site has no \
                   working front door\n[converge] FATAL: rolled back to pre-upgrade snapshot\n";
        assert_eq!(
            health_reason(log).unwrap(),
            "your front page answered visitors with an error (HTTP 403)"
        );
        assert_eq!(
            health_reason("[health] FAIL: pending database updates remain after converge").unwrap(),
            "some of the new version's database updates didn't finish"
        );
        assert_eq!(
            health_reason("[health] FAIL: Drupal does not bootstrap").unwrap(),
            "the new version couldn't start on your site's data"
        );
        assert_eq!(
            health_reason("[health] FAIL: something new").unwrap(),
            "the site's health check said \"something new\""
        );
        assert!(health_reason("[converge] FATAL: database not reachable after 60s").is_none());
    }

    #[test]
    fn the_front_page_warning_names_the_page() {
        let stderr = "[health] WARN: front page returns HTTP 403 because \"Home\" (page.front = \
                      /node/2) is not published — a content setting, not a broken site; publish \
                      it or choose another front page\n";
        assert_eq!(
            front_page_warning(stderr).unwrap(),
            "Your front page (Home) isn't published, so visitors get the access-denied page. \
             Publish it, or choose another page in Navigation & Pages → Special pages."
        );
        let gone = "[health] WARN: front page returns HTTP 404 because the page it points at \
                    (page.front = /node/9) no longer exists — a content setting";
        assert!(front_page_warning(gone)
            .unwrap()
            .contains("no longer exists"));
        assert!(front_page_warning("[health] WARN: no AI provider connected yet").is_none());
    }
}
