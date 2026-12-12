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
//! `atelier-keep/<project>-<hash>:last-ready` at the same moment, so neither
//! the clean-up after another site's update nor a moving tag (`:latest`) takes
//! the way back away. The tag moves on with the next Ready, which leaves the
//! older image untagged for the clean-up to take. After a rollback `.env` names
//! that tag (one pin form on both image stores); the recorded registry digest
//! is only where a removed image is downloaded again from.

use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use sha2::{Digest, Sha256};

use crate::image_origin::{same_repository, Inspected, Store};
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
    /// `repo@sha256:…`, when the image came from a registry: what is pulled
    /// again if the image is gone (then tagged [`keep_tag`] again). `None` for
    /// a build made on this computer, or when its origin can't be told.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// The kept tag it carries ([`keep_tag`]), so a tag named by an older
    /// scheme is still known to be this site's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    /// `org.opencontainers.image.version` of that image, when it says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

impl LastReady {
    /// What `.env` names to run it: always the kept tag. A digest reference
    /// would do on the classic image store only: on the containerd store
    /// `repo@sha256:…` resolves only while an image of that repository still
    /// carries the digest, which ends when the tag moves on ("No such image",
    /// scenario 32 on d34dwind, 2026-12-12).
    pub fn reference(&self, stack: &Stack) -> String {
        keep_tag(stack)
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

/// `atelier-keep/<project>-<hash>:last-ready`. A compose project name allows
/// `_` and a trailing `-`, a repository path component neither, so both are
/// folded away; the first 8 hex digits of the exact name's SHA-256 keep two
/// projects that fold alike (`my_site`, `my-site`) apart.
pub fn keep_tag(stack: &Stack) -> String {
    keep_tag_for(&stack.project_name())
}

fn keep_tag_for(project: &str) -> String {
    let hash = Sha256::digest(project.as_bytes());
    let short: String = hash[..4].iter().map(|b| format!("{b:02x}")).collect();
    format!("{KEEP_REPO}/{}-{short}:{KEEP_TAG}", keep_name(project))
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

/// The `repo@sha256:…` an image can be pulled again as: one of the
/// repositories it was really pulled from ([`Inspected::pulled_from`]: on the
/// containerd store `RepoDigests` lists every local name, a kept tag and local
/// builds included) with its registry digest ([`Inspected::registry_digest`]).
/// Atelier's repository first, then its retired name, then the repository
/// `.env` names, then any it was pulled from. `None` for a local build, or when
/// the origin can't be told (a containerd store on a Docker without `Identity`).
pub fn registry_reference(
    inspected: &Inspected,
    store: Option<Store>,
    configured: &str,
) -> Option<String> {
    let mut repos = inspected.pulled_from(store)?;
    if inspected.containerd(store) {
        // `Identity.Pull` drops a registry's port (`localhost:5000/x` is
        // recorded as `localhost/x`, Docker 29.10, checked on d34dwind
        // 2026-12-12): the image's own name for it keeps the port.
        let local: Vec<String> = inspected
            .repo_digests
            .iter()
            .flatten()
            .filter_map(|d| d.split_once('@').map(|(n, _)| n.to_string()))
            .chain(inspected.tags().iter().map(|t| repo_of(t)))
            .collect();
        for r in &mut repos {
            if let Some(named) = local
                .iter()
                .find(|n| !same_repository(n, r) && same_repository(&without_port(n), r))
            {
                *r = named.clone();
            }
        }
    }
    let configured_repo = repo_of(configured);
    let repo = [IMAGE_REPO, LEGACY_IMAGE_REPO, configured_repo.as_str()]
        .iter()
        .find_map(|want| repos.iter().find(|r| same_repository(r, want)))
        .or_else(|| repos.first())?;
    let digest = if inspected.containerd(store) {
        inspected.registry_digest(store)?
    } else {
        // Classic store: the digest this repository lists (an image pulled
        // under two names lists one per name).
        inspected
            .repo_digests
            .iter()
            .flatten()
            .filter_map(|d| d.split_once('@'))
            .find(|(name, _)| same_repository(name, repo))
            .map(|(_, d)| d.to_string())?
    };
    digest
        .starts_with("sha256:")
        .then(|| format!("{repo}@{digest}"))
}

/// `repo` without a port on its registry host (`localhost:5000/x` → `localhost/x`).
fn without_port(repo: &str) -> String {
    match repo.split_once('/') {
        Some((host, rest)) if host.contains(':') => {
            format!("{}/{rest}", host.split(':').next().unwrap_or(host))
        }
        _ => repo.to_string(),
    }
}

/// The repository part of an image reference (`repo:tag` or `repo@digest`).
fn repo_of(image: &str) -> String {
    let name = image.split('@').next().unwrap_or(image);
    match name.rsplit_once(':') {
        Some((r, tag)) if !tag.contains('/') => r.to_string(),
        _ => name.to_string(),
    }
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
            ("atelier", "atelier-keep/atelier-"),
            ("atelier-oss-kerala", "atelier-keep/atelier-oss-kerala-"),
            ("my-stack-", "atelier-keep/my-stack-"),
            ("a__b", "atelier-keep/a-b-"),
            ("---", "atelier-keep/atelier-"),
        ] {
            let mut s = Stack::at("/tmp/x");
            s.project = Some(project.to_string());
            let tag = keep_tag(&s);
            let (repo, t) = tag.rsplit_once(':').unwrap();
            assert_eq!(t, "last-ready", "{project}");
            let hash = repo
                .strip_prefix(want)
                .unwrap_or_else(|| panic!("{project}: {tag}"));
            assert!(
                hash.len() == 8 && hash.chars().all(|c| c.is_ascii_hexdigit()),
                "{project}: {tag}"
            );
            assert!(is_keep_repo(repo), "{tag}");
        }
    }

    #[test]
    fn projects_that_fold_alike_keep_different_tags() {
        // `my_site` and `my-site` are two compose projects (two sites), but
        // both fold to `my-site` (review 2026-12-12, F6).
        assert_ne!(keep_tag_for("my_site"), keep_tag_for("my-site"));
        assert_ne!(keep_tag_for("blog-"), keep_tag_for("blog"));
        assert_eq!(keep_tag_for("blog"), keep_tag_for("blog"));
    }

    #[test]
    fn keep_repos_are_told_apart_from_lookalikes() {
        assert!(is_keep_repo("atelier-keep/blog"));
        assert!(!is_keep_repo("atelier-keeper/blog"));
        assert!(!is_keep_repo(IMAGE_REPO));
    }

    fn inspected(json: &str) -> Inspected {
        crate::image_origin::parse(json).unwrap().remove(0)
    }

    #[test]
    fn the_recorded_digest_prefers_atelier_then_the_configured_repository() {
        // Classic store: `RepoDigests` are the pulls, one per repository.
        let classic = inspected(&format!(
            r#"[{{"Id":"sha256:1","RepoDigests":["registry.example/atelier-cms@sha256:bbb",
                "{IMAGE_REPO}@sha256:aaa"]}}]"#
        ));
        assert_eq!(
            registry_reference(&classic, Some(Store::Classic), "x:latest"),
            Some(format!("{IMAGE_REPO}@sha256:aaa"))
        );
        let mirror = inspected(
            r#"[{"Id":"sha256:1","RepoDigests":["other.example/x@sha256:ccc",
                "registry.example/atelier-cms@sha256:bbb"]}]"#,
        );
        assert_eq!(
            registry_reference(
                &mirror,
                Some(Store::Classic),
                "registry.example/atelier-cms:latest"
            ),
            Some("registry.example/atelier-cms@sha256:bbb".to_string())
        );
        // The retired name before an unrelated repository (F8).
        let legacy = inspected(&format!(
            r#"[{{"Id":"sha256:1","RepoDigests":["other.example/x@sha256:ccc",
                "{LEGACY_IMAGE_REPO}@sha256:ddd"]}}]"#
        ));
        assert_eq!(
            registry_reference(&legacy, Some(Store::Classic), "y:1"),
            Some(format!("{LEGACY_IMAGE_REPO}@sha256:ddd"))
        );
        // A local build has no pull.
        let local = inspected(r#"[{"Id":"sha256:1","RepoDigests":[]}]"#);
        assert_eq!(registry_reference(&local, Some(Store::Classic), "x"), None);
    }

    #[test]
    fn on_containerd_a_kept_tag_is_never_taken_for_the_registry() {
        // Containerd lists every local name as a "digest", the kept tag
        // included; only `Identity.Pull` says where it came from (F1).
        let pulled = inspected(&format!(
            r#"[{{"Id":"sha256:abc","Descriptor":{{}},
                "RepoDigests":["atelier-keep/blog-1234abcd@sha256:abc","{IMAGE_REPO}@sha256:abc"],
                "Identity":{{"Pull":[{{"Repository":"{IMAGE_REPO}"}}]}}}}]"#
        ));
        assert_eq!(
            registry_reference(&pulled, Some(Store::Containerd), "atelier-keep/blog:x"),
            Some(format!("{IMAGE_REPO}@sha256:abc"))
        );
        let built = inspected(
            r#"[{"Id":"sha256:abc","Descriptor":{},
                "RepoDigests":["atelier-keep/blog-1234abcd@sha256:abc","atelier-cms@sha256:abc"],
                "Identity":{"Build":[{"Ref":"x"}]}}]"#,
        );
        assert_eq!(
            registry_reference(&built, Some(Store::Containerd), "atelier-cms:dev"),
            None
        );
        // Docker 29.10's `Identity` for a pull from `localhost:35999` (d34dwind,
        // 2026-12-12): the port is gone there, the image's own name keeps it.
        let ported = inspected(
            r#"[{"Id":"sha256:9db2","Descriptor":{},
                "RepoTags":["localhost:35999/identcheck:x"],
                "RepoDigests":["localhost:35999/identcheck@sha256:9db2"],
                "Identity":{"Pull":[{"Repository":"docker.io/library/alpine"},
                                    {"Repository":"localhost/identcheck"}]}}]"#,
        );
        assert_eq!(
            registry_reference(
                &ported,
                Some(Store::Containerd),
                "localhost:35999/identcheck:x"
            ),
            Some("localhost:35999/identcheck@sha256:9db2".to_string())
        );
        // No `Identity` (an older Docker on containerd): unknown, not guessed.
        let unknown =
            inspected(r#"[{"Id":"sha256:abc","Descriptor":{},"RepoDigests":["x@sha256:abc"]}]"#);
        assert_eq!(
            registry_reference(&unknown, Some(Store::Containerd), "x:1"),
            None
        );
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
            tag: Some(keep_tag(&s)),
            version: Some("0.36.1".into()),
        };
        write(&s, &r).unwrap();
        assert_eq!(read(&s), Some(r.clone()));
        // Run by the kept tag on both stores, even with a registry digest (F1).
        assert_eq!(r.reference(&s), keep_tag(&s));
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
            tag: None,
            version: None,
        };
        assert_eq!(r.reference(&s), keep_tag(&s));
        assert!(r.reference(&s).starts_with("atelier-keep/blog-"));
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
