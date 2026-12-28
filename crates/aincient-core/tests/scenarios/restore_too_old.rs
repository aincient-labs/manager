//! Scenario 34 — a backup older than the installed version can migrate
//! (Engine POC, 2026-12-28): the site's database was erased, its newest backup
//! came from 0.31.0 and the installed 0.44.0 migrates from 0.43.0 on. The
//! restore loaded the data and only then would the site refuse it. It must be
//! refused before anything is created or dropped, naming the version to
//! restore on.

use std::time::Instant;

use aincient_core::ops::{self, RestoreOptions};

use crate::harness::{docker, try_docker, Feed, Site, Template};

#[test]
#[ignore = "real Docker: cargo test -p aincient-core --test scenarios -- --ignored --test-threads=1"]
fn a_backup_too_old_for_the_installed_version_is_refused_untouched() {
    let t = Instant::now();
    let mut site = Site::new("restore-too-old");
    let (app, _) = site.build_app("app", "a");
    site.release(&app, "v0.31.0", "0.1.0");
    site.scaffold(&app, Template::Current);
    site.local_images();
    site.up_ready();
    site.sql("CREATE TABLE scn_marker (v text); INSERT INTO scn_marker VALUES ('old')");
    let file = ops::backup(&site.stack, None, &mut Feed::default()).expect("a backup on 0.31.0");

    // The site moves on to a release that migrates from 0.43.0.
    site.build_app("app", "b");
    site.release(&app, "v0.44.0", "0.43.0");
    site.compose(&["up", "-d"]);
    site.up_ready();
    site.sql("UPDATE scn_marker SET v = 'new'");

    let refused = |site: &Site| {
        let e = ops::restore_with(
            &site.stack,
            &file,
            &RestoreOptions::default(),
            &mut Feed::default(),
        )
        .expect_err("a backup this version can't migrate must be refused");
        let said = format!("{e:#}");
        assert!(
            said.contains("0.31.0")
                && said.contains("0.43.0")
                && said.contains("Nothing was changed"),
            "names both versions: {said}"
        );
        said
    };

    // On a running site: its data stays as it is, and no command that would
    // put the older version on it is offered.
    let said = refused(&site);
    assert!(said.contains("stays as it is"), "{said}");
    assert!(!said.contains("app install"), "{said}");
    assert_eq!(site.sql("SELECT v FROM scn_marker"), "new", "untouched");
    assert_eq!(ops::list_backups(&site.stack).len(), 1, "no safety backup");

    // On a site whose database was erased: nothing is created.
    site.compose(&["down", "-t", "2"]);
    let volume = format!("{}_db-data", site.project());
    docker(&["volume", "rm", &volume]);
    let said = refused(&site);
    assert!(
        said.contains("app install --image") && said.contains("data restore"),
        "says how to get it back: {said}"
    );
    assert_eq!(site.compose(&["ps", "-a", "-q"]), "", "no container made");
    assert!(try_docker(&["volume", "inspect", &volume]).is_err());
    eprintln!("scenario 34 took {:.0?}", t.elapsed());
}
