//! `doctor` — diagnose an appliance, and (on request) repair it.
//!
//! Three tiers, checked in dependency order, because a failure in one makes the
//! next meaningless: the **host** must have Docker before a **stack** can run,
//! and the stack must be up before the **site** inside it can be asked anything.
//! A tier whose prerequisite failed is reported as [`Severity::Skipped`], never
//! as a failure — "we couldn't look" and "we looked and it's broken" are
//! different answers, and collapsing them is exactly what made the update-check
//! bug report undiagnosable (DECISIONS 0311).
//!
//! Diagnosis is read-only. [`fix`] applies a **safe ladder** — the repairs whose
//! worst case is lost time, never lost data:
//!
//! 1. re-scaffold a missing/incomplete `compose.yaml` + `.env`
//! 2. restart Docker, then start the site — when Docker isn't answering or
//!    left the site's network half attached, and only once the owner said yes
//!    (it stops everything running in Docker on the computer)
//! 3. `docker compose up -d` — bring the containers back
//! 4. `drush cache:rebuild` — the Drupal reflex, and the floor of any repair
//! 5. `drush updatedb -y` — finish a half-applied upgrade
//! 6. re-assert `www-data` ownership of the files tree
//! 7. re-run `converge.sh` — the appliance's own self-heal, which snapshots
//!    first and rolls back on failure, so even the hammer is reversible
//!
//! Deliberately NOT in the ladder, at any flag: `down -v`, reinstall, restore.
//! Those destroy data, so doctor only ever *names* them as the next step.

use std::borrow::Cow;

use serde::{Deserialize, Serialize};

use crate::docker::{self, compose, preflight, probe};
use crate::ops::{self, Reporter, Stage, DRUSH, FILES_DIR};
use crate::stack::Stack;

/// How a single check came out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// Verified good.
    Ok,
    /// Working, but something is off or unfinished (onboarding not done, a
    /// missing optional plugin). Never fails the exit code.
    Warn,
    /// Genuinely broken — the appliance can't do its job until it's addressed.
    Fail,
    /// Not checked, because a prerequisite failed. Not a verdict.
    Skipped,
}

impl Severity {
    pub fn is_ok(self) -> bool {
        matches!(self, Severity::Ok)
    }
}

/// Which tier a check belongs to — the grouping a report renders under.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tier {
    /// A remote site only: this machine reaching the server (SSH login, the
    /// Manager's key, the server's `atelier` CLI). Always runs here.
    Connection,
    /// The machine the site runs on: Docker, ports, disk. That is the server,
    /// not this machine, for a remote site — see [`HostTier`].
    Host,
    /// `~/.atelier` and the containers it describes.
    Stack,
    /// Drupal, inside the running `app` container.
    Site,
}

/// Which machine a check ran on (m2-9). Every check of a local site runs here;
/// a remote site's own Host/Stack/Site checks run on the server, by the
/// server's `atelier doctor`, and only its [`Tier::Connection`] checks run here.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostTier {
    /// This machine.
    #[default]
    Local,
    /// The server behind this SSH target.
    Remote(String),
}

impl HostTier {
    pub fn is_local(&self) -> bool {
        matches!(self, HostTier::Local)
    }
}

/// One diagnosis. `id` is stable and greppable (`site.pending_updates`) so a
/// pasted `--json` report can be reasoned about without parsing prose.
///
/// `Deserialize` because a remote site's report is the server's own
/// `atelier doctor --json`, read back over SSH (m2-9).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Check {
    pub id: Cow<'static, str>,
    pub tier: Tier,
    pub label: Cow<'static, str>,
    /// The machine it ran on. Omitted from JSON for this machine, so a local
    /// report reads exactly as before.
    #[serde(default, skip_serializing_if = "HostTier::is_local")]
    pub on: HostTier,
    pub severity: Severity,
    /// What we actually observed. Present whenever it adds anything beyond the
    /// label — the error text, the port number, the pending update count.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// What the user should do. Always present when not [`Severity::Ok`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remedy: Option<String>,
    /// The repair `--fix` would attempt, if any. `None` means doctor can't fix
    /// this one — the remedy is the user's to carry out.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix: Option<Repair>,
}

impl Check {
    pub(crate) fn ok(
        id: impl Into<Cow<'static, str>>,
        tier: Tier,
        label: impl Into<Cow<'static, str>>,
    ) -> Self {
        Check {
            id: id.into(),
            tier,
            label: label.into(),
            on: HostTier::Local,
            severity: Severity::Ok,
            detail: None,
            remedy: None,
            fix: None,
        }
    }

    pub(crate) fn bad(
        id: impl Into<Cow<'static, str>>,
        tier: Tier,
        label: impl Into<Cow<'static, str>>,
        severity: Severity,
        remedy: impl Into<String>,
    ) -> Self {
        Check {
            id: id.into(),
            tier,
            label: label.into(),
            on: HostTier::Local,
            severity,
            detail: None,
            remedy: Some(remedy.into()),
            fix: None,
        }
    }

    pub(crate) fn skipped(
        id: impl Into<Cow<'static, str>>,
        tier: Tier,
        label: impl Into<Cow<'static, str>>,
        why: impl Into<String>,
    ) -> Self {
        Check {
            id: id.into(),
            tier,
            label: label.into(),
            on: HostTier::Local,
            severity: Severity::Skipped,
            detail: Some(why.into()),
            remedy: None,
            fix: None,
        }
    }

    pub(crate) fn detail(mut self, d: impl Into<String>) -> Self {
        self.detail = Some(d.into());
        self
    }

    fn fixable(mut self, repair: Repair) -> Self {
        self.fix = Some(repair);
        self
    }

    /// Mark the machine this check ran on.
    pub(crate) fn on(mut self, on: HostTier) -> Self {
        self.on = on;
        self
    }
}

/// A repair doctor knows how to perform. Ordered as the ladder runs: cheapest
/// and most local first, so a site that only needed a cache rebuild never gets
/// a converge run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Repair {
    /// Write back a missing `compose.yaml` / `.env` key.
    Scaffold,
    /// Restart Docker (it isn't answering, or left the site's network half
    /// attached), then start the site. Stops every container on this
    /// computer, so it is only run once the owner said yes
    /// ([`Reporter::confirm_docker_restart`]).
    RestartDocker,
    /// `docker compose up -d`.
    StartContainers,
    /// `drush cache:rebuild` — the Drupal reflex.
    CacheRebuild,
    /// `drush updatedb -y` — finish pending database updates.
    RunUpdates,
    /// `chown -R www-data:www-data` on the files tree.
    FixFilePermissions,
    /// Re-run the appliance's `converge.sh` (snapshot + rollback built in).
    Converge,
}

impl Repair {
    /// What this repair does, in the user's language.
    pub fn describe(self) -> &'static str {
        match self {
            Repair::Scaffold => "Restore the stack files (compose.yaml + edge.conf + .env)",
            Repair::RestartDocker => "Restart Docker, then start the site",
            Repair::StartContainers => "Start the appliance containers",
            Repair::CacheRebuild => "Rebuild Drupal's caches",
            Repair::RunUpdates => "Run the pending database updates",
            Repair::FixFilePermissions => "Repair ownership of the uploaded-files directory",
            Repair::Converge => {
                "Re-run the appliance's self-heal (snapshots first, rolls back on failure)"
            }
        }
    }
}

/// What happened when a repair ran.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Action {
    pub repair: Repair,
    pub description: Cow<'static, str>,
    pub succeeded: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// The full result of a doctor run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Report {
    pub checks: Vec<Check>,
    /// Repairs attempted this run. Empty for a plain diagnosis.
    #[serde(default)]
    pub actions: Vec<Action>,
}

impl Report {
    /// Nothing is failing. Warnings don't count — they're advisory by definition.
    pub fn healthy(&self) -> bool {
        !self.checks.iter().any(|c| c.severity == Severity::Fail)
    }

    pub fn count(&self, severity: Severity) -> usize {
        self.checks
            .iter()
            .filter(|c| c.severity == severity)
            .count()
    }

    /// The repairs doctor could attempt, deduplicated and in ladder order — what
    /// `--fix` would run, and what a diagnosis-only report offers.
    pub fn available_repairs(&self) -> Vec<Repair> {
        let mut repairs: Vec<Repair> = self
            .checks
            .iter()
            .filter(|c| c.severity != Severity::Ok && c.severity != Severity::Skipped)
            .filter_map(|c| c.fix)
            .collect();
        repairs.sort();
        repairs.dedup();
        repairs
    }
}

// --- diagnosis ---------------------------------------------------------------

/// Examine the host, the stack and the site. Read-only — never mutates anything.
pub fn diagnose(stack: &Stack) -> Report {
    let mut checks = Vec::new();

    let host_ok = check_host(stack, &mut checks);
    let stack_ok = check_stack(stack, host_ok, &mut checks);
    check_site(stack, stack_ok, &mut checks);

    Report {
        checks,
        actions: Vec::new(),
    }
}

/// Diagnose, then climb the repair ladder one rung at a time, re-diagnosing
/// after each — stopping the moment the appliance is healthy.
///
/// Re-diagnosing between rungs is what keeps the ladder honest in both
/// directions. It stops early, so a site that only needed a cache rebuild never
/// gets a `converge` run it didn't need. And it can't report success it didn't
/// achieve: the returned report is a fresh reading of the state the user is
/// actually left in, not an assumption that the repairs worked. `actions`
/// records every attempt either way, including the ones that failed.
///
/// Repairs change the site, so they hold it ([`crate::oplock`]): while another
/// operation runs, the checkup's repairs are refused with
/// [`crate::oplock::SiteBusy`] (a diagnosis alone needs no lock).
pub fn fix(stack: &Stack, r: &mut dyn Reporter) -> anyhow::Result<Report> {
    let _op = crate::oplock::hold(stack, crate::oplock::Operation::Repair)?;
    let mut report = diagnose(stack);
    let mut actions = Vec::new();
    // Each repair is attempted at most once, so the loop is bounded by the
    // number of Repair variants no matter what the re-diagnosis reports.
    let mut attempted: Vec<Repair> = Vec::new();

    while let Some(repair) = report
        .available_repairs()
        .into_iter()
        .find(|candidate| !attempted.contains(candidate))
    {
        attempted.push(repair);
        r.stage(Stage::Working, repair.describe(), None);
        actions.push(match apply(stack, repair, r) {
            Ok(detail) => Action {
                repair,
                description: repair.describe().into(),
                succeeded: true,
                detail,
            },
            Err(e) => Action {
                repair,
                description: repair.describe().into(),
                succeeded: false,
                detail: Some(e),
            },
        });

        report = diagnose(stack);
        if report.healthy() {
            break;
        }
    }

    report.actions = actions;
    Ok(report)
}

