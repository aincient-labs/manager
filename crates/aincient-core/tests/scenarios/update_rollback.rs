//! Scenario 32 — a failed update ends on the version the data matches, and
//! says only what was checked (umbrella DECISIONS 0562, `plans/honest-update-rollback.md` M2).
//!
//! OSS Kerala, 2026-12-12: two updates in a row failed their health check and
//! converge put the database back each time, but the Manager said "your site
//! was put back the way it was" while the site ran the new image on the old
//! data, and both older images were gone. Now the image a site was last Ready
//! on is recorded and kept under `atelier-keep/<project>:last-ready`; a failed
//! update runs it again, pins `.env` to it until an update works, and says
//! "back on <version> and working" only once it answered.
//!
//! The failing builds print converge's real lines for a rolled-back upgrade
//! ([`Site::roll_back_boot`]), so the health check's reason reaches the message.
//!
//! `.env` is pinned to the kept tag on both image stores: a `repo@sha256:…`
//! pin failed on the containerd store once the tag moved on (d34dwind,
//! 2026-12-12, review F1). 32d and 32e are the review's F3 and F2: no way
//! back that isn't shown to run the data, and none after a converge that ran
//! twice.

use std::time::Instant;

use aincient_core::boot::BootFailed;
use aincient_core::last_ready;
use aincient_core::ops::{self, UpdateOptions, Updated};

use crate::harness::{
    assert_cleanup_removes_nothing, docker, try_docker, Feed, Registry, Site, Template, APP_REPO,
};

fn failure(done: anyhow::Result<Updated>) -> String {
    let e = done.expect_err("an update whose converge rolled back is a failed update");
    assert!(
        e.downcast_ref::<BootFailed>().is_some(),
        "still a failed boot (the window's failure panel): {e:#}"
    );
    format!("{e:#}")
}

const WHY_403: &str = "Why: your front page answered visitors with an error (HTTP 403).";

#[test]
#[ignore = "real Docker: cargo test -p aincient-core --test scenarios -- --ignored --test-threads=1"]
fn update_that_rolls_back_returns_to_the_last_ready_version() {
    let t = Instant::now();
    let mut site = Site::new("rollback");
    let (app, a) = site.build_app("app", "a");
    site.scaffold(&app, Template::Current);
    site.local_images();
    site.up_ready();

    // Ready recorded the build and kept it.
    let kept = last_ready::keep_tag(&site.stack);
    assert_eq!(last_ready::read(&site.stack).map(|r| r.id), Some(a.clone()));
    assert_eq!(docker(&["image", "inspect", "-f", "{{.Id}}", &kept]), a);

    // (1) The download fails its health check and converge rolls back.
    site.roll_back_boot("b");
    let (_, b) = site.build_app("app", "b");
    let mut feed = Feed::default();
    let said = failure(ops::update_with(
        &site.stack,
        &UpdateOptions::default(),
        &mut feed,
    ));
    assert!(
        said.starts_with(
            "The update couldn't finish, so your site is back on the version it ran before and \
             working."
        ),
        "{said}"
    );
    assert!(said.contains(WHY_403), "the health check's reason: {said}");
    assert!(
        said.contains("The services' logs"),
        "the saved logs: {said}"
    );
    assert!(!said.contains("the way it was"), "{said}");
    assert_eq!(
        site.inspect("app", "{{.Image}}"),
        a,
        "back on the Ready build"
    );
    assert!(site.running("app") && site.running("db") && site.running("edge"));
    // Pinned until an update works; the tag it followed is the update's target.
    assert_eq!(site.stack.image(), kept);
    assert_eq!(site.stack.update_target(), Some(app.clone()));
    // A start (the next `compose up`) stays on it.
    let started = ops::start(&site.stack, &mut Feed::default());
    assert!(matches!(started, Ok(true)), "{started:?}");
    assert_eq!(site.inspect("app", "{{.Image}}"), a);

    // (2) OSS Kerala's shape: the site was left on the failed build by an
    // older Manager (the new image on the old data), then the next update
    // fails too. It goes back to the build it was last READY on, not the one
    // that ran before this update.
    site.set_env("AINCIENT_IMAGE", &app);
    site.compose(&["up", "-d"]);
    assert_eq!(site.inspect("app", "{{.Image}}"), b);
    site.roll_back_boot("c");
    let (_, c) = site.build_app("app", "c");
    let said = failure(ops::update_with(
        &site.stack,
        &UpdateOptions { no_backup: true },
        &mut Feed::default(),
    ));
    assert!(
        said.contains("back on the version it ran before and working"),
        "{said}"
    );
    assert_eq!(site.inspect("app", "{{.Image}}"), a, "not {b}, not {c}");

    // An update that works ends the pin: `.env` follows the tag again, the
    // target is done, and the kept tag moves to the new build.
    let (_, d) = site.build_app("app", "d");
    assert_cleanup_removes_nothing();
    let done = ops::update_with(
        &site.stack,
        &UpdateOptions { no_backup: true },
        &mut Feed::default(),
    );
    assert!(matches!(done, Ok(Updated::Ready)), "{done:?}");
    assert_eq!(site.inspect("app", "{{.Image}}"), d);
    assert_eq!(site.stack.image(), app);
    assert_eq!(site.stack.update_target(), None);
    assert_eq!(docker(&["image", "inspect", "-f", "{{.Id}}", &kept]), d);
    eprintln!("scenario 32 took {:.0?}", t.elapsed());
}

