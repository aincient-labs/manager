//! Container logs are limited since 0.20.0. Docker fixes a container's logging
//! when it makes the container, so a site from an older Manager gets the limit
//! when its containers are made again: at its next update. A Start rewrites the
//! file and keeps the containers (it must, see `shared_tag.rs`).

use aincient_core::ops::{self, UpdateOptions, Updated};
use aincient_core::stack::{COMPOSE_TEMPLATE, SUPERSEDED_COMPOSE_TEMPLATES};

use crate::harness::{with_scn_db, Feed, Site, Template};

#[test]
#[ignore = "real Docker: cargo test -p aincient-core --test scenarios -- --ignored --test-threads=1"]
fn an_older_site_gets_the_log_limit_with_its_next_update() {
    let mut site = Site::new("log-limit");
    let (app, image_id) = site.build_app("app", "a");
    let previous = SUPERSEDED_COMPOSE_TEMPLATES
        .last()
        .copied()
        .expect("a superseded template");
    site.scaffold(&app, Template::Shipped(previous));
    site.local_images();
    site.up_ready();

    let services = ["db", "app", "edge"];
    let ids = |site: &Site| services.map(|s| site.inspect(s, "{{.Id}}"));
    let limits = |site: &Site| {
        services.map(|s| {
            site.inspect(
                s,
                "{{index .HostConfig.LogConfig.Config \"max-size\"}} {{index .HostConfig.LogConfig.Config \"max-file\"}}",
            )
            .trim()
            .to_string()
        })
    };
    let before = ids(&site);
    assert_ne!(limits(&site), ["10m 5"; 3], "the old file limits nothing");

    ops::stop(&site.stack, &mut Feed::default()).expect("stop");
    let ready = ops::start(&site.stack, &mut Feed::default());
    assert!(matches!(ready, Ok(true)), "Start: {ready:?}");
    assert_eq!(
        std::fs::read_to_string(site.stack.compose_path()).unwrap(),
        with_scn_db(COMPOSE_TEMPLATE),
        "Start rewrites the untouched older compose.yaml"
    );
    assert_eq!(ids(&site), before, "Start keeps the containers");
    assert_ne!(limits(&site), ["10m 5"; 3], "so the limit waits");

    let done = ops::update_with(&site.stack, &UpdateOptions::default(), &mut Feed::default());
    assert!(
        matches!(done, Ok(Updated::SettingsApplied)),
        "the update applies the new file: {done:?}"
    );
    assert_eq!(limits(&site), ["10m 5"; 3]);
    assert_eq!(site.inspect("app", "{{.Image}}"), image_id, "same image");
}