/// Perform one repair. `Ok(Some(detail))` carries anything worth showing.
fn apply(stack: &Stack, repair: Repair, r: &mut dyn Reporter) -> Result<Option<String>, String> {
    match repair {
        Repair::Scaffold => stack
            .repair_scaffold()
            .map(|changes| (!changes.is_empty()).then(|| changes.join("; ")))
            .map_err(|e| format!("{e:#}")),
        Repair::RestartDocker => restart_docker_then_start(stack, r),
        Repair::StartContainers => {
            // A locked engine site stays down until its owner unlocks it.
            ops::refuse_locked(ops::engine_state_of(stack).as_deref())
                .map_err(|e| format!("{e:#}"))?;
            // `up` would create an empty database and install a fresh site over
            // an erased one; the way back is a restore, as Start says.
            ops::refuse_erased_database(stack).map_err(|e| format!("{e:#}"))?;
            // A container that lost its network: reconnect it (and reboot the
            // app that booted without it); `up` alone never would.
            ops::reconnect_site(stack, r).map_err(|e| format!("{e:#}"))?;
            // The same for a database that stopped under a running app.
            ops::revive_database(stack, r).map_err(|e| format!("{e:#}"))?;
            // `--no-recreate`: a repair creates what is missing and starts what is
            // stopped, never rebuilds a container on whatever image a shared tag
            // now names (that would be an update without its backup).
            // No deadline: `up` may pull and recreate. Recovers once from
            // Docker's leftovers (a stale network endpoint), like Start and Update.
            ops::run_recovering(
                stack,
                // scenario: doctor_fix_creates_the_removed_container_and_keeps_the_sites_image
                &["up", "-d", "--no-recreate"],
                "start the appliance",
                r,
            )
            .map_err(|e| format!("{e:#}"))?;
            // Containers report "running" the instant they start, but the
            // entrypoint then runs converge (site install or migrations) for up
            // to minutes. Re-diagnosing immediately would ask a half-booted
            // Drupal whether it bootstraps, get "no", and escalate to a repair
            // the site never needed. Wait for it to actually serve first.
            match ops::wait_until_ready(stack, ops::READY_TIMEOUT, r) {
                crate::Boot::Ready => Ok(None),
                crate::Boot::Booting => Ok(Some(
                    "started, but the console hasn't answered yet — it may still be booting"
                        .to_string(),
                )),
                crate::Boot::Failed(why) => Err(why),
            }
        }
        Repair::CacheRebuild => drush(stack, &["cache:rebuild"]).map(Some),
        Repair::RunUpdates => drush(stack, &["updatedb", "-y"]).map(Some),
        Repair::FixFilePermissions => {
            let mut c = compose(stack);
            c.args([
                "exec",
                "-T",
                "app",
                "chown",
                "-R",
                "www-data:www-data",
                FILES_DIR,
            ]);
            // `chown -R` over every upload — runs as long as the tree is big.
            docker::probe_unbounded(c).map(|_| None)
        }
        Repair::Converge => {
            // converge.sh is chatty and slow (snapshot, updatedb, config import,
            // health gate) — relay it line by line rather than leaving the user
            // staring at nothing.
            let mut c = compose(stack);
            c.args(converge_args());
            docker::run_streaming(c, "re-converge the site", |line| r.log(line))
                .map(|_| None)
                .map_err(|e| format!("{e:#}"))
        }
    }
}

/// [`Repair::RestartDocker`]: ask first (it stops everything running in
/// Docker here, not only this site), restart, then start the site the way
/// Start does. A runtime the Manager can't restart, or a "no", is a failed
/// action that says how to do it by hand.
fn restart_docker_then_start(
    stack: &Stack,
    r: &mut dyn Reporter,
) -> Result<Option<String>, String> {
    use crate::docker_runtime::{self, RestartPlan};
    let found = docker_runtime::detect();
    let name = found.runtime.name();
    if let RestartPlan::Manual { steps, .. } = &found.plan {
        return Err(format!("Atelier can't restart {name} for you. {steps}"));
    }
    let others = docker_runtime::other_running_containers(Some(&stack.project_name()));
    if !r.confirm_docker_restart(name, &docker_runtime::stops_what(others.as_deref())) {
        return Err(format!(
            "Not restarted. Restart {name} when it suits you (`atelier docker restart`)."
        ));
    }
    docker_runtime::restart(&found, r).map_err(|e| format!("{e:#}"))?;
    if !stack.exists() {
        return Ok(None);
    }
    match ops::start(stack, r) {
        Ok(true) => Ok(None),
        Ok(false) => Ok(Some(
            "started, but the console hasn't answered yet — it may still be booting".to_string(),
        )),
        Err(e) => Err(format!("{e:#}")),
    }
}

// --- tier 1: the host --------------------------------------------------------

/// Returns whether the host can run containers at all.
fn check_host(stack: &Stack, out: &mut Vec<Check>) -> bool {
    let pf = preflight();

    // Report the VERSION of each tool, not just that it's there. "Docker
    // installed ✓" is the same line on every machine and tells a bug report
    // nothing; the version is what distinguishes a host where something works
    // from one where it doesn't, and it costs one extra probe on a command the
    // user ran on purpose.
    out.push(with_version(
        flag(
            "docker.installed",
            Tier::Host,
            "Docker installed",
            pf.docker_installed,
            Severity::Fail,
            "Install Docker Desktop (Mac/Windows) or Docker Engine (Linux). Atelier runs as a \
                 container, so Docker is required.",
        ),
        pf.docker_installed.then(docker_cli_version).flatten(),
    ));
    // The engine, not the CLI — they're separate programs and routinely differ
    // (a remote context, OrbStack, colima, or a Desktop mid-upgrade), which is
    // precisely the sort of skew a report needs to name.
    out.push(with_version(
        docker_running_verdict(pf.docker_installed, pf.docker_running),
        pf.docker_running.then(docker_engine_version).flatten(),
    ));
    out.push(with_version(
        flag(
            "docker.compose",
            Tier::Host,
            "Compose plugin",
            pf.compose_available,
            Severity::Fail,
            "Install the Docker Compose plugin (it ships with Docker Desktop) — check with \
             `docker compose version`.",
        ),
        pf.compose_available.then(compose_version).flatten(),
    ));

    // buildx is the one dependency nothing else in the manager needs, so a host
    // without it works perfectly right up to the update check and then fails
    // there with no obvious link back (DECISIONS 0311). Naming it here is the
    // whole reason it's a check: it's a warning, not a failure.
    if pf.docker_installed {
        let buildx = probe({
            let mut c = docker::docker();
            c.args(["buildx", "version"]);
            c
        })
        .ok();
        out.push(with_version(
            flag(
                "docker.buildx",
                Tier::Host,
                "buildx plugin (update checks)",
                buildx.is_some(),
                Severity::Warn,
                "Install Docker's buildx plugin (`docker-buildx-plugin` on Linux; it ships with \
                 Docker Desktop). Only the update check needs it — everything else works without.",
            ),
            buildx.as_deref().and_then(parse_buildx_version),
        ));
    } else {
        out.push(Check::skipped(
            "docker.buildx",
            Tier::Host,
            "buildx plugin (update checks)",
            "Docker isn't installed.",
        ));
    }

    out.push(check_port(stack, pf.docker_running));
    out.push(check_disk(stack));
    out.push(check_docker_disk(stack, pf.docker_running));
    out.push(check_docker_memory(pf.docker_running));

    pf.ok()
}

/// Attach a tool's version as the check's detail, when we could read one.
///
/// Only ever decorates — a version we couldn't parse must never change a
/// verdict, since `preflight` already decided whether the tool works.
fn with_version(check: Check, version: Option<String>) -> Check {
    match version {
        Some(v) => check.detail(v),
        None => check,
    }
}

/// `docker --version` → `Docker version 27.3.1, build ce12230` → `27.3.1`.
fn docker_cli_version() -> Option<String> {
    let mut c = docker::docker();
    c.arg("--version");
    parse_docker_cli_version(&probe(c).ok()?)
}

fn parse_docker_cli_version(out: &str) -> Option<String> {
    // Take the token after "version", trimming the comma that precedes ", build".
    let after = out
        .split_whitespace()
        .skip_while(|w| !w.eq_ignore_ascii_case("version"))
        .nth(1)?;
    non_empty(after.trim_end_matches(','))
}

/// The daemon's own version, via `docker info`. Distinct from the CLI's — see
/// the call site.
fn docker_engine_version() -> Option<String> {
    let mut c = docker::docker();
    c.args(["info", "--format", "{{.ServerVersion}}"]);
    let out = probe(c).ok()?;
    non_empty(out.trim()).map(|v| format!("engine {v}"))
}

/// `docker compose version --short` → `2.29.7`. The `--short` form exists
/// precisely for this, so there's nothing to parse beyond a trim.
fn compose_version() -> Option<String> {
    let mut c = docker::docker();
    c.args(["compose", "version", "--short"]);
    let out = probe(c).ok()?;
    non_empty(out.trim()).map(|v| v.trim_start_matches('v').to_string())
}

/// `docker buildx version` → `github.com/docker/buildx v0.17.1 <sha>` → `0.17.1`.
/// The line leads with a package path, so the version is the first `vN…` token
/// rather than the second word.
fn parse_buildx_version(out: &str) -> Option<String> {
    let token = out.split_whitespace().find(|w| {
        w.strip_prefix('v')
            .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
    })?;
    non_empty(token.trim_start_matches('v'))
}

/// Is the console's port usable? Occupied is only a problem when it *isn't*
/// this stack's own container holding it — a running site is supposed to own
/// its port. With several sites registered, a port another site is set up on is
/// a collision waiting for both to run at once, so it is named too.
fn check_port(stack: &Stack, docker_running: bool) -> Check {
    let port = stack.http_port();
    let free = crate::sites::host_port_is_free(port);
    let ours = !free && docker_running && stack.exists() && publishes_port(stack, port);
    let claimant = dirs::home_dir()
        .and_then(|uh| crate::sites::Registry::load(&uh).ok().flatten())
        .and_then(|r| r.port_claimant(port, &stack.home).map(|s| s.slug.clone()));
    port_verdict(port, free, ours, claimant.as_deref(), stack.slug.as_deref())
}

/// Does this stack's own container publish `port`? Asks Compose (scoped to the
/// stack's project) for the host side of the console mapping: `edge` on current
/// stacks, `app` on a stack laid down before `edge` existed.
fn publishes_port(stack: &Stack, port: u16) -> bool {
    ["edge", "app"].iter().any(|service| {
        let mut c = compose(stack);
        c.args(["port", service, "80"]);
        probe(c).ok().and_then(|out| parse_published_port(&out)) == Some(port)
    })
}

