//! `aincient-core` — the lifecycle engine for an Atelier CMS appliance.
//!
//! One crate owns every operation the front-ends expose (install, update,
//! check-update, backup, restore, status, …). The [`atelier` CLI] and the Tauri
//! manager GUI both depend on this crate directly, so there is exactly one
//! implementation of the behaviour and no shelling between the two.
//!
//! Everything operates on a [`Stack`] — a `~/.atelier` directory holding the same
//! `compose.yaml` + `.env` the `docker/install.sh` bootstrapper writes.
//!
//! [`atelier` CLI]: ../atelier/index.html

pub mod boot;
pub mod cleanup;
pub mod disk;
pub mod docker;
pub mod docker_runtime;
pub mod doctor;
pub mod engine;
pub mod engine_admin;
pub mod engine_client;
pub mod gate;
pub mod guard;
pub mod image_origin;
pub mod last_ready;
pub mod mcp;
pub mod oplock;
pub mod ops;
pub mod pack;
pub mod pairing;
pub mod remote;
pub mod settings;
pub mod sites;
pub mod ssh_key;
pub mod stack;
pub mod update_cache;
pub mod update_logs;

pub use boot::{Boot, BootFailed};
pub use docker::{preflight, Preflight, PullEvent};
pub use docker_runtime::{needs_docker_restart, NeedsDockerRestart};
pub use doctor::{Check, HostTier, Repair, Report, Severity, Tier};
pub use guard::ChangeGuard;
pub use ops::{
    admin_password, backup, check_update, down, export_static, install, list_backups, logs_command,
    model_list, model_set, open_console, open_console_authed, open_login, open_url, reinstall,
    restore, set_admin_password, start, status, stop, switch_channel, tail_logs, update, Backup,
    ExportOptions, ModelRole, Plan, PlanStep, Reporter, Silent, Stage, Status, UpdateCheck,
};
pub use pack::Pack;
pub use sites::{
    AddedRemoteSite, AddedSite, KeyMode, Registry, Remote, RemovedSite, Resolution, Site, SiteRow,
};
pub use stack::{Channel, InstallOptions, Stack, DEFAULT_IMAGE, DEFAULT_PORT};
pub use update_cache::{CacheStatus, SingleFlight};