#[test]
#[ignore = "real Docker: cargo test -p aincient-core --test scenarios -- --ignored --test-threads=1"]
fn a_rollback_whose_image_is_gone_downloads_it_again_by_digest() {
    let t = Instant::now();
    // Declared first, so it outlives the site.
    let registry = Registry::start();
    let mut site = Site::new("rollback-pull");
    let remote = format!("{}/{APP_REPO}:{}", registry.host, site.project());
    site.owns_tag(&remote);
    let (local, a) = site.build_app("app", "a");
    docker(&["tag", &local, &remote]);
    registry.push(&remote);
    // Pulled from the registry, as a release is: it has a registry digest.
    docker(&["image", "rm", &remote]);
    docker(&["pull", "-q", &remote]);
    site.scaffold(&remote, Template::Current);
    site.up_ready();
    let record = last_ready::read(&site.stack).expect("Ready recorded the image");
    assert_eq!(record.id, a);
    let by_digest = record
        .image
        .clone()
        .expect("a pulled image is recorded by digest");
    assert!(
        by_digest.starts_with(&format!("{}/{APP_REPO}@sha256:", registry.host)),
        "{by_digest}"
    );

    // The next release fails its health check.
    site.roll_back_boot("b");
    site.build_app("app", "b");
    docker(&["tag", &local, &remote]);
    registry.push(&remote);
    // And the way back is gone from this computer (a clean-up the Manager
    // doesn't control): the site is stopped and build `a` removed.
    site.compose(&["down", "-t", "2"]);
    docker(&["image", "rm", &last_ready::keep_tag(&site.stack)]);
    let _ = try_docker(&["image", "rm", &a]);
    assert!(
        try_docker(&["image", "inspect", &a]).is_err(),
        "build a is gone"
    );

    let mut feed = Feed::default();
    let said = failure(ops::update_with(
        &site.stack,
        &UpdateOptions { no_backup: true },
        &mut feed,
    ));
    assert!(
        said.contains("back on the version it ran before and working"),
        "{said}"
    );
    assert!(
        feed.lines
            .iter()
            .any(|l| l.contains("downloading it again")),
        "{:?}",
        feed.lines
    );
    assert_eq!(
        site.inspect("app", "{{.Image}}"),
        a,
        "downloaded again by digest"
    );
    let kept = last_ready::keep_tag(&site.stack);
    assert_eq!(
        site.stack.image(),
        kept,
        "pinned by the kept tag, not the digest"
    );
    assert_eq!(docker(&["image", "inspect", "-f", "{{.Id}}", &kept]), a);
    assert_eq!(
        last_ready::read(&site.stack).and_then(|r| r.image),
        Some(by_digest),
        "the record keeps where to download it from"
    );
    assert_eq!(site.stack.update_target(), Some(remote.clone()));
    eprintln!("scenario 32b took {:.0?}", t.elapsed());
}