/// The host port in `docker compose port` output (`0.0.0.0:41221`, possibly
/// followed by an IPv6 line `[::]:41221`).
fn parse_published_port(out: &str) -> Option<u16> {
    out.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .and_then(|l| l.rsplit(':').next())
        .and_then(|p| p.parse().ok())
}

/// The `host.port` verdict from what was observed — pure, so every branch is
/// testable without a Docker host.
///
/// - `free`: the port can be bound on this machine right now;
/// - `ours`: this stack's own container publishes it;
/// - `claimant`: another registered site is set up on the same port;
/// - `slug`: this stack's site slug, so the remedy can name `--site`.
fn port_verdict(
    port: u16,
    free: bool,
    ours: bool,
    claimant: Option<&str>,
    slug: Option<&str>,
) -> Check {
    const ID: &str = "host.port";
    const LABEL: &str = "Console port available";
    let move_cmd = match slug {
        Some(slug) => format!("`atelier --site {slug} app install --port <PORT>`"),
        None => "`atelier app install --port <PORT>`".to_string(),
    };

    if !free && !ours {
        let detail = match claimant {
            Some(other) => format!(
                "port {port} is in use by something that isn't this site (site `{other}` is set \
                 up on the same port)"
            ),
            None => format!("port {port} is in use by something that isn't Atelier"),
        };
        return Check::bad(
            ID,
            Tier::Host,
            LABEL,
            Severity::Fail,
            format!(
                "Another program is already listening on port {port}. Stop it, or move this \
                 site to a free port with {move_cmd}."
            ),
        )
        .detail(detail);
    }
    if let Some(other) = claimant {
        return Check::bad(
            ID,
            Tier::Host,
            LABEL,
            Severity::Warn,
            format!(
                "Site `{other}` is set up on port {port} too, so only one of them can run at a \
                 time. Give this one its own port with {move_cmd}."
            ),
        )
        .detail(format!("port {port} — shared with site `{other}`"));
    }
    if ours {
        return Check::ok(ID, Tier::Host, LABEL).detail(format!("port {port} — held by Atelier"));
    }
    Check::ok(ID, Tier::Host, LABEL).detail(format!("port {port}"))
}

const DISK_LABEL: &str = "Free disk space on this computer";
const DOCKER_DISK_LABEL: &str = "Free disk space for Docker";

/// Free space in the two places a site writes (M2c): this computer's disk
/// where its backups are saved (`host.disk`), and Docker's own disk
/// (`host.docker_disk`: on a Mac a virtual machine's disk, which a roomy
/// computer disk says nothing about). Warn below [`disk::WARN_BELOW`], fail
/// below [`disk::BLOCK_BELOW`], where an update is refused.
fn check_disk(stack: &Stack) -> Check {
    disk_verdict(
        "host.disk",
        DISK_LABEL,
        crate::disk::host_free(stack),
        || "Couldn't read free space on this platform.".into(),
    )
}

fn check_docker_disk(stack: &Stack, docker_running: bool) -> Check {
    if !docker_running {
        return Check::skipped(
            "host.docker_disk",
            Tier::Host,
            DOCKER_DISK_LABEL,
            "Docker isn't answering.",
        );
    }
    disk_verdict(
        "host.docker_disk",
        DOCKER_DISK_LABEL,
        crate::disk::docker_free(stack),
        || "Unknown: it is read inside a running container, and this site isn't running.".into(),
    )
}

fn disk_verdict(
    id: &'static str,
    label: &'static str,
    free: Option<crate::disk::Free>,
    unknown: impl FnOnce() -> String,
) -> Check {
    use crate::disk::Level;
    let Some(free) = free else {
        return Check::skipped(id, Tier::Host, label, unknown());
    };
    let detail = format!("{} free", crate::disk::human(free.bytes));
    let severity = match free.level() {
        Level::Ok => return Check::ok(id, Tier::Host, label).detail(detail),
        Level::Low => Severity::Warn,
        Level::TooLow => Severity::Fail,
    };
    Check::bad(id, Tier::Host, label, severity, free.remedy(false)).detail(detail)
}

const DOCKER_MEMORY_ID: &str = "host.docker_memory";
const DOCKER_MEMORY_LABEL: &str = "Memory for Docker";

/// How much memory Docker has (`docker info` MemTotal: the VM's on a Mac or
/// Windows, the computer's on Linux), with the runtime's own words for where
/// to raise it. Colima's VM has 2 GiB unless told otherwise.
fn check_docker_memory(docker_running: bool) -> Check {
    if !docker_running {
        return Check::skipped(
            DOCKER_MEMORY_ID,
            Tier::Host,
            DOCKER_MEMORY_LABEL,
            "Docker isn't answering.",
        );
    }
    let mut c = docker::docker();
    c.args([
        "info",
        "--format",
        "{{.MemTotal}}|{{.CgroupVersion}}|{{.OperatingSystem}}|{{.Name}}",
    ]);
    let info = probe(c).ok();
    docker_memory_verdict(info.as_deref(), crate::docker_runtime::HostOs::current())
}

/// The floor below which a site's converge (Drupal + Postgres + nginx) is
/// likely to be killed for lack of memory. A starting point, not a measured
/// peak (the M3 state set measures it).
const DOCKER_MEMORY_FLOOR_MIB: u64 = 4096;

/// [`check_docker_memory`] on `docker info`'s answer
/// (`MemTotal|CgroupVersion|OperatingSystem|Name`).
fn docker_memory_verdict(info: Option<&str>, os: crate::docker_runtime::HostOs) -> Check {
    use crate::docker_runtime::{colima_profile, detect_from, memory_remedy, Signals};
    let Some(info) = info else {
        return Check::skipped(
            DOCKER_MEMORY_ID,
            Tier::Host,
            DOCKER_MEMORY_LABEL,
            "Docker didn't say how much memory it has.",
        );
    };
    let mut parts = info.trim().splitn(4, '|');
    let bytes = parts.next().and_then(|b| b.trim().parse::<u64>().ok());
    let cgroup = parts.next().unwrap_or("").trim().to_string();
    let signals = Signals {
        operating_system: parts.next().map(str::to_string),
        name: parts.next().map(str::to_string),
        ..Signals::default()
    };
    let Some(bytes) = bytes else {
        return Check::skipped(
            DOCKER_MEMORY_ID,
            Tier::Host,
            DOCKER_MEMORY_LABEL,
            "Docker didn't say how much memory it has.",
        );
    };
    let runtime = detect_from(&signals, os);
    let mib = bytes / (1024 * 1024);
    let mut detail = format!("{:.1} GiB", mib as f64 / 1024.0);
    // cgroup v1: whether a kill by the VM's own out-of-memory killer sets
    // Docker's flag is unverified, so a start may miss saying why.
    if cgroup == "1" {
        detail.push_str(
            "; cgroup v1, so Atelier may not see when Docker stops a site for lack of memory",
        );
    }
    if mib >= DOCKER_MEMORY_FLOOR_MIB {
        return Check::ok(DOCKER_MEMORY_ID, Tier::Host, DOCKER_MEMORY_LABEL).detail(detail);
    }
    let profile = colima_profile(&signals);
    Check::bad(
        DOCKER_MEMORY_ID,
        Tier::Host,
        DOCKER_MEMORY_LABEL,
        Severity::Warn,
        format!(
            "Docker has less than {} GiB of memory, so a site may run out while it starts or \
             updates. {} (4 GiB or more), or run fewer sites at once.",
            DOCKER_MEMORY_FLOOR_MIB / 1024,
            memory_remedy(runtime, profile.as_deref())
        ),
    )
    .detail(detail)
}

/// A service Docker stopped for lack of memory: `State.OOMKilled` now, or an
/// `oom` event in the last day (Docker keeps its last 256 events, and a
/// restart clears the flag). `None`: Docker didn't answer.
fn memory_verdict(
    oom: Option<std::collections::BTreeSet<String>>,
    remedy: impl FnOnce() -> String,
) -> Check {
    const ID: &str = "stack.memory";
    const LABEL: &str = "Enough memory for the site";
    let Some(oom) = oom else {
        return Check::skipped(ID, Tier::Stack, LABEL, "Docker didn't answer.");
    };
    if oom.is_empty() {
        return Check::ok(ID, Tier::Stack, LABEL);
    }
    let parts: Vec<&str> = oom
        .iter()
        .map(|s| match s.as_str() {
            "db" => "the database",
            "app" => "the app",
            "edge" => "the web server",
            other => other,
        })
        .collect();
    Check::bad(
        ID,
        Tier::Stack,
        LABEL,
        Severity::Warn,
        format!(
            "Docker stopped part of your site because it ran out of memory. {}, or stop \
             other sites.",
            remedy()
        ),
    )
    .detail(format!("out of memory: {}", parts.join(", ")))
}

// --- tier 2: the stack -------------------------------------------------------

/// An install made before per-site database passwords has no `DB_PASSWORD` and
/// runs on compose's shared default. Advisory only: the database isn't published
/// outside the stack, and rotation doesn't exist yet — so there is deliberately
/// no `.fixable(..)` and no command in the remedy.
fn db_password_verdict(password: Option<&str>) -> Check {
    match password {
        None | Some("") | Some("aincient") => Check::bad(
            "stack.db_password",
            Tier::Stack,
            "Database password",
            Severity::Warn,
            format!(
                "It isn't reachable from outside the stack, but a future update will rotate \
                 it. If the site can't reach its database after a reinstall, \
                 {} explains how to recover.",
                crate::stack::DB_PASSWORD_RECOVERY_URL
            ),
        )
        .detail("This site's database uses the shared default password."),
        Some(_) => Check::ok("stack.db_password", Tier::Stack, "Database password"),
    }
}

