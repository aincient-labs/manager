//! Scenario 33 — the database stopped while the app runs (First Contact,
//! 2026-12-28): Docker restarted, `app` came back by its restart policy and
//! `db`, which had none in a compose.yaml from before 0.17.0, did not. The app
//! booted without its database, yet it is "running", so the update went ahead:
//! it downloaded, then failed its backup on pg_dump's "could not translate
//! host name". It must refuse before the download and point at Start; Start
//! must bring the database back and boot the app again.
//!
//! 33b: the same on the compose.yaml shipped before 0.10.0 (no `edge`), which
//! no refresh knew. Start gives its `db` the restart policy, and nothing else
//! in the file changes. 33c: an old `db` container the owner no longer uses.

use std::time::{Duration, Instant};

use aincient_core::doctor::{self, Repair};
use aincient_core::gate::{self, WayForward};
use aincient_core::ops::{self, UpdateOptions, Updated};
use aincient_core::stack::DB_IMAGE;

use crate::harness::{
    assert_cleanup_removes_nothing, docker, with_scn_db, Feed, Site, Template, PID_LABEL,
};
use crate::update_blocked::refused_untouched;

/// The compose.yaml Manager 0.4.0 to 0.9 shipped.
const BEFORE_EDGE: &str = include_str!("../../templates/compose-0.4.0.yaml");

/// `db` stopped, and `app` booted again without it, as a Docker restart
/// leaves a site whose database has no restart policy.
fn app_up_without_its_database(site: &Site) {
    docker(&["stop", "-t", "5", &site.container("db")]);
    docker(&["restart", "-t", "2", &site.container("app")]);
    // Its web server answers once it gave up on the database: 20 tries, each
    // as long as this Docker takes to say it knows no `db` (Docker 24: ~5 s).
    let t = Instant::now();
    while !site.app_serves() {
        assert!(
            t.elapsed() < Duration::from_secs(240),
            "the app never gave up on its database"
        );
        std::thread::sleep(Duration::from_millis(500));
    }
    assert!(site.running("app") && !site.running("db"));
}

#[test]
#[ignore = "real Docker: cargo test -p aincient-core --test scenarios -- --ignored --test-threads=1"]
fn update_with_a_stopped_db_is_refused_until_start_brings_it_back() {
    let t = Instant::now();
    let mut site = Site::new("stopped-db");
    let (app, old) = site.build_app("app", "a");
    site.scaffold(&app, Template::Current);
    site.db_image_by_overlay();
    site.local_images();
    site.up_ready();
    site.sql("CREATE TABLE scn_marker (v text); INSERT INTO scn_marker VALUES ('kept')");
    let (_, new) = site.build_app("app", "b");
    assert_ne!(old, new);
    app_up_without_its_database(&site);

    let blockers = refused_untouched(&site, &old);
    assert_eq!(blockers.len(), 1, "{blockers:?}");
    assert_eq!(blockers[0].way_forward(), Some(WayForward::Start));
    let said = blockers[0].message();
    assert!(said.contains("database isn't running"), "{said}");
    assert!(!site.running("db"), "the refusal repaired nothing");

    // A backup says the same, not pg_dump's words.
    let e = ops::backup(&site.stack, None, &mut Feed::default()).expect_err("no database");
    assert!(format!("{e:#}").contains("database isn't running"), "{e:#}");

    // The way forward: Start, which also boots the app again on its version.
    let booted = site.started_at("app");
    let started = ops::start(&site.stack, &mut Feed::default());
    assert!(matches!(started, Ok(true)), "Start: {started:?}");
    assert!(site.running("db") && site.app_reaches_db());
    assert_ne!(site.started_at("app"), booted, "the app booted again");
    assert_eq!(site.inspect("app", "{{.Image}}"), old, "Start is no update");
    assert_eq!(site.sql("SELECT v FROM scn_marker"), "kept");

    // The checkup's repair does the same.
    app_up_without_its_database(&site);
    let booted = site.started_at("app");
    let report = doctor::fix(&site.stack, &mut Feed::default()).expect("not busy");
    assert!(
        report
            .actions
            .iter()
            .any(|a| a.repair == Repair::StartContainers && a.succeeded),
        "{:?}",
        report.actions
    );
    assert!(site.running("db") && site.app_reaches_db());
    assert_ne!(site.started_at("app"), booted, "the app booted again");

    assert_cleanup_removes_nothing();
    let done = ops::update_with(&site.stack, &UpdateOptions::default(), &mut Feed::default());
    assert!(matches!(done, Ok(Updated::Ready)), "{done:?}");
    assert_eq!(site.inspect("app", "{{.Image}}"), new);
    assert_eq!(ops::list_backups(&site.stack).len(), 1, "backed up first");
    eprintln!("scenario 33 took {:.0?}", t.elapsed());
}