#[test]
#[ignore = "real Docker: cargo test -p aincient-core --test scenarios -- --ignored --test-threads=1"]
fn a_rollback_with_no_way_back_never_claims_the_old_version() {
    let t = Instant::now();
    let mut site = Site::new("rollback-gone");
    let (app, a) = site.build_app("app", "a");
    site.scaffold(&app, Template::Current);
    site.local_images();
    site.up_ready();
    site.roll_back_boot("b");
    let (_, b) = site.build_app("app", "b");
    // A build made on this computer, removed: nothing can bring it back.
    site.compose(&["down", "-t", "2"]);
    docker(&["image", "rm", &last_ready::keep_tag(&site.stack)]);
    let _ = try_docker(&["image", "rm", &a]);

    let said = failure(ops::update_with(
        &site.stack,
        &UpdateOptions { no_backup: true },
        &mut Feed::default(),
    ));
    assert!(
        said.starts_with(
            "The update couldn't finish. Your pages and settings were put back as they were \
             before it, but the version it ran before is no longer on this computer and \
             couldn't be downloaded"
        ),
        "{said}"
    );
    assert!(
        said.contains("Why the update failed: your front page answered visitors"),
        "{said}"
    );
    assert!(
        !said.contains("back on") && !said.contains("the way it was"),
        "{said}"
    );
    assert_eq!(
        site.inspect("app", "{{.Image}}"),
        b,
        "still the new build, as it says"
    );
    assert_eq!(
        site.stack.image(),
        app,
        "nothing pinned to an image that isn't there"
    );
    eprintln!("scenario 32c took {:.0?}", t.elapsed());
}

/// Waits until the `app` container's log says its converge failed (its stdout line:
/// `docker logs` here returns stdout only).
fn until_converge_failed(site: &Site) {
    for _ in 0..60 {
        let log = docker(&["logs", &site.container("app")]);
        if log.contains("[converge] upgrade failed") {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    panic!("the app's converge never failed");
}

#[test]
#[ignore = "real Docker: cargo test -p aincient-core --test scenarios -- --ignored --test-threads=1"]
fn a_site_with_no_record_never_goes_back_to_a_build_that_failed_its_data() {
    // Scenario 32d (review F3): every site's first update has no record. OSS
    // Kerala then ran a build whose own converge had failed (0.37.0 on 0.36.1
    // data); that build is no way back.
    let t = Instant::now();
    let mut site = Site::new("rollback-unrecorded");
    let (app, _a) = site.build_app("app", "a");
    site.scaffold(&app, Template::Current);
    site.local_images();
    site.up_ready();
    site.roll_back_boot("b");
    let (_, b) = site.build_app("app", "b");
    site.compose(&["up", "-d"]);
    assert_eq!(site.inspect("app", "{{.Image}}"), b);
    until_converge_failed(&site);
    std::fs::remove_file(last_ready::path(&site.stack)).expect("the record");

    site.roll_back_boot("c");
    let (_, c) = site.build_app("app", "c");
    let said = failure(ops::update_with(
        &site.stack,
        &UpdateOptions { no_backup: true },
        &mut Feed::default(),
    ));
    assert!(
        said.contains(
            "there was no earlier version on this computer known to run your site's data"
        ),
        "{said}"
    );
    assert!(!said.contains("back on"), "{said}");
    assert_eq!(site.inspect("app", "{{.Image}}"), c, "not back on {b}");
    assert_eq!(site.stack.image(), app, "nothing pinned");
    eprintln!("scenario 32d took {:.0?}", t.elapsed());
}

#[test]
#[ignore = "real Docker: cargo test -p aincient-core --test scenarios -- --ignored --test-threads=1"]
fn a_converge_that_ran_twice_is_never_rolled_back() {
    // Scenario 32e (review F2): a converge killed mid-update and started again
    // by the restart policy. The second one's "rolled back" restored a snapshot
    // of what the first left, so the data's state is unknown.
    let t = Instant::now();
    let mut site = Site::new("rollback-restarted");
    let (app, _a) = site.build_app("app", "a");
    site.scaffold(&app, Template::Current);
    site.local_images();
    site.up_ready();
    site.roll_back_boot("b");
    site.dies_once("b");
    let (_, b) = site.build_app("app", "b");
    let said = failure(ops::update_with(
        &site.stack,
        &UpdateOptions { no_backup: true },
        &mut Feed::default(),
    ));
    assert!(
        said.contains("your site restarted while it was updating"),
        "{said}"
    );
    assert!(said.contains("Nothing was changed back"), "{said}");
    assert!(
        !said.contains("back on") && !said.contains("were put back"),
        "{said}"
    );
    assert!(
        site.inspect("app", "{{.RestartCount}}") != "0",
        "the restart policy ran it again"
    );
    assert_eq!(site.inspect("app", "{{.Image}}"), b, "left as it is");
    assert_eq!(site.stack.image(), app, ".env untouched");
    assert_eq!(site.stack.update_target(), None);
    eprintln!("scenario 32e took {:.0?}", t.elapsed());
}