/// Returns whether the `app` container is running — the gate for the site tier.
fn check_stack(stack: &Stack, host_ok: bool, out: &mut Vec<Check>) -> bool {
    // The stack files are on disk, so this one is answerable even without Docker.
    let scaffolded = stack.exists();
    out.push(if scaffolded {
        // The channel rides along on this line: which image stream an install
        // follows explains both "why do I have no updates" (pinned) and "why did
        // something change under me" (edge), and a pasted report should answer
        // those without a second command.
        Check::ok("stack.present", Tier::Stack, "Stack files present").detail(format!(
            "{} — {} ({})",
            stack.home.display(),
            stack.image(),
            stack.channel().name()
        ))
    } else {
        Check::bad(
            "stack.present",
            Tier::Stack,
            "Stack files present",
            Severity::Fail,
            "No appliance is installed here. Run `atelier app install`.",
        )
        .detail(format!("nothing at {}", stack.home.display()))
    });

    // A stack with no HASH_SALT can't boot Drupal at all (compose refuses to
    // interpolate it), and it's a plain missing line — safe to write back.
    if scaffolded {
        let salt = stack.env_get("HASH_SALT");
        out.push(match salt {
            Some(s) if s.len() >= 32 => {
                Check::ok("stack.env", Tier::Stack, "Stack settings (.env)")
            }
            _ => Check::bad(
                "stack.env",
                Tier::Stack,
                "Stack settings (.env)",
                Severity::Fail,
                "The stack's .env is missing its HASH_SALT — Drupal can't boot without one.",
            )
            .fixable(Repair::Scaffold),
        });
        out.push(db_password_verdict(stack.env_get("DB_PASSWORD").as_deref()));
        out.push(backups_verdict(ops::backups_writable(stack)));
    } else {
        out.push(Check::skipped(
            "stack.env",
            Tier::Stack,
            "Stack settings (.env)",
            "No stack yet.",
        ));
    }

    // An install made before the appliance's registry package was renamed still
    // points at the old name, which no longer answers — so every update check fails
    // and no update can ever arrive. A warning rather than a failure: the site itself
    // runs fine on the image it already has, which is exactly why this goes unnoticed.
    if scaffolded {
        out.push(match stack.pending_image_repo_migration() {
            Some((from, to)) => Check::bad(
                "stack.image_repo",
                Tier::Stack,
                "Appliance image name current",
                Severity::Warn,
                "This install points at the image name Atelier was published under \
                 before the repository was renamed. That name no longer answers, so \
                 updates can't be found through it.",
            )
            .detail(format!("{from} → {to}"))
            .fixable(Repair::Scaffold),
            None => Check::ok(
                "stack.image_repo",
                Tier::Stack,
                "Appliance image name current",
            ),
        });
    } else {
        out.push(Check::skipped(
            "stack.image_repo",
            Tier::Stack,
            "Appliance image name current",
            "No stack yet.",
        ));
    }

    // The db image too (cms #86). Not repaired here: the new image's glibc sorts
    // text differently and only an app whose converge reindexes may start on it,
    // which `atelier app update` checks in the running container before it moves.
    if scaffolded {
        out.push(match stack.pending_db_image_migration() {
            Some((from, to)) => Check::bad(
                "stack.db_image",
                Tier::Stack,
                "Database server receives security fixes",
                Severity::Warn,
                "The database server runs an image we no longer ship. `atelier app \
                 update` moves it once your site runs a version that rebuilds its \
                 indexes for the new system libraries.",
            )
            .detail(format!("{from} → {to}")),
            None => Check::ok(
                "stack.db_image",
                Tier::Stack,
                "Database server receives security fixes",
            ),
        });
    } else {
        out.push(Check::skipped(
            "stack.db_image",
            Tier::Stack,
            "Database server receives security fixes",
            "No stack yet.",
        ));
    }

    // The edge's nginx tag was baked into compose.yaml at install time, so an old
    // install keeps pulling the last build of a line nginx no longer patches, or the
    // full image we stopped shipping. The site runs fine, which is why it's a
    // warning — and why it goes unnoticed.
    if scaffolded {
        out.push(match stack.pending_edge_image_migration() {
            Some((from, to)) => Check::bad(
                "stack.edge_image",
                Tier::Stack,
                "Web server receives security fixes",
                Severity::Warn,
                "The edge web server runs an nginx image we no longer ship. `atelier app \
                 update` moves it and keeps your compose.yaml edits; doctor can instead \
                 rewrite the stack files.",
            )
            .detail(format!(
                "{from} → {to}: {}",
                crate::stack::edge_nginx_upgrade_reason(&from)
            ))
            .fixable(Repair::Scaffold),
            None => Check::ok(
                "stack.edge_image",
                Tier::Stack,
                "Web server receives security fixes",
            ),
        });
    } else {
        out.push(Check::skipped(
            "stack.edge_image",
            Tier::Stack,
            "Web server receives security fixes",
            "No stack yet.",
        ));
    }

    if !host_ok || !scaffolded {
        // Say which prerequisite is actually missing. "Docker isn't ready" on a
        // machine with perfectly good Docker sends the user to fix the wrong
        // thing — the same undiagnosability that motivated this command.
        let why = if !host_ok {
            "Docker isn't ready — fix the checks above first."
        } else {
            "No appliance is installed here yet."
        };
        for (id, label) in [
            ("stack.compose_valid", "compose.yaml is valid"),
            ("stack.files_current", "Stack files match this manager"),
            ("stack.db", "Database container healthy"),
            ("stack.app", "Appliance container running"),
            ("stack.network", NETWORK_LABEL),
            ("stack.memory", "Enough memory for the site"),
        ] {
            out.push(Check::skipped(id, Tier::Stack, label, why));
        }
        return false;
    }

    // `compose config -q` parses and interpolates the file without running
    // anything — it catches a truncated compose.yaml or an unset variable.
    let mut cfg = compose(stack);
    cfg.args(["config", "-q"]);
    out.push(match probe(cfg) {
        Ok(_) => Check::ok("stack.compose_valid", Tier::Stack, "compose.yaml is valid"),
        Err(e) => Check::bad(
            "stack.compose_valid",
            Tier::Stack,
            "compose.yaml is valid",
            Severity::Fail,
            "The stack's compose.yaml doesn't parse. Doctor can rewrite it from the built-in \
             template (your data volumes are untouched).",
        )
        .detail(first_line(&e))
        .fixable(Repair::Scaffold),
    });

    // A stack laid down by an older manager still publishes `app` directly and
    // has no `edge.conf`: it runs, but visitors miss the frozen-snapshot edge
    // (cms 0416 Phase 3). A warning, fixable: the rewrite keeps the old files
    // aside and never touches the data volumes.
    out.push(if stack.stack_files_current() {
        Check::ok(
            "stack.files_current",
            Tier::Stack,
            "Stack files match this manager",
        )
    } else {
        Check::bad(
            "stack.files_current",
            Tier::Stack,
            "Stack files match this manager",
            Severity::Warn,
            "compose.yaml / edge.conf were written by an older manager (or edited by hand). \
             Doctor can rewrite them from the built-in templates, keeping the current files \
             aside; your data volumes are untouched. Then `docker compose up -d` applies it.",
        )
        .fixable(Repair::Scaffold)
    });

    // A resting or locked engine site stops its app and db on purpose.
    let engine_state = if crate::engine::is_enabled(stack) {
        out.extend(check_engine(stack));
        ops::engine_state_of(stack)
    } else {
        None
    };
    let engine_state = engine_state.as_deref();

    out.push(check_container(
        stack,
        "db",
        "stack.db",
        "Database container healthy",
        engine_state,
    ));

    let app = check_container(
        stack,
        "app",
        "stack.app",
        "Appliance container running",
        engine_state,
    );
    let app_up = app.severity.is_ok();
    out.push(app);
    out.push(network_verdict(
        crate::boot::half_attached_now(stack),
        crate::boot::detached_now(stack),
    ));
    out.push(memory_verdict(
        crate::boot::out_of_memory_now(stack),
        crate::docker_runtime::memory_remedy_here,
    ));
    app_up
}

/// The verdict on a container that exists but isn't running. The engine's
/// Rest stops `app` and `db` on purpose (visitors see the snapshot), so a
/// resting site is fine; a locked one stays down until its owner unlocks it,
/// so it is said, not repaired. Anything else is a site that should be up.
fn stopped_container(
    id: &'static str,
    label: &'static str,
    status: &str,
    engine_state: Option<&str>,
) -> Check {
    match engine_state {
        Some("resting") => Check::ok(id, Tier::Stack, label)
            .detail("resting: the engine stopped it; visitors see the snapshot"),
        Some("locked") => Check::bad(
            id,
            Tier::Stack,
            label,
            Severity::Warn,
            "The site is locked down, so its containers stay stopped. Unlock it first \
             (System → Experimental features, or `atelier site unlock --experimental`).",
        )
        .detail(format!("state: {status}")),
        _ => Check::bad(
            id,
            Tier::Stack,
            label,
            Severity::Fail,
            "The container isn't running. Start it with `atelier app start`.",
        )
        .detail(format!("state: {status}"))
        .fixable(Repair::StartContainers),
    }
}

const NETWORK_LABEL: &str = "Containers attached to the site's network";

/// What the checkup says for a [`crate::boot::Detached`] container.
pub(crate) const NETWORK_LOST: &str = "Part of your site has lost its connection to the site's \
     network, so the site can't reach its database. Start your site again (or run \
     `atelier doctor --fix`): Atelier reconnects it. Your site's data is safe.";

/// Docker's half-attached network (review-tmp, 2026-11-14): a running container
/// the site's network lists has no address on it, or the reverse. Only
/// restarting Docker cleared it, so that is the repair ([`Repair::RestartDocker`],
/// asked first), in the same words a start that runs into it uses.
fn network_verdict(
    half_attached: Option<Vec<(String, String)>>,
    detached: Option<Vec<crate::boot::Detached>>,
) -> Check {
    // Lost its network entirely: reconnecting fixes it, no Docker restart.
    if let Some(lost) = detached.filter(|d| !d.is_empty()) {
        return Check::bad(
            "stack.network",
            Tier::Stack,
            NETWORK_LABEL,
            Severity::Fail,
            NETWORK_LOST,
        )
        .fixable(Repair::StartContainers)
        .detail(
            lost.iter()
                .map(|d| {
                    format!(
                        "{} ({}) has no connection to {}",
                        d.container, d.service, d.network
                    )
                })
                .collect::<Vec<_>>()
                .join("; "),
        );
    }
    match half_attached {
        None => Check::skipped(
            "stack.network",
            Tier::Stack,
            NETWORK_LABEL,
            "Docker didn't answer.",
        ),
        Some(found) if found.is_empty() => Check::ok("stack.network", Tier::Stack, NETWORK_LABEL),
        Some(found) => Check::bad(
            "stack.network",
            Tier::Stack,
            NETWORK_LABEL,
            Severity::Fail,
            crate::boot::NETWORK_STUCK,
        )
        .fixable(Repair::RestartDocker)
        .detail(
            found
                .iter()
                .map(|(network, container)| format!("{container} is half attached to {network}"))
                .collect::<Vec<_>>()
                .join("; "),
        ),
    }
}