/// 33c: the owner runs a database of their own (here service `pgmain`, reached
/// as `db`) and the old `db` container is still there, stopped. That site
/// works: its update and backup must not be refused over the old container.
#[test]
#[ignore = "real Docker: cargo test -p aincient-core --test scenarios -- --ignored --test-threads=1"]
fn a_stopped_db_the_compose_file_no_longer_names_blocks_nothing() {
    let mut site = Site::new("own-db");
    let (app, _) = site.build_app("app", "a");
    site.scaffold(&app, Template::Current);
    site.up_ready();
    let old_db = site.container("db");
    docker(&["stop", "-t", "5", &old_db]);
    for file in ["compose.yaml", "scn-owner.yaml"] {
        let path = site.stack.home.join(file);
        let own = std::fs::read_to_string(&path)
            .unwrap()
            .replace("\n  db:\n", "\n  pgmain:\n")
            .replace("\n      db:\n", "\n      pgmain:\n")
            .replace("- db-data:", "- own-data:")
            .replace("\nvolumes:\n", "\nvolumes:\n  own-data:\n")
            .replace(
                "    healthcheck:\n",
                "    networks:\n      default:\n        aliases: [db]\n    healthcheck:\n",
            );
        std::fs::write(&path, own).unwrap();
    }
    site.up_ready();
    let old_db_running = || docker(&["inspect", "-f", "{{.State.Running}}", &old_db]);
    assert_eq!(
        old_db_running(),
        "false",
        "the old container is still there"
    );

    let facts = gate::gather(&site.stack, &aincient_core::docker::preflight());
    assert_eq!(gate::ready_to_update(&facts), vec![], "{facts:?}");
    ops::backup(&site.stack, None, &mut Feed::default()).expect("a backup");
    assert_eq!(old_db_running(), "false", "neither touched it");
    // `compose start` starts every container of the project, the old one too,
    // as it always has: Start only has to work.
    let started = ops::start(&site.stack, &mut Feed::default());
    assert!(matches!(started, Ok(true)), "Start: {started:?}");
}

#[test]
#[ignore = "real Docker: cargo test -p aincient-core --test scenarios -- --ignored --test-threads=1"]
fn start_gives_the_db_of_a_site_from_before_edge_its_restart_policy() {
    let t = Instant::now();
    let mut site = Site::new("before-edge");
    let (app, old) = site.build_app("app", "a");
    site.scaffold(&app, Template::Shipped(BEFORE_EDGE));
    // The harness's owner overlay names `edge`, which this file doesn't have.
    let pid = std::process::id();
    std::fs::write(
        site.stack.home.join("scn-owner.yaml"),
        format!(
            "services:\n  db:\n    labels:\n      {PID_LABEL}: \"{pid}\"\n  app:\n    labels:\n      {PID_LABEL}: \"{pid}\"\n"
        ),
    )
    .expect("overlay");
    site.up_ready();
    let policy = "{{.HostConfig.RestartPolicy.Name}}";
    // Docker 24 says "" for none, newer ones "no".
    assert!(["", "no"].contains(&site.inspect("db", policy).as_str()));
    let (app_id, db_id) = (site.id("app"), site.id("db"));
    app_up_without_its_database(&site);

    let started = ops::start(&site.stack, &mut Feed::default());
    assert!(matches!(started, Ok(true)), "Start: {started:?}");
    assert!(site.running("db") && site.app_reaches_db());
    assert_eq!(site.inspect("db", policy), "unless-stopped");
    assert_eq!((site.id("app"), site.id("db")), (app_id, db_id), "in place");
    assert_eq!(site.inspect("app", "{{.Image}}"), old);

    let now = std::fs::read_to_string(site.stack.compose_path()).unwrap();
    let want = with_scn_db(BEFORE_EDGE).replace(
        "      retries: 10\n",
        "      retries: 10\n    restart: unless-stopped\n",
    );
    assert_eq!(now, want, "only the restart line is new ({DB_IMAGE} aside)");
    eprintln!("scenario 33b took {:.0?}", t.elapsed());
}
