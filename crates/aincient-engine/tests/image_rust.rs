//! The engine image is built from this workspace with the Rust its Dockerfile
//! names, and only when a release tag is pushed. 0.20.0 raised `rust-version`
//! and left the Dockerfile behind: every check was green and the release had
//! no downloads.

/// `1.89` or `1.89.0` as (major, minor).
fn major_minor(version: &str) -> (u32, u32) {
    let mut parts = version.split('.').map(|p| p.parse().expect(version));
    (parts.next().expect(version), parts.next().expect(version))
}

#[test]
fn the_engine_image_builds_with_a_rust_this_workspace_supports() {
    let dockerfile = include_str!("../../../engine/Dockerfile");
    let image = dockerfile
        .lines()
        .find_map(|l| l.strip_prefix("FROM rust:"))
        .and_then(|l| l.split('-').next())
        .expect("engine/Dockerfile builds FROM rust:<version>-…");
    let needed = env!("CARGO_PKG_RUST_VERSION");
    assert!(
        major_minor(image) >= major_minor(needed),
        "engine/Dockerfile has Rust {image}, Cargo.toml needs {needed}"
    );
}