/// The EXPERIMENTAL engine (DECISIONS 0483), only on a stack that opted in:
/// its two files are what this Manager writes for the stack's `.env`, and the
/// engine container runs exactly the image `.env` pins (m7-4): the released
/// image by digest (0487) or a developer build's image ID, compared by the
/// image ID the pin resolves to here. Neither is repaired by `--fix`: the
/// engine holds the Docker socket, so changing it takes `atelier engine
/// enable --experimental`, which rewrites both files, re-pins the image (the
/// one this Manager build carries, or a developer build's local
/// `atelier-engine:dev`) and recreates it.
fn check_engine(stack: &Stack) -> Vec<Check> {
    use crate::engine;
    const FILES: &str = "Engine files match this manager (EXPERIMENTAL)";
    const IMAGE: &str = "Engine runs its pinned image (EXPERIMENTAL)";
    let mut out = vec![if engine::files_current(stack) {
        Check::ok("stack.engine_files", Tier::Stack, FILES)
    } else {
        let why = match engine::trusted_proxies(stack) {
            Err(e) => format!("{e:#}"),
            Ok(_) => format!(
                "{} / {} / {} in .env differ from what this manager writes",
                engine::ENGINE_COMPOSE_FILE,
                engine::ENGINE_EDGE_FILE,
                engine::IMAGE_ENV
            ),
        };
        Check::bad(
            "stack.engine_files",
            Tier::Stack,
            FILES,
            Severity::Warn,
            "The engine's files were written by another manager, edited, or predate a change \
             to ATELIER_TRUSTED_PROXIES. Run `atelier engine enable --experimental` again: it \
             rewrites them and restarts the engine and edge.",
        )
        .detail(why)
    }];
    if let Some(c) = check_engine_port(stack) {
        out.push(c);
    }
    let Some(pin) = engine::pinned_image(stack) else {
        out.push(
            Check::bad(
                "stack.engine_image",
                Tier::Stack,
                IMAGE,
                Severity::Fail,
                "`.env` doesn't pin the engine image by its digest or ID. Run `atelier engine \
                 enable --experimental` again.",
            )
            .detail(format!(
                "{} is missing, a tag, or not {}@sha256:<64 hex> / sha256:<64 hex>",
                engine::IMAGE_ENV,
                engine::ENGINE_IMAGE_REPO
            )),
        );
        return out;
    };
    let mut ps = compose(stack);
    ps.args(["ps", "-aq", "engine"]);
    let running = probe(ps).ok().and_then(|o| {
        let id = o.trim().lines().next()?.to_string();
        let mut inspect = docker::docker();
        inspect.args(["inspect", "--format", "{{.Image}}", &id]);
        probe(inspect).ok().map(|i| i.trim().to_string())
    });
    // A container records the image ID it runs; a digest pin names the
    // image by its registry digest, so resolve it to the ID here.
    let want = if engine::is_image_id(&pin) {
        Some(pin.clone())
    } else {
        let mut inspect = docker::docker();
        inspect.args(["image", "inspect", "--format", "{{.Id}}", &pin]);
        probe(inspect).ok().map(|i| i.trim().to_string())
    };
    out.push(match running {
        Some(image) if Some(&image) == want.as_ref() => {
            Check::ok("stack.engine_image", Tier::Stack, IMAGE)
        }
        Some(image) => Check::bad(
            "stack.engine_image",
            Tier::Stack,
            IMAGE,
            Severity::Fail,
            "The engine container runs another image than the one `.env` pins. Someone \
             started it outside the Manager. Run `atelier engine enable --experimental` to \
             recreate it from the pin, or `atelier engine remove --experimental`.",
        )
        .detail(match &want {
            Some(id) if *id != pin => format!("running {image}, pinned {pin} ({id})"),
            Some(_) => format!("running {image}, pinned {pin}"),
            None => format!("running {image}, pinned {pin} (not on this computer)"),
        }),
        None => Check::bad(
            "stack.engine_image",
            Tier::Stack,
            IMAGE,
            Severity::Warn,
            "No engine container to compare. `docker compose up -d` starts it from the pin.",
        )
        .detail(format!("pinned {pin}")),
    });
    out
}

/// While `.env` trusts proxies, edge must be published on loopback only
/// (m7-10): every connection to its port arrives as the Docker gateway, so
/// one from outside could choose its own audited and rate-limited address.
/// Reads the running edge container's actual host bindings. `None` without a
/// proxy list (or an unreadable one: the files check reports that).
fn check_engine_port(stack: &Stack) -> Option<Check> {
    use crate::engine;
    if engine::trusted_proxies(stack).ok()?.is_empty() {
        return None;
    }
    let mut ps = compose(stack);
    ps.args(["ps", "-q", "edge"]);
    let ports = probe(ps).ok().and_then(|o| {
        let id = o.trim().lines().next()?.to_string();
        let mut inspect = docker::docker();
        inspect.args([
            "inspect",
            "--format",
            "{{json .NetworkSettings.Ports}}",
            &id,
        ]);
        probe(inspect).ok()
    });
    Some(engine_port_verdict(ports.as_deref()))
}

/// The `stack.engine_port` verdict from edge's `.NetworkSettings.Ports` JSON
/// (`None`: no running edge to read).
fn engine_port_verdict(ports_json: Option<&str>) -> Check {
    const ID: &str = "stack.engine_port";
    const LABEL: &str = "Site port on loopback only behind trusted proxies (EXPERIMENTAL)";
    let Some(json) = ports_json else {
        return Check::skipped(ID, Tier::Stack, LABEL, "edge isn't running");
    };
    match crate::engine::bindings_beyond_loopback(json) {
        Ok(beyond) if beyond.is_empty() => Check::ok(ID, Tier::Stack, LABEL),
        Ok(beyond) => Check::bad(
            ID,
            Tier::Stack,
            LABEL,
            Severity::Fail,
            "ATELIER_TRUSTED_PROXIES is set, so edge believes X-Forwarded-For from the Docker \
             gateway, but its port is published beyond loopback: any client reaching it \
             directly arrives as the gateway and can pick the address the engine audits and \
             rate-limits. Run `atelier engine enable --experimental` (it publishes edge on \
             127.0.0.1 only and recreates it), or empty ATELIER_TRUSTED_PROXIES and enable again.",
        )
        .detail(format!("edge publishes on {}", beyond.join(", "))),
        Err(e) => Check::bad(
            ID,
            Tier::Stack,
            LABEL,
            Severity::Warn,
            "Doctor couldn't read edge's port bindings; check `docker inspect` of the edge \
             container by hand.",
        )
        .detail(format!("{e:#}")),
    }
}

const BACKUPS_LABEL: &str = "Backups folder is writable";

/// Whether a backup could be saved now ([`ops::backups_writable`]): found
/// here rather than by a backup, or the backup an update or restore takes
/// first, failing after its dump. A warning: the site runs either way.
fn backups_verdict(writable: Result<(), ops::BackupsNotWritable>) -> Check {
    match writable {
        Ok(()) => Check::ok("stack.backups", Tier::Stack, BACKUPS_LABEL),
        Err(e) => Check::bad(
            "stack.backups",
            Tier::Stack,
            BACKUPS_LABEL,
            Severity::Warn,
            e.to_string(),
        )
        .detail(e.dir.display().to_string()),
    }
}

/// The container `compose ps -a -q <service>` lists, if any: one id per line,
/// nothing at all when the service has no container (running or stopped).
fn first_container(ps_out: &str) -> Option<String> {
    ps_out
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(str::to_string)
}

/// Inspect one compose service: is its container up, and (if it declares a
/// healthcheck) healthy? A container stuck in a restart loop reports "running"
/// on any single glance, so the restart count is read too — that's the state
/// that otherwise looks fine and never serves.
fn check_container(
    stack: &Stack,
    service: &str,
    id: &'static str,
    label: &'static str,
    engine_state: Option<&str>,
) -> Check {
    // `-a`: a stopped container is there too. Without it a stopped site read
    // as "no container" and was told its container isn't there (zoo, 0.17).
    let mut ps = compose(stack);
    ps.args(["ps", "-a", "-q", service]);
    let container = match probe(ps) {
        Ok(out) => match first_container(&out) {
            Some(cid) => cid,
            None => {
                return Check::bad(
                    id,
                    Tier::Stack,
                    label,
                    Severity::Fail,
                    "The container isn't there. Start the appliance with `atelier app start`.",
                )
                .detail(format!("no `{service}` container"))
                .fixable(Repair::StartContainers)
            }
        },
        Err(e) => {
            return Check::bad(
                id,
                Tier::Stack,
                label,
                Severity::Fail,
                "Couldn't ask Docker about the appliance's containers.",
            )
            .detail(first_line(&e))
        }
    };

    let mut inspect = docker::docker();
    inspect.args([
        "inspect",
        &container,
        "--format",
        "{{.State.Status}}|{{.RestartCount}}|{{if .State.Health}}{{.State.Health.Status}}{{end}}",
    ]);
    let raw = match probe(inspect) {
        Ok(out) => out,
        Err(e) => {
            return Check::bad(
                id,
                Tier::Stack,
                label,
                Severity::Fail,
                "Couldn't inspect the container.",
            )
            .detail(first_line(&e))
        }
    };
    let state = ContainerState::parse(&raw);

    if !state.running {
        return stopped_container(id, label, &state.status, engine_state);
    }
    // A handful of restarts is a crash loop, not a hiccup: compose's
    // `restart: unless-stopped` means it will keep going forever.
    if state.restarts >= RESTART_LOOP_THRESHOLD {
        return Check::bad(
            id,
            Tier::Stack,
            label,
            Severity::Fail,
            "The container keeps restarting — it's crashing on boot. Read the reason with \
             `atelier app logs app`, then restore a backup if the site itself is damaged.",
        )
        .detail(format!("{} restarts", state.restarts));
    }
    if state.health.as_deref() == Some("unhealthy") {
        return Check::bad(
            id,
            Tier::Stack,
            label,
            Severity::Fail,
            "Docker reports the container as unhealthy — the site inside it failed its health \
             check. The site checks below say why.",
        )
        .detail("health: unhealthy");
    }
    let mut check = Check::ok(id, Tier::Stack, label);
    if let Some(h) = state.health {
        check = check.detail(format!("health: {h}"));
    }
    check
}

/// Enough consecutive restarts to call it a loop rather than one bad boot.
const RESTART_LOOP_THRESHOLD: u32 = 3;

#[derive(Debug, PartialEq)]
struct ContainerState {
    status: String,
    running: bool,
    restarts: u32,
    /// `None` when the image declares no healthcheck (the `db` image doesn't
    /// always), which is not the same as unhealthy.
    health: Option<String>,
}

impl ContainerState {
    fn parse(raw: &str) -> Self {
        let mut parts = raw.trim().split('|');
        let status = parts.next().unwrap_or_default().trim().to_string();
        let restarts = parts.next().unwrap_or_default().trim().parse().unwrap_or(0);
        let health = parts
            .next()
            .map(str::trim)
            .filter(|h| !h.is_empty())
            .map(str::to_string);
        ContainerState {
            running: status == "running",
            status,
            restarts,
            health,
        }
    }
}

// --- tier 3: the site --------------------------------------------------------

/// Where the appliance image puts its self-heal script (`Dockerfile` COPYs both
/// into `/usr/local/bin`).
const CONVERGE: &str = "/usr/local/bin/converge.sh";
const HEALTHCHECK: &str = "/usr/local/bin/healthcheck.sh";

/// The re-converge repair's `compose` arguments. Its output also goes into the
/// app's own log (PID 1's stdout, what `docker logs` reads), so the log the
/// next Start reads ends on this run's `converge OK` rather than on the FATAL
/// of the boot it repaired ([`crate::boot`] reads failures after the last
/// success). `pipefail` keeps converge's own exit code; a log that can't be
/// written to only loses the copy.
fn converge_args() -> Vec<String> {
    let mut args: Vec<String> = ["exec", "-T", "app", "bash", "-c"]
        .iter()
        .map(|a| (*a).to_string())
        .collect();
    args.push(mirrored(CONVERGE));
    args
}

/// The shell line that runs `script` with its output mirrored into PID 1's
/// stdout ([`converge_args`]).
fn mirrored(script: &str) -> String {
    format!(
        "set -o pipefail; log=/proc/1/fd/1; [ -w \"$log\" ] || log=/dev/null; \
         {script} 2>&1 | tee -a \"$log\""
    )
}

fn check_site(stack: &Stack, app_up: bool, out: &mut Vec<Check>) {
    const SKIP: &str = "The appliance isn't running, so Drupal can't be asked.";

    if !app_up {
        for (id, label) in [
            ("site.bootstrap", "Drupal boots"),
            ("site.updates", "Database updates applied"),
            ("site.health", "Site health check"),
            ("site.files", "Uploaded files writable"),
            ("site.ai", "AI model connected"),
        ] {
            out.push(Check::skipped(id, Tier::Site, label, SKIP));
        }
        return;
    }

    // Bootstrap is the floor: everything below it talks to Drupal.
    let boots = drush(stack, &["status", "--field=bootstrap"])
        .map(|s| s.to_lowercase().contains("successful"))
        .unwrap_or(false);
    out.push(if boots {
        Check::ok("site.bootstrap", Tier::Site, "Drupal boots")
    } else {
        // A stale compiled container (a module that moved on disk between
        // releases) is the classic cause, and cache:rebuild is exactly its cure —
        // which is why the reflex is worth having as a real repair.
        Check::bad(
            "site.bootstrap",
            Tier::Site,
            "Drupal boots",
            Severity::Fail,
            "Drupal won't bootstrap. Doctor will rebuild its caches and, if that isn't enough, \
             re-run the appliance's self-heal.",
        )
        .fixable(Repair::CacheRebuild)
    });

    if !boots {
        // Everything below needs a bootstrapped Drupal — except the ownership
        // check, which is a plain `stat` and is often the actual cause.
        out.push(check_files(stack));
        for (id, label) in [
            ("site.updates", "Database updates applied"),
            ("site.health", "Site health check"),
            ("site.ai", "AI model connected"),
        ] {
            out.push(Check::skipped(
                id,
                Tier::Site,
                label,
                "Drupal doesn't boot.",
            ));
        }
        // Bootstrap failure that a cache rebuild may not cure — offer the hammer.
        out.push(
            Check::bad(
                "site.converge",
                Tier::Site,
                "Site converged cleanly",
                Severity::Fail,
                "The site is in a state a cache rebuild may not fix. Doctor can re-run the \
                 appliance's self-heal, which snapshots the database first and rolls back if the \
                 repair makes things worse.",
            )
            .fixable(Repair::Converge),
        );
        return;
    }

    // Pending updates mean an upgrade stopped halfway — the site runs on new
    // code against an old schema, which fails in ways that look unrelated.
    out.push(
        match drush(stack, &["updatedb:status", "--format=string"]) {
            Ok(s) if s.trim().is_empty() => {
                Check::ok("site.updates", Tier::Site, "Database updates applied")
            }
            Ok(s) => Check::bad(
                "site.updates",
                Tier::Site,
                "Database updates applied",
                Severity::Fail,
                "Database updates are pending — an upgrade didn't finish. Doctor will run them.",
            )
            .detail(first_line(&s))
            .fixable(Repair::RunUpdates),
            Err(e) => Check::bad(
                "site.updates",
                Tier::Site,
                "Database updates applied",
                Severity::Warn,
                "Couldn't read the update status.",
            )
            .detail(first_line(&e)),
        },
    );

    out.push(check_files(stack));

    // The image's own health gate — the same one converge runs and compose polls.
    // Reusing it means doctor and the container can never disagree about whether
    // the site is well.
    let mut hc = compose(stack);
    hc.args(["exec", "-T", "app", HEALTHCHECK]);
    // Unbounded like `drush`: it bootstraps Drupal, and a slow-but-healthy site
    // timing out here would be "repaired" with a converge it never needed.
    // Its stderr is read on a pass too: a front page that isn't published passes
    // with a warning (cms 0.38.1, DECISIONS 0562), which is the owner's to fix.
    let health = hc
        .output()
        .map_err(|e| format!("couldn't run docker: {e}"))
        .and_then(|out| {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            if out.status.success() {
                Ok(stderr)
            } else if stderr.is_empty() {
                Err(format!("docker exited with {}", out.status))
            } else {
                Err(stderr)
            }
        });
    if let Some(warning) = health
        .as_deref()
        .ok()
        .and_then(crate::last_ready::front_page_warning)
    {
        out.push(Check::bad(
            "site.front_page",
            Tier::Site,
            "Front page visible to visitors",
            Severity::Warn,
            warning,
        ));
    }
    out.push(match health {
        Ok(_) => Check::ok("site.health", Tier::Site, "Site health check"),
        Err(e) => Check::bad(
            "site.health",
            Tier::Site,
            "Site health check",
            Severity::Fail,
            "The site's own health check failed. Doctor will rebuild caches and re-run the \
             appliance's self-heal (which snapshots first and rolls back on failure).",
        )
        .detail(health_detail(&e))
        .fixable(Repair::Converge),
    });

    out.push(check_ai(stack));
}

/// Ownership of the uploaded-files tree. converge and restore both write it as
/// root; if the `www-data` re-assert is ever missed, uploads and image
/// derivatives silently stop working while everything else looks fine.
fn check_files(stack: &Stack) -> Check {
    const ID: &str = "site.files";
    const LABEL: &str = "Uploaded files writable";

    let mut c = compose(stack);
    c.args(["exec", "-T", "app", "stat", "-c", "%U", FILES_DIR]);
    match probe(c) {
        Ok(owner) if owner.trim() == "www-data" => Check::ok(ID, Tier::Site, LABEL),
        Ok(owner) => Check::bad(
            ID,
            Tier::Site,
            LABEL,
            Severity::Fail,
            "The uploaded-files directory isn't owned by the web server, so uploads and image \
             derivatives will fail. Doctor will repair the ownership.",
        )
        .detail(format!("owned by {}", owner.trim()))
        .fixable(Repair::FixFilePermissions),
        Err(e) => Check::bad(
            ID,
            Tier::Site,
            LABEL,
            Severity::Warn,
            "Couldn't read the files directory.",
        )
        .detail(first_line(&e)),
    }
}

/// Is a model actually bound? This is a warning, never a failure: a freshly
/// installed appliance is *supposed* to boot with no provider connected, and the
/// remedy is onboarding, not a repair.
///
/// Asks the role layer (`aincient:model-list`), which is the only authority on
/// this since `drupal/ai` was uninstalled.
fn check_ai(stack: &Stack) -> Check {
    const ID: &str = "site.ai";
    const LABEL: &str = "AI model connected";

    match ops::model_list(stack) {
        Ok(roles) => {
            let bound = roles
                .iter()
                .any(|r| r.is_default() && !r.provider.is_empty() && !r.model.is_empty());
            if bound {
                let d = roles
                    .iter()
                    .find(|r| r.is_default())
                    .map(|r| format!("{}:{}", r.provider, r.model))
                    .unwrap_or_default();
                Check::ok(ID, Tier::Site, LABEL).detail(d)
            } else {
                Check::bad(
                    ID,
                    Tier::Site,
                    LABEL,
                    Severity::Warn,
                    "No AI model is bound yet — chat won't work until you connect a provider. \
                     Open the console and finish the first-run wizard, or use `atelier ai model set`.",
                )
            }
        }
        Err(e) => Check::bad(
            ID,
            Tier::Site,
            LABEL,
            Severity::Warn,
            "Couldn't read the model roles.",
        )
        .detail(first_line(&format!("{e:#}"))),
    }
}

// --- helpers -----------------------------------------------------------------

/// Run drush inside the `app` container, returning stdout or the failure reason.
///
/// No deadline: the same helper runs the repairs (`cache:rebuild`, `updatedb -y`),
/// which take as long as they take, and its read-only checks bootstrap Drupal,
/// where a slow-but-healthy site timing out would be misdiagnosed as broken.
fn drush(stack: &Stack, args: &[&str]) -> Result<String, String> {
    let mut c = compose(stack);
    c.args(["exec", "-T", "app"]).args(DRUSH).args(args);
    docker::probe_unbounded(c)
}

fn flag(
    id: &'static str,
    tier: Tier,
    label: &'static str,
    ok: bool,
    severity: Severity,
    remedy: &'static str,
) -> Check {
    if ok {
        Check::ok(id, tier, label)
    } else {
        Check::bad(id, tier, label, severity, remedy)
    }
}

/// Docker answering. Installed but not answering is fixable: a restart starts
/// a stopped runtime and unsticks a wedged one.
fn docker_running_verdict(installed: bool, running: bool) -> Check {
    let check = flag(
        "docker.running",
        Tier::Host,
        "Docker running",
        running,
        Severity::Fail,
        "Start Docker, or restart it if it is already open (`atelier docker restart`), then run \
         doctor again.",
    );
    if installed && !running {
        check.fixable(Repair::RestartDocker)
    } else {
        check
    }
}

/// `Some(s)` unless it's blank — so a tool that answered with nothing reads as
/// "no version", not as an empty label.
fn non_empty(s: &str) -> Option<String> {
    (!s.is_empty()).then(|| s.to_string())
}

fn first_line(s: &str) -> String {
    s.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .to_string()
}

/// healthcheck.sh prefixes its verdict (`[health] FAIL: …`); surface that line
/// rather than the first line of whatever noise preceded it.
fn health_detail(stderr: &str) -> String {
    stderr
        .lines()
        .map(str::trim)
        .find(|l| l.contains("FAIL:"))
        .map(|l| l.replace("[health] FAIL: ", ""))
        .unwrap_or_else(|| first_line(stderr))
}

#[cfg(test)]
mod tests {

    #[test]
    fn dockers_memory_is_checked_against_the_floor_with_the_runtimes_words() {
        use crate::docker_runtime::HostOs;
        // OrbStack on the owner's Mac, 2026-11-14.
        let ok = super::docker_memory_verdict(Some("10490122240|2|OrbStack|orbstack"), HostOs::Mac);
        assert_eq!(ok.severity, Severity::Ok);
        assert_eq!(ok.detail.as_deref(), Some("9.8 GiB"));
        // Colima's default VM: 2 GiB.
        let colima =
            super::docker_memory_verdict(Some("2063835136|2|Ubuntu 24.04 LTS|colima"), HostOs::Mac);
        assert_eq!(colima.severity, Severity::Warn);
        let remedy = colima.remedy.unwrap();
        assert!(
            remedy.contains("`colima stop`, then `colima start --memory 4`"),
            "{remedy}"
        );
        let desktop = super::docker_memory_verdict(
            Some("3000000000|2|Docker Desktop|docker-desktop"),
            HostOs::Mac,
        );
        assert!(desktop
            .remedy
            .unwrap()
            .contains("Settings → VM resources → Advanced → Memory limit"));
        let linux =
            super::docker_memory_verdict(Some("2000000000|1|Ubuntu 24.04 LTS|box"), HostOs::Linux);
        assert!(linux.remedy.unwrap().contains("this computer"));
        assert!(linux.detail.unwrap().contains("cgroup v1"));
        for bad in [None, Some(""), Some("x|2|OrbStack|orbstack")] {
            assert_eq!(
                super::docker_memory_verdict(bad, HostOs::Mac).severity,
                Severity::Skipped
            );
        }
    }

    #[test]
    fn a_service_stopped_for_lack_of_memory_is_reported() {
        use std::collections::BTreeSet;
        let remedy = || "Give Docker more memory in OrbStack's settings".to_string();
        assert_eq!(
            super::memory_verdict(Some(BTreeSet::new()), remedy).severity,
            Severity::Ok
        );
        assert_eq!(
            super::memory_verdict(None, remedy).severity,
            Severity::Skipped
        );
        let hit = super::memory_verdict(
            Some(BTreeSet::from(["db".to_string(), "app".to_string()])),
            remedy,
        );
        assert_eq!(hit.severity, Severity::Warn);
        assert_eq!(
            hit.detail.as_deref(),
            Some("out of memory: the app, the database")
        );
        assert_eq!(
            hit.remedy.as_deref(),
            Some(
                "Docker stopped part of your site because it ran out of memory. Give Docker more \
                  memory in OrbStack's settings, or stop other sites."
            )
        );
    }
    use super::*;

    #[test]
    fn the_reconverge_repair_keeps_converge_s_exit_code_and_output() {
        // A stand-in for converge.sh that fails the way it does (`die`).
        let dir = std::env::temp_dir().join(format!("atelier-mirror-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("converge.sh");
        std::fs::write(
            &script,
            "#!/usr/bin/env bash\nprintf '[converge] database is reachable\\n'\n\
             printf '[converge] FATAL: post-install health check failed\\n' >&2\nexit 1\n",
        )
        .unwrap();
        let out = std::process::Command::new("bash")
            .args(["-c", &mirrored(&format!("bash {}", script.display()))])
            .output()
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!out.status.success(), "converge's failure is the repair's");
        let said = String::from_utf8_lossy(&out.stdout);
        assert!(said.contains("[converge] database is reachable"), "{said}");
        assert!(
            said.contains("[converge] FATAL: post-install"),
            "stderr relayed too: {said}"
        );
        let args = converge_args();
        assert_eq!(&args[..5], ["exec", "-T", "app", "bash", "-c"]);
        assert!(args[5].contains("/usr/local/bin/converge.sh 2>&1 | tee -a"));
    }

    #[test]
    fn docker_not_answering_is_fixed_by_a_restart_only_when_installed() {
        let c = docker_running_verdict(true, false);
        assert_eq!(c.severity, Severity::Fail);
        assert_eq!(c.fix, Some(Repair::RestartDocker));
        assert!(c.remedy.unwrap().contains("`atelier docker restart`"));
        assert_eq!(docker_running_verdict(false, false).fix, None);
        assert_eq!(docker_running_verdict(true, true).severity, Severity::Ok);
        assert_eq!(docker_running_verdict(true, true).fix, None);
    }

    /// A reporter that answers the restart question and records it.
    struct Declines(Vec<String>);
    impl Reporter for Declines {
        fn confirm_docker_restart(&mut self, runtime: &str, detail: &str) -> bool {
            self.0.push(format!("{runtime}: {detail}"));
            false
        }
    }

    #[test]
    fn the_restart_repair_is_never_run_without_a_yes() {
        // Silent (and any reporter that can't ask, e.g. a remote doctor) says no.
        assert!(!crate::ops::Silent.confirm_docker_restart("OrbStack", "x"));
        let mut r = Declines(Vec::new());
        assert!(!r.confirm_docker_restart("OrbStack", "This stops everything…"));
        assert_eq!(r.0, ["OrbStack: This stops everything…"]);
    }

    #[test]
    fn a_container_that_lost_its_network_is_fixed_by_starting_not_by_restarting_docker() {
        let lost = crate::boot::Detached {
            network: "atelier-review-tmp_default".into(),
            container: "atelier-review-tmp-db-1".into(),
            service: "db".into(),
            running: true,
        };
        // Takes precedence over a half-attached reading of the same site.
        let c = network_verdict(Some(vec![("n".into(), "c".into())]), Some(vec![lost]));
        assert_eq!(c.severity, Severity::Fail);
        assert_eq!(c.fix, Some(Repair::StartContainers));
        assert_eq!(c.remedy.as_deref(), Some(NETWORK_LOST));
        assert!(!NETWORK_LOST.contains("Restart Docker"));
        assert_eq!(
            c.detail.as_deref(),
            Some("atelier-review-tmp-db-1 (db) has no connection to atelier-review-tmp_default")
        );
    }

    #[test]
    fn a_half_attached_network_fails_the_checkup_with_the_restart_docker_remedy() {
        let c = network_verdict(
            Some(vec![(
                "atelier-review-tmp_default".into(),
                "atelier-review-tmp-db-1".into(),
            )]),
            Some(Vec::new()),
        );
        assert_eq!(c.severity, Severity::Fail);
        assert_eq!(
            c.fix,
            Some(Repair::RestartDocker),
            "repaired by a restart, asked first"
        );
        assert_eq!(c.remedy.as_deref(), Some(crate::boot::NETWORK_STUCK));
        assert_eq!(
            c.detail.as_deref(),
            Some("atelier-review-tmp-db-1 is half attached to atelier-review-tmp_default")
        );
        assert_eq!(
            network_verdict(Some(Vec::new()), Some(Vec::new())).severity,
            Severity::Ok
        );
        assert_eq!(network_verdict(None, None).severity, Severity::Skipped);
    }

    #[test]
    fn default_db_password_warns_without_a_fix() {
        for pw in [None, Some(""), Some("aincient")] {
            let c = db_password_verdict(pw);
            assert_eq!(c.severity, Severity::Warn, "{pw:?}");
            assert!(c.fix.is_none(), "{pw:?}");
            assert_eq!(
                c.detail.as_deref(),
                Some("This site's database uses the shared default password.")
            );
            let remedy = c.remedy.unwrap();
            assert!(remedy.contains("a future update will rotate it"));
            assert!(remedy.contains(crate::stack::DB_PASSWORD_RECOVERY_URL));
        }
    }

    #[test]
    fn random_db_password_is_ok() {
        let c = db_password_verdict(Some("3f9a1c0b7d2e4a68b5c1d0e9f8a7b6c5d4e3f2a1b0c9d8e7"));
        assert_eq!(c.severity, Severity::Ok);
        assert!(c.fix.is_none() && c.remedy.is_none());
    }

    #[test]
    fn default_db_password_warning_keeps_doctor_healthy_and_unfixed() {
        let report = Report {
            checks: vec![db_password_verdict(None)],
            actions: vec![],
        };
        assert!(report.healthy());
        assert_eq!(report.count(Severity::Warn), 1);
        assert!(report.checks.iter().all(|c| c.fix.is_none()));
    }

    #[test]
    fn port_check_free_or_held_by_this_site_is_ok() {
        let c = port_verdict(41222, true, false, None, Some("blog"));
        assert_eq!(c.severity, Severity::Ok);
        assert_eq!(c.detail.as_deref(), Some("port 41222"));

        let c = port_verdict(41222, false, true, None, Some("blog"));
        assert_eq!(c.severity, Severity::Ok);
        assert!(c.detail.unwrap().contains("held by Atelier"));
    }

    #[test]
    fn port_check_fails_when_something_else_holds_the_port() {
        let c = port_verdict(41222, false, false, None, Some("blog"));
        assert_eq!(c.severity, Severity::Fail);
        assert!(c
            .detail
            .unwrap()
            .contains("port 41222 is in use by something that isn't Atelier"));
        assert!(c
            .remedy
            .unwrap()
            .contains("atelier --site blog app install --port"));

        // Unregistered stack: no --site in the remedy. Another site holding it
        // is named.
        let c = port_verdict(41221, false, false, Some("shop"), None);
        assert_eq!(c.severity, Severity::Fail);
        assert!(c.detail.unwrap().contains("site `shop`"));
        let remedy = c.remedy.unwrap();
        assert!(
            remedy.contains("`atelier app install --port <PORT>`"),
            "{remedy}"
        );
    }

    #[test]
    fn port_check_warns_when_another_site_shares_the_port() {
        for (free, ours) in [(true, false), (false, true)] {
            let c = port_verdict(41222, free, ours, Some("shop"), Some("blog"));
            assert_eq!(c.severity, Severity::Warn, "free={free} ours={ours}");
            assert!(c.remedy.unwrap().contains("Site `shop`"));
        }
    }

    #[test]
    fn engine_port_check_fails_on_a_binding_beyond_loopback() {
        let c = engine_port_verdict(Some(
            r#"{"80/tcp":[{"HostIp":"0.0.0.0","HostPort":"41221"},{"HostIp":"::","HostPort":"41221"}]}"#,
        ));
        assert_eq!(c.severity, Severity::Fail);
        assert_eq!(
            c.detail.as_deref(),
            Some("edge publishes on 0.0.0.0:41221, :::41221")
        );
        assert!(c.remedy.unwrap().contains("engine enable"));
        let c = engine_port_verdict(Some(
            "{\"80/tcp\":[{\"HostIp\":\"127.0.0.1\",\"HostPort\":\"41221\"}]}\n",
        ));
        assert_eq!(c.severity, Severity::Ok);
        assert_eq!(engine_port_verdict(None).severity, Severity::Skipped);
        assert_eq!(
            engine_port_verdict(Some("garbage")).severity,
            Severity::Warn
        );
    }

    #[test]
    fn compose_port_output_parses() {
        assert_eq!(parse_published_port("0.0.0.0:41221\n"), Some(41221));
        assert_eq!(
            parse_published_port("0.0.0.0:41222\n[::]:41222\n"),
            Some(41222)
        );
        assert_eq!(parse_published_port(""), None);
        assert_eq!(parse_published_port("no port 80/tcp"), None);
    }

    #[test]
    fn container_state_reads_status_restarts_and_health() {
        let s = ContainerState::parse("running|0|healthy");
        assert!(s.running);
        assert_eq!(s.restarts, 0);
        assert_eq!(s.health.as_deref(), Some("healthy"));
    }

    #[test]
    fn a_container_without_a_healthcheck_is_not_unhealthy() {
        // The trailing field is empty when the image declares no healthcheck —
        // that must read as "no opinion", not as a failure.
        let s = ContainerState::parse("running|0|");
        assert!(s.running);
        assert_eq!(s.health, None);
    }

    #[test]
    fn a_restart_loop_is_visible_even_though_the_status_says_running() {
        let s = ContainerState::parse("running|17|");
        assert!(
            s.running,
            "a crash loop still reports running at any single glance"
        );
        assert!(s.restarts >= RESTART_LOOP_THRESHOLD);
    }

    #[test]
    fn an_unwritable_backups_folder_warns_with_the_way_forward() {
        assert_eq!(backups_verdict(Ok(())).severity, Severity::Ok);
        let c = backups_verdict(Err(ops::BackupsNotWritable {
            dir: "/sites/x/backups".into(),
        }));
        assert_eq!(c.severity, Severity::Warn);
        assert_eq!(
            c.remedy.as_deref(),
            Some(
                "Atelier can't save backups in /sites/x/backups: it isn't writable. Fix the \
                 folder's permissions (or free it up), then try again."
            )
        );
        assert_eq!(c.fix, None);
    }

    #[test]
    fn a_stopped_container_is_found_and_only_no_container_reads_as_missing() {
        // `compose ps -a -q app`, verbatim: a stopped site lists its exited
        // container (the zoo's stopped site read "isn't there" without `-a`);
        // a service with no container prints nothing at all.
        let stopped = "3f0c1a9e2b7d4c58a6e1f0b2c3d4e5f60718293a4b5c6d7e8f9a0b1c2d3e4f5a\n";
        assert_eq!(
            first_container(stopped).as_deref(),
            Some("3f0c1a9e2b7d4c58a6e1f0b2c3d4e5f60718293a4b5c6d7e8f9a0b1c2d3e4f5a")
        );
        assert_eq!(first_container(""), None);
        assert_eq!(first_container("\n"), None);
        // A stopped one is then inspected and told to start, not "isn't there".
        let c = stopped_container("stack.app", "Appliance container running", "exited", None);
        assert!(
            c.remedy
                .as_deref()
                .is_some_and(|r| r.contains("isn't running")),
            "{c:?}"
        );
        assert_eq!(c.fix, Some(Repair::StartContainers));
    }

    #[test]
    fn exited_containers_are_not_running() {
        let s = ContainerState::parse("exited|1|");
        assert!(!s.running);
        assert_eq!(s.status, "exited");
    }

    // Version fixtures below are verbatim output of the real commands.

    #[test]
    fn docker_cli_version_drops_the_build_suffix() {
        assert_eq!(
            parse_docker_cli_version("Docker version 27.3.1, build ce12230").as_deref(),
            Some("27.3.1")
        );
        // OrbStack and Desktop both add their own build metadata; same shape.
        assert_eq!(
            parse_docker_cli_version("Docker version 28.0.4, build b8034c0").as_deref(),
            Some("28.0.4")
        );
    }

    #[test]
    fn docker_cli_version_tolerates_unexpected_output() {
        assert_eq!(parse_docker_cli_version(""), None);
        assert_eq!(parse_docker_cli_version("command not found"), None);
        // "version" present but nothing after it.
        assert_eq!(parse_docker_cli_version("Docker version"), None);
    }

    #[test]
    fn buildx_version_is_the_v_token_not_the_second_word() {
        // The line leads with a package path, so a naive "second word" read
        // would return the path.
        assert_eq!(
            parse_buildx_version("github.com/docker/buildx v0.17.1 88d9f2a").as_deref(),
            Some("0.17.1")
        );
    }

    #[test]
    fn buildx_version_tolerates_unexpected_output() {
        assert_eq!(parse_buildx_version(""), None);
        assert_eq!(
            parse_buildx_version("docker: unknown command: docker buildx"),
            None
        );
    }

    #[test]
    fn a_version_only_ever_decorates_a_check() {
        // It must never turn a pass into a failure or vice versa.
        let passing = Check::ok("docker.installed", Tier::Host, "Docker installed");
        let decorated = with_version(passing, Some("27.3.1".into()));
        assert_eq!(decorated.severity, Severity::Ok);
        assert_eq!(decorated.detail.as_deref(), Some("27.3.1"));

        let failing = Check::bad("x", Tier::Host, "x", Severity::Fail, "install it");
        let undecorated = with_version(failing, None);
        assert_eq!(undecorated.severity, Severity::Fail);
        assert!(undecorated.detail.is_none(), "no version, no detail");
    }

    #[test]
    fn disk_space_warns_below_five_and_fails_below_two() {
        use crate::disk::{Free, Place, BLOCK_BELOW, WARN_BELOW};
        let free = |bytes| {
            Some(Free {
                place: Place::Docker,
                bytes,
            })
        };
        let unknown = || "unknown".to_string();
        let ok = disk_verdict("host.docker_disk", "x", free(WARN_BELOW), unknown);
        assert_eq!(ok.severity, Severity::Ok);
        assert_eq!(ok.detail.as_deref(), Some("5.0 GB free"));
        let low = disk_verdict("host.docker_disk", "x", free(WARN_BELOW - 1), unknown);
        assert_eq!(low.severity, Severity::Warn);
        assert!(low.remedy.unwrap().contains("below 2.0 GB it is refused"));
        let too_low = disk_verdict("host.docker_disk", "x", free(BLOCK_BELOW - 1), unknown);
        assert_eq!(too_low.severity, Severity::Fail);
        let remedy = too_low.remedy.unwrap();
        assert!(
            remedy.contains("updates are refused below 2.0 GB")
                && remedy.contains("Free up space (System → Disk space"),
            "{remedy}"
        );
        let skipped = disk_verdict("host.docker_disk", "x", None, unknown);
        assert_eq!(skipped.severity, Severity::Skipped);
        assert_eq!(skipped.detail.as_deref(), Some("unknown"));
    }

    #[test]
    fn health_detail_prefers_the_scripts_own_verdict() {
        let stderr = "[converge] something\n[health] FAIL: module not enabled: aincient_core\n";
        assert_eq!(health_detail(stderr), "module not enabled: aincient_core");
    }

    #[test]
    fn health_detail_falls_back_to_the_first_real_line() {
        assert_eq!(health_detail("\n\nsomething broke\n"), "something broke");
    }

    #[test]
    fn repairs_are_offered_in_ladder_order_and_deduplicated() {
        // Two different checks asking for a cache rebuild must not run it twice,
        // and the cheap repair must come before the hammer.
        let report = Report {
            checks: vec![
                Check::bad("a", Tier::Site, "a", Severity::Fail, "x").fixable(Repair::Converge),
                Check::bad("b", Tier::Site, "b", Severity::Fail, "x").fixable(Repair::CacheRebuild),
                Check::bad("c", Tier::Site, "c", Severity::Fail, "x").fixable(Repair::CacheRebuild),
                Check::bad("d", Tier::Stack, "d", Severity::Fail, "x")
                    .fixable(Repair::StartContainers),
            ],
            actions: Vec::new(),
        };
        assert_eq!(
            report.available_repairs(),
            vec![
                Repair::StartContainers,
                Repair::CacheRebuild,
                Repair::Converge
            ]
        );
    }

    #[test]
    fn passing_and_skipped_checks_never_trigger_a_repair() {
        // A skipped check carries a fix hint (so the UI can show it), but doctor
        // must not act on a verdict it never actually reached.
        let report = Report {
            checks: vec![
                Check::ok("a", Tier::Site, "a").fixable(Repair::CacheRebuild),
                Check::skipped("b", Tier::Site, "b", "not run").fixable(Repair::Scaffold),
            ],
            actions: Vec::new(),
        };
        assert!(report.available_repairs().is_empty());
    }

    #[test]
    fn warnings_do_not_make_a_report_unhealthy() {
        let report = Report {
            checks: vec![
                Check::ok("a", Tier::Host, "a"),
                Check::bad("b", Tier::Site, "b", Severity::Warn, "advice"),
                Check::skipped("c", Tier::Site, "c", "not run"),
            ],
            actions: Vec::new(),
        };
        assert!(report.healthy(), "an advisory is not a failure");
        assert_eq!(report.count(Severity::Warn), 1);
        assert_eq!(report.count(Severity::Skipped), 1);
    }

    #[test]
    fn a_single_failure_makes_the_report_unhealthy() {
        let report = Report {
            checks: vec![
                Check::ok("a", Tier::Host, "a"),
                Check::bad("b", Tier::Site, "b", Severity::Fail, "fix it"),
            ],
            actions: Vec::new(),
        };
        assert!(!report.healthy());
    }

    #[test]
    fn every_non_ok_check_carries_a_remedy() {
        // The contract that makes a pasted report actionable: no verdict is ever
        // "it's broken" with nothing to do about it.
        let bad = Check::bad("x", Tier::Site, "x", Severity::Fail, "do the thing");
        assert!(bad.remedy.is_some());
    }

    #[test]
    fn a_resting_site_is_fine_and_a_locked_one_is_not_started() {
        // `docker inspect --format {{.State.Status}}` of a rested app container.
        let resting = stopped_container(
            "stack.app",
            "Appliance container running",
            "exited",
            Some("resting"),
        );
        assert_eq!(resting.severity, Severity::Ok);
        assert!(resting.fix.is_none());

        let locked = stopped_container(
            "stack.app",
            "Appliance container running",
            "exited",
            Some("locked"),
        );
        assert_eq!(locked.severity, Severity::Warn);
        assert!(locked.fix.is_none(), "doctor must not start a locked site");

        for state in [None, Some("awake"), Some("stopped")] {
            let down =
                stopped_container("stack.app", "Appliance container running", "exited", state);
            assert_eq!(down.severity, Severity::Fail);
            assert_eq!(down.fix, Some(Repair::StartContainers));
        }
    }
}
