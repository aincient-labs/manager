//! Location and on-disk layout of an Atelier appliance stack.
//!
//! The stack is a directory (default `~/.atelier`, override with `ATELIER_HOME`)
//! holding a `compose.yaml` + `.env` — the same pair `docker/install.sh` writes.
//! The manager owns this directory so the CLI and GUI converge on one source of truth.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// The registry repository every published appliance image comes from.
pub const IMAGE_REPO: &str = "ghcr.io/aincient-labs/atelier-cms";
/// Default image tag, matching `docker/install.sh` — the [stable](Channel::Stable)
/// channel, i.e. released versions.
pub const DEFAULT_IMAGE: &str = "ghcr.io/aincient-labs/atelier-cms:latest";
/// What the default used to be, before there were tagged releases to point at.
///
/// An install still carrying this exact string was never *asked* which channel it
/// wanted — it got edge because edge was all there was. Those are the installs
/// [`Stack::migrate_default_channel`] moves onto stable, once.
pub const LEGACY_DEFAULT_IMAGE: &str = "ghcr.io/aincient-labs/atelier-cms:edge";
/// The registry repository the appliance was published from until 2026-07-18, when
/// the public artifact repo — and with it the GHCR package — was renamed `atelier`
/// → `atelier-cms`.
///
/// The old name does not merely point somewhere stale: it does not answer at all
/// (GHCR's token endpoint 403s `DENIED` for it anonymously), so every registry read
/// through it fails, permanently. Installs made by manager ≤ v0.2.0 or by the
/// pre-rename `install.sh` have it written into their `.env`, and nothing re-reads
/// [`DEFAULT_IMAGE`] — so the manager cannot grow out of this on its own; the
/// pointer on disk has to be rewritten. That is
/// [`Stack::migrate_image_repo`] (manager#1).
pub const LEGACY_IMAGE_REPO: &str = "ghcr.io/aincient-labs/atelier";
/// `.env` key recording the channel the operator **chose**, as opposed to the one
/// they happen to be on. See [`Stack::migrate_default_channel`] for why the
/// distinction has to be written down.
pub const CHANNEL_KEY: &str = "AINCIENT_CHANNEL";
/// Default console port — "AINCI" in leet (4=A,1=I,2=N,2=C,1=I).
pub const DEFAULT_PORT: u16 = 41221;

/// Which stream of appliance images an install follows.
///
/// The registry publishes two moving tags — `:latest`, retagged on every release,
/// and `:edge`, rebuilt on every merge to main — plus immutable `:vX.Y.Z` tags.
/// A channel is therefore just a policy about which tag `AINCIENT_IMAGE` names;
/// anything that isn't one of the two moving tags (a version tag, a digest, a
/// locally-built image) is [`Pinned`](Channel::Pinned): it doesn't move on its
/// own, so no update can arrive through it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Channel {
    /// `:latest` — released versions only. The default.
    Stable,
    /// `:edge` — every merge to main. Unreleased; may break.
    Edge,
    /// A specific version, digest, or a private image. Never moves.
    Pinned,
}

impl Channel {
    /// The channels a UI may OFFER. Only stable: `Edge` is still switchable by
    /// name on the CLI, but it is not something to drift onto from a menu, and
    /// `Pinned` is reached by naming an image rather than by choosing a channel.
    ///
    /// Edge is published (our own smoke/e2e lanes run on it) and is deliberately
    /// not deleted — it is *demoted*. It ships unreleased work, and until an edge
    /// build's stamp became version-comparable no upgrade floor could gate one at
    /// all, which is how a six-week-old edge install walked into the 2026-08-06
    /// data-loss incident. See `plans/channel-hardening.md`.
    pub const OFFERED: [Channel; 1] = [Channel::Stable];

    /// Whether this channel is one we support people following. False for `Edge`.
    pub fn is_supported(self) -> bool {
        !matches!(self, Channel::Edge)
    }

    /// The moving tag this channel follows, if it is one.
    pub fn tag(self) -> Option<&'static str> {
        match self {
            Channel::Stable => Some("latest"),
            Channel::Edge => Some("edge"),
            Channel::Pinned => None,
        }
    }

    /// The full image reference for this channel.
    pub fn image(self) -> Option<String> {
        self.tag().map(|tag| format!("{IMAGE_REPO}:{tag}"))
    }

    /// The machine name — what's written to `.env` and accepted on the CLI.
    pub fn name(self) -> &'static str {
        match self {
            Channel::Stable => "stable",
            Channel::Edge => "edge",
            Channel::Pinned => "pinned",
        }
    }

    /// One line of prose, for a status line or a GUI row.
    pub fn describe(self) -> &'static str {
        match self {
            Channel::Stable => "stable — released versions",
            Channel::Edge => "edge — every build off main, unreleased",
            Channel::Pinned => "pinned — this exact image, no updates",
        }
    }

    /// Parse an operator-supplied channel name. Generous about the synonyms
    /// people reach for (`latest`, `release`, `main`, `dev`) — the registry tag
    /// and the channel name aren't the same word, and confusing them shouldn't be
    /// an error.
    pub fn parse(s: &str) -> Option<Channel> {
        match s.trim().to_lowercase().as_str() {
            "stable" | "latest" | "release" | "releases" => Some(Channel::Stable),
            "edge" | "main" | "dev" | "nightly" => Some(Channel::Edge),
            _ => None,
        }
    }

    /// Classify an image reference. Only our own repository's moving tags count
    /// as channels — someone running a fork or a local build is pinned, whatever
    /// they called the tag.
    pub fn of_image(image: &str) -> Channel {
        let Some((repo, tag)) = image.rsplit_once(':') else {
            return Channel::Pinned;
        };
        // `repo@sha256:…` splits at the digest's colon, leaving the `@` behind.
        if repo != IMAGE_REPO {
            return Channel::Pinned;
        }
        match tag {
            "latest" => Channel::Stable,
            "edge" => Channel::Edge,
            _ => Channel::Pinned,
        }
    }
}

/// Rewrite a reference to the retired [`LEGACY_IMAGE_REPO`] onto [`IMAGE_REPO`],
/// keeping whatever it names there — tag or digest. `None` when the reference isn't
/// on the old repository, which includes every current one.
///
/// The boundary check is the point: [`IMAGE_REPO`] itself *starts with*
/// [`LEGACY_IMAGE_REPO`] (`…/atelier` is a prefix of `…/atelier-cms`), so a plain
/// prefix test would rename today's images into `…/atelier-cms-cms`. Only a `:` or
/// `@` — or nothing at all, an implicit `:latest` — may follow.
///
/// The tag survives on purpose: the rename moved the package, so `:v0.1.1` and any
/// digest published before it still resolve under the new name, and an operator who
/// pinned a version pinned a version, not a repository.
pub fn rename_legacy_repo(image: &str) -> Option<String> {
    let rest = image.strip_prefix(LEGACY_IMAGE_REPO)?;
    if !(rest.is_empty() || rest.starts_with(':') || rest.starts_with('@')) {
        return None;
    }
    Some(format!("{IMAGE_REPO}{rest}"))
}

/// The nginx image the `edge` service runs — the tag in [`COMPOSE_TEMPLATE`].
///
/// A *maintained* nginx line, not merely a recent one: nginx patches only its
/// current stable and mainline branches, and the old stable stops receiving fixes
/// the day the next one ships. And the *slim* flavour: the full Alpine image adds
/// curl, expat and brotli, which nginx never loads but which collect most of the
/// image's security advisories (umbrella DECISIONS 0503, weekly scan, cms #87).
/// Moving this means moving installs too — see [`edge_nginx_upgrade`].
pub const EDGE_IMAGE: &str = "nginx:1.30-alpine-slim";

/// The `nginx:1.N-alpine` minor below which an edge image is on an nginx line that
/// no longer receives security fixes, and is moved onto [`EDGE_IMAGE`].
const EDGE_NGINX_FLOOR_MINOR: u32 = 30;

/// Move an edge image a manager or `install.sh` wrote onto [`EDGE_IMAGE`]: an
/// `nginx:1.N-alpine` tag on an unmaintained line (below the floor), or the full
/// `nginx:1.30-alpine` the floor line shipped as before the slim move. `None` for
/// anything else — a newer line, a digest or another image is the operator's
/// choice and stays.
///
/// Like [`rename_legacy_repo`] this is a dead pointer rather than a preference: the
/// tag was baked into `compose.yaml` at install time and `compose pull` on it only
/// ever fetches the last build of a line nginx no longer fixes (ATELIER-SA-2026-002),
/// or the image with the packages we stopped shipping.
pub fn edge_nginx_upgrade(image: &str) -> Option<String> {
    let (minor, suffix) = image.strip_prefix("nginx:1.")?.split_once('-')?;
    let minor: u32 = minor.parse().ok()?;
    (suffix == "alpine" && minor <= EDGE_NGINX_FLOOR_MINOR).then(|| EDGE_IMAGE.to_string())
}

/// Why [`edge_nginx_upgrade`] moves `from`, in words for the person running it.
pub fn edge_nginx_upgrade_reason(from: &str) -> &'static str {
    let minor = from
        .strip_prefix("nginx:1.")
        .and_then(|rest| rest.split_once('-'))
        .and_then(|(minor, _)| minor.parse::<u32>().ok());
    match minor {
        Some(m) if m < EDGE_NGINX_FLOOR_MINOR => {
            "an nginx line that no longer receives security fixes (ATELIER-SA-2026-002)"
        }
        _ => {
            "the full nginx image, whose extra packages (curl, expat) collect security \
              advisories nginx never uses"
        }
    }
}

/// The Postgres + pgvector image the `db` service runs — the tag in
/// [`COMPOSE_TEMPLATE`]. Debian trixie: the bookworm build ([`LEGACY_DB_IMAGE`])
/// carries a `gosu` built with an old Go and Debian libraries with Critical/High
/// advisories that trixie fixes (cms #86, umbrella DECISIONS 0503).
pub const DB_IMAGE: &str = "pgvector/pgvector:pg16-trixie";

/// The bookworm db image every install before the trixie move was written with.
/// Moving off it changes glibc under the data (2.36 → 2.41), so text indexes have
/// to be rebuilt: the appliance's converge does that on start, which is why
/// [`Stack::migrate_db_image`] only runs once the app image carries that step.
pub const LEGACY_DB_IMAGE: &str = "pgvector/pgvector:pg16";

/// The `db` image an install should move to, if any: exactly [`LEGACY_DB_IMAGE`],
/// the tag a manager or `install.sh` wrote. A digest, another tag or another image
/// is the operator's choice and stays.
pub fn db_image_upgrade(image: &str) -> Option<String> {
    #[cfg(feature = "scenario-seams")]
    if let Some(to) = scenario_seams::db_image_upgrade(image) {
        return Some(to);
    }
    (image == LEGACY_DB_IMAGE).then(|| DB_IMAGE.to_string())
}

/// Seams for the real-Docker scenario tests (umbrella DECISIONS 0528), compiled
/// only with the `scenario-seams` feature, which nothing but this crate's own
/// tests turns on (its dev-dependency on itself): the CLI and the app never
/// have it.
#[cfg(feature = "scenario-seams")]
pub mod scenario_seams {
    use std::sync::Mutex;

    /// Only scenario images may stand in.
    const PREFIX: &str = "atelier-scn-";

    static DB_MOVE: Mutex<Option<(String, String)>> = Mutex::new(None);

    /// While held, [`super::db_image_upgrade`] also moves `legacy` to `current`,
    /// as it moves [`super::LEGACY_DB_IMAGE`] to [`super::DB_IMAGE`]. A
    /// scenario can't pull or tag the real pgvector images, so it moves a site
    /// between two images it built and serves from its own registry; the rest of
    /// the move (the download, the `compose.yaml` rewrite, the recreate) is the
    /// product's. Both names must be scenario images.
    #[must_use = "the stand-in ends when the guard drops"]
    pub fn stand_in_db_move(legacy: &str, current: &str) -> DbMove {
        assert!(
            legacy.contains(PREFIX) && current.contains(PREFIX),
            "only scenario images stand in for the db move: {legacy:?} -> {current:?}"
        );
        *DB_MOVE.lock().unwrap_or_else(|p| p.into_inner()) =
            Some((legacy.to_string(), current.to_string()));
        DbMove(())
    }

    /// Ends the stand-in on drop.
    pub struct DbMove(());

    impl Drop for DbMove {
        fn drop(&mut self) {
            *DB_MOVE.lock().unwrap_or_else(|p| p.into_inner()) = None;
        }
    }

    pub(super) fn db_image_upgrade(image: &str) -> Option<String> {
        let held = DB_MOVE.lock().unwrap_or_else(|p| p.into_inner());
        held.as_ref()
            .filter(|(legacy, _)| legacy == image)
            .map(|(_, current)| current.clone())
    }
}

/// The Compose stack written into the stack directory. Kept byte-for-byte in
/// step with the `cat > compose.yaml` heredoc in `docker/install.sh`: the slim
/// runtime topology (edge + app + db, no build context, no updater sidecar).
///
/// `edge` (nginx) is the only published port: it serves a frozen snapshot to
/// anonymous visitors without touching PHP and proxies everything else to `app`
/// (cms DECISIONS 0416, Phase 3). Its rule lives in [`EDGE_CONF_TEMPLATE`].
pub const COMPOSE_TEMPLATE: &str = r#"name: atelier
# Docker keeps container logs for ever unless told otherwise.
x-logging: &logging
  driver: json-file
  options:
    max-size: "10m"
    max-file: "5"
services:
  db:
    image: pgvector/pgvector:pg16-trixie
    environment:
      POSTGRES_DB: aincient
      POSTGRES_USER: aincient
      POSTGRES_PASSWORD: ${DB_PASSWORD:-aincient}
    volumes:
      - db-data:/var/lib/postgresql/data
    healthcheck:
      test: ["CMD-SHELL", "pg_isready -U aincient -d aincient"]
      interval: 10s
      retries: 10
    logging: *logging
    restart: unless-stopped
  app:
    image: ${AINCIENT_IMAGE:-ghcr.io/aincient-labs/atelier-cms:latest}
    depends_on:
      db:
        condition: service_healthy
    environment:
      DATABASE_URL: pgsql://aincient:${DB_PASSWORD:-aincient}@db/aincient
      HASH_SALT: ${HASH_SALT:?set HASH_SALT in .env}
      AINCIENT_TRUSTED_HOSTS: ${AINCIENT_TRUSTED_HOSTS:-}
      AINCIENT_ADMIN_PASS: ${ADMIN_PASS:-}
      AINCIENT_REVERSE_PROXY: "1"
    volumes:
      - files:/opt/drupal/web/sites/default/files
      - private:/opt/drupal/private
    logging: *logging
    restart: unless-stopped
  edge:
    image: nginx:1.30-alpine-slim
    depends_on:
      - app
    ports:
      - "${HTTP_PORT:-41221}:80"
    volumes:
      - ./edge.conf:/etc/nginx/conf.d/default.conf:ro
      - private:/srv/private:ro
    logging: *logging
    restart: unless-stopped
volumes:
  db-data:
  files:
  private:
"#;

/// The nginx rule the `edge` service mounts, written next to `compose.yaml` as
/// `edge.conf`. Byte-for-byte the cms repo's `docker/edge.conf` (and the
/// `install.sh` heredoc); the template's own comments explain the rule.
pub const EDGE_CONF_TEMPLATE: &str = r#"# Atelier edge — the appliance's only published port (DECISIONS 0416, Phase 3).
#
# Frozen (private/frozen/current -> a snapshot): an anonymous GET/HEAD for a path
# the snapshot has is answered here from disk — PHP never runs for visitors — and
# a path the snapshot lacks gets the snapshot's own 404 page with a real 404,
# unless the snapshot marks it as a moved page's old address: then Drupal answers
# its redirect from the snapshot's own map (DECISIONS 0556), or, when `app` is
# down, the snapshot's refresh page for it.
# Live (no symlink): everything proxies to `app`. Always proxied, frozen or not:
# a request carrying a Drupal session cookie, a console/Drupal-owned path, a
# non-GET method, dotfiles (the snapshot marker) and PHP-looking paths.
# The Apache vhost in Dockerfile and the DDEV nginx config carry the same rule as
# the in-container fallback; keep the three in step.

# Docker's embedded DNS, re-resolved often: the updater recreates `app` with a
# new address and nginx must follow without a reload.
resolver 127.0.0.11 valid=5s ipv6=off;

map $http_cookie $frz_cookie {
    default 0;
    "~*(^|;\s*)S?SESS[0-9a-f]+=" 1;
}
map $uri $frz_path {
    default 0;
    "~*^/(atelier|user|api|session|admin|system)(/|$)" 1;
    "~(^|/)\." 1;
    "~*\.ph(p[0-9]?|tml|ar)$" 1;
}
map $request_method $frz_method {
    default 1;
    GET 0;
    HEAD 0;
}
# Any 1 = bypass the snapshot: a root that never exists sends try_files to @miss.
map "$frz_cookie$frz_path$frz_method" $frz_root {
    default /srv/private/frozen/current;
    "~1" /nonexistent/frozen-bypass;
}
# Behind an outer TLS terminator, pass its scheme on; otherwise report our own.
map $http_x_forwarded_proto $edge_proto {
    default $http_x_forwarded_proto;
    "" $scheme;
}
# HSTS only for a request that arrived over TLS (an outer terminator, or a
# direct https listener). Keyed on $edge_proto, the scheme already forwarded to
# Drupal, so the two never disagree. An empty value is not sent; a browser
# ignores HSTS received over plain http, so a client spoofing the header gains
# nothing.
map $edge_proto $hsts {
    default "";
    https "max-age=31536000";
}

proxy_http_version 1.1;
proxy_set_header Host $http_host;
proxy_set_header X-Real-IP $remote_addr;
proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
proxy_set_header X-Forwarded-Proto $edge_proto;
proxy_set_header Connection "";
# A console turn runs the agent loop inline: match Apache's Timeout / PHP's 600s.
proxy_read_timeout 600s;
proxy_send_timeout 600s;
# Console responses stream; never hold them back.
proxy_buffering off;
# PHP enforces its own upload limits.
client_max_body_size 0;

server {
    listen 80 default_server;
    server_name _;
    absolute_redirect off;

    # Baseline security headers, on every response (`always`: error pages too).
    # nginx drops server-level add_header in any location that has one of its
    # own, so `location /` and `@updating` repeat this block verbatim; keep the
    # three copies in step. @miss has none of its own and inherits it.
    # Only the site's own pages may ask for the microphone (dictation in the
    # console), and the browser still asks the person.
    add_header X-Content-Type-Options nosniff always;
    add_header Referrer-Policy strict-origin-when-cross-origin always;
    add_header X-Frame-Options SAMEORIGIN always;
    add_header Permissions-Policy "camera=(), microphone=(self), geolocation=(), payment=()" always;
    add_header Strict-Transport-Security $hsts always;

    gzip on;
    gzip_vary on;
    gzip_types text/css text/plain text/xml application/xml application/javascript application/json image/svg+xml;

    location / {
        root $frz_root;
        add_header X-Atelier-Served frozen;
        add_header Cache-Control "public, max-age=300, stale-while-revalidate=86400";
        add_header X-Content-Type-Options nosniff always;
        add_header Referrer-Policy strict-origin-when-cross-origin always;
        add_header X-Frame-Options SAMEORIGIN always;
        add_header Permissions-Policy "camera=(), microphone=(self), geolocation=(), payment=()" always;
        add_header Strict-Transport-Security $hsts always;
        # An old address the snapshot marks as moved (a bypassed request's
        # root never exists, so this never matches Live or a logged-in visit).
        error_page 418 = @moved;
        # @moved's own error_page (app down) is a second redirect; nginx
        # allows it only when the FIRST location (this one) says so.
        recursive_error_pages on;
        if (-f $document_root/.atelier-moved$uri/index.html) {
            return 418;
        }
        try_files $uri/index.html $uri @miss;
    }

    # Frozen, old address: only a redirect can come back. The address goes as
    # the raw request URI (never the decoded one: no header injection), the
    # visitor's cookies do not go at all. Redefining one proxy_set_header drops
    # the inherited ones, so all are repeated.
    location @moved {
        set $moved http://app:80/atelier/moved-address;
        proxy_set_header Host $http_host;
        proxy_set_header X-Real-IP $remote_addr;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $edge_proto;
        proxy_set_header Connection "";
        proxy_set_header Cookie "";
        proxy_set_header X-Atelier-Old-Address $request_uri;
        proxy_pass $moved;
        proxy_hide_header X-Content-Type-Options;
        proxy_hide_header X-Frame-Options;
        error_page 502 503 504 = @moved_page;
    }

    # `app` is down (lockdown, an upgrade): the refresh page frozen for it.
    location @moved_page {
        root $frz_root;
        try_files /.atelier-moved$uri/index.html =404;
    }

    # Nothing in the frozen tree: the request was bypassed, we are Live, or the
    # snapshot lacks the path.
    location @miss {
        root $frz_root;
        # Frozen: sealed. The snapshot's own 404 page, status 404, no PHP.
        error_page 404 /404.html;
        if (-f $document_root/404.html) {
            return 404;
        }
        # Live or bypassed: Drupal. A variable target is resolved per request.
        set $app http://app:80;
        proxy_pass $app;
        # Drupal sends the same two (core FinishResponseSubscriber); the edge's
        # copies are the only ones, so drop the upstream's.
        proxy_hide_header X-Content-Type-Options;
        proxy_hide_header X-Frame-Options;
        # `=`: answer with @updating's own 503, not the upstream's 502.
        error_page 502 503 504 = @updating;
    }

    # `app` is restarting (an upgrade converging) or not up yet.
    location @updating {
        default_type text/html;
        add_header Retry-After 5 always;
        add_header Cache-Control "no-store" always;
        add_header X-Content-Type-Options nosniff always;
        add_header Referrer-Policy strict-origin-when-cross-origin always;
        add_header X-Frame-Options SAMEORIGIN always;
        add_header Permissions-Policy "camera=(), microphone=(self), geolocation=(), payment=()" always;
        add_header Strict-Transport-Security $hsts always;
        return 503 "<!doctype html><html lang='en'><head><meta charset='utf-8'><meta name='viewport' content='width=device-width,initial-scale=1'><meta http-equiv='refresh' content='5'><title>Atelier is starting</title><style>:root{color-scheme:light dark;--paper:#FFFFFF;--ink:#0D0D0D;--grey:#636363}@media (prefers-color-scheme:dark){:root{--paper:#121110;--ink:#F2F0EC;--grey:#A39E96}}body{margin:0;min-height:100vh;display:flex;align-items:center;justify-content:center;padding:0 16px;background:var(--paper);color:var(--ink);font:400 16px/1.55 'IBM Plex Sans','Helvetica Neue',Arial,sans-serif}main{width:100%;max-width:30rem;border-top:1px solid var(--ink);padding-top:1.5rem}svg{display:block;width:40px;height:40px;margin-bottom:1.25rem}h1{margin:0 0 .75rem;font-size:1.75rem;font-weight:500;line-height:1.1;letter-spacing:-0.02em}p{margin:0;color:var(--grey)}</style></head><body><main><svg viewBox='-9 -9 128.72 128.72' aria-hidden='true'><path d='M65.328 5.665 L5.562 105.298 L45.635 105.358 L105.299 5.562 Z' fill='#C2452A'/><path d='M56.151 30.981 L52.559 30.981 L34.183 77.371 L28.978 79.098 L28.978 80.143 L43.042 80.143 L43.042 79.098 L36.711 77.474 L42.648 62.220 L59.988 62.220 L64.826 73.258 L70.629 63.552 Z M43.539 59.929 L50.803 41.264 L58.984 59.929 Z' fill='#FFFFFF' fill-rule='evenodd'/><path d='M-0.44 19.56 V-0.44 H19.56 M111.30 91.30 V111.30 H91.30' fill='none' stroke='currentColor' stroke-width='4' stroke-linecap='square'/></svg><h1>Atelier is starting</h1><p>The site is updating or has just been started. This page reloads by itself every few seconds.</p></main></body></html>";
    }
}
"#;

/// Every `edge.conf` an earlier manager (or `install.sh`) shipped, byte for byte.
/// A stack still holding one of these was never hand-edited, so it is upgraded to
/// [`EDGE_CONF_TEMPLATE`] silently ([`Stack::refresh_shipped_edge_conf`]) instead
/// of earning doctor's "written by an older manager" warning. When the template
/// changes, add the outgoing text here as `templates/edge-<first version>.conf`.
pub const SUPERSEDED_EDGE_CONF_TEMPLATES: &[&str] = &[
    include_str!("../templates/edge-0.10.0.conf"),
    include_str!("../templates/edge-0.14.0.conf"),
    include_str!("../templates/edge-0.15.0.conf"),
    include_str!("../templates/edge-0.18.0.conf"),
];

/// True for the current edge template or any superseded shipped one.
fn is_shipped_edge_conf(s: &str) -> bool {
    s == EDGE_CONF_TEMPLATE || SUPERSEDED_EDGE_CONF_TEMPLATES.contains(&s)
}

/// Every `compose.yaml` an earlier manager (or `install.sh`) shipped, as the
/// release that first wrote it had it. [`Stack::refresh_shipped_compose`]
/// rewrites a stack still holding one to [`COMPOSE_TEMPLATE`]. When the
/// template changes, add the outgoing text here as
/// `templates/compose-<first version>.yaml`. Templates before 0.14.1 differ from
/// it only in their `db` / `edge` image lines, which the refresh carries over
/// (those move on their own migrations), so they need no entry.
pub const SUPERSEDED_COMPOSE_TEMPLATES: &[&str] = &[
    include_str!("../templates/compose-0.14.1.yaml"),
    include_str!("../templates/compose-0.17.0.yaml"),
];

/// The `compose.yaml` shipped before 0.10.0: no `edge`, `app` publishes the
/// port itself, and `db` has no restart policy, so a Docker restart left it
/// stopped under a running app (First Contact, 2026-12-28).
pub const COMPOSE_BEFORE_EDGE: &str = include_str!("../templates/compose-0.4.0.yaml");

/// The `app` image defaults [`COMPOSE_BEFORE_EDGE`] was shipped with (0.4.0,
/// 0.2.1, 0.1.0): the only line its versions differ in besides `db`'s image.
const APP_IMAGES_BEFORE_EDGE: [&str; 3] = [
    "${AINCIENT_IMAGE:-ghcr.io/aincient-labs/atelier-cms:latest}",
    "${AINCIENT_IMAGE:-ghcr.io/aincient-labs/atelier-cms:edge}",
    "${AINCIENT_IMAGE:-ghcr.io/aincient-labs/atelier:edge}",
];

/// `current` with `db`'s restart policy added, when it is a
/// [`COMPOSE_BEFORE_EDGE`] as shipped (whatever `db` image it runs now).
/// Nothing else moves: giving such a site an `edge` is the checkup's repair,
/// which asks first.
fn before_edge_with_db_restart(current: &str, db: &str, app: &str) -> Option<String> {
    let shipped = COMPOSE_BEFORE_EDGE
        .replace(
            &format!("    image: {DB_IMAGE}\n"),
            &format!("    image: {db}\n"),
        )
        .replace(APP_IMAGES_BEFORE_EDGE[0], app);
    (APP_IMAGES_BEFORE_EDGE.contains(&app) && shipped == current)
        .then(|| current.replacen("\n  app:\n", "\n    restart: unless-stopped\n  app:\n", 1))
}

/// True for the current compose template or a superseded shipped one, exactly
/// as shipped (the same rule as [`is_shipped_edge_conf`]).
fn is_shipped_compose(s: &str) -> bool {
    s == COMPOSE_TEMPLATE || SUPERSEDED_COMPOSE_TEMPLATES.contains(&s)
}

/// `template` with its `db` and `edge` images swapped for `db` and `edge`.
fn compose_with_images(template: &str, db: &str, edge: &str) -> String {
    template
        .replace(
            &format!("    image: {DB_IMAGE}\n"),
            &format!("    image: {db}\n"),
        )
        .replace(
            &format!("    image: {EDGE_IMAGE}\n"),
            &format!("    image: {edge}\n"),
        )
}

/// The `compose.yaml` to write over `current`, when `current` is a superseded
/// shipped template (with whatever `db` / `edge` images it runs now): the
/// current template with those same images. One from before `edge` only gains
/// `db`'s restart policy. `None` for anything else — the
/// current template, a hand-edited file, one with more or fewer services.
fn refreshed_compose(current: &str) -> Option<String> {
    let images: Vec<&str> = current
        .lines()
        .filter_map(|l| l.strip_prefix("    image: "))
        .collect();
    let (db, edge) = match images.as_slice() {
        [db, _app, edge] => (db, edge),
        [db, app] => return before_edge_with_db_restart(current, db, app),
        _ => return None,
    };
    SUPERSEDED_COMPOSE_TEMPLATES
        .iter()
        .any(|t| compose_with_images(t, db, edge) == current)
        .then(|| compose_with_images(COMPOSE_TEMPLATE, db, edge))
}

/// The file in a stack directory holding the site's identity (m2-6, D-04).
pub const SITE_ID_FILE: &str = "site-id";

/// The marker an owner's own wipe (`app down --wipe`, "Remove and erase")
/// leaves in a stack directory: the database volume is gone on purpose, so the
/// next start sets up a fresh site instead of refusing as if it were lost. It
/// goes once the database volume exists again.
pub const DATABASE_WIPED_FILE: &str = ".database-wiped";

/// Where a stepped update keeps the image its route ends on while it walks the
/// hops: each hop rewrites `.env` to the version it lands on, so without this a
/// route that stopped halfway would leave the site pinned to a waypoint, and
/// the next update would see nothing newer than it. Written before the first
/// hop, removed once the final one answers.
pub const UPDATE_TARGET_FILE: &str = ".update-target";

/// Whether `id` looks like an identity [`new_site_id`] makes: a lowercase
/// 8-4-4-4-12 hex UUID.
pub fn is_site_id(id: &str) -> bool {
    let groups: Vec<&str> = id.split('-').collect();
    groups.len() == 5
        && groups
            .iter()
            .zip([8, 4, 4, 4, 12])
            .all(|(g, n)| g.len() == n && g.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')))
}

/// A fresh random (v4) UUID.
pub fn new_site_id() -> Result<String> {
    let mut b = [0u8; 16];
    getrandom::getrandom(&mut b).map_err(|e| anyhow::anyhow!("OS RNG unavailable: {e}"))?;
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let hex: String = b.iter().map(|x| format!("{x:02x}")).collect();
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    ))
}

/// A located appliance stack directory.
///
/// `slug` / `label` / `project` are set when the directory is a registered site
/// in the sites registry (see [`crate::sites`]); all three are `None` for an
/// unregistered home, which keeps today's derived project name.
#[derive(Debug, Clone)]
pub struct Stack {
    pub home: PathBuf,
    /// The site's registry slug, when registered.
    pub slug: Option<String>,
    /// The site's human label, when registered.
    pub label: Option<String>,
    /// The **pinned** Compose project, when registered. Never re-derived: a
    /// relabel must not move the site off its volumes.
    pub project: Option<String>,
}

/// What [`Stack::ensure_scaffold`] did that its caller may need to act on.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Scaffolded {
    /// An untouched older shipped `edge.conf` was replaced with the current one.
    pub edge_conf_refreshed: bool,
    /// A fresh `.env` was written while Docker reported this stack's database
    /// volume already exists, so no `DB_PASSWORD` was generated.
    pub existing_db_without_env: bool,
}

impl Scaffolded {
    /// The line to show the user, if any: a database found without its `.env`
    /// may need its old `DB_PASSWORD` back.
    pub fn notice(&self, stack: &Stack) -> Option<String> {
        self.existing_db_without_env.then(|| {
            format!(
                "Found an existing database for this site but no .env, so a new one was \
                 written. If the database was created with a generated database password, \
                 restore DB_PASSWORD in {} from your backup, or reset it \
                 ({DB_PASSWORD_RECOVERY_URL}). Databases from older versions keep working.",
                stack.env_path().display()
            )
        })
    }
}

/// How to get a site back to its database when `.env` (and with it the
/// generated `DB_PASSWORD`) is lost.
pub const DB_PASSWORD_RECOVERY_URL: &str =
    "https://aincient-labs.com/docs/hardening#if-you-lose-env";

/// Options for scaffolding a fresh stack.
#[derive(Debug, Default, Clone)]
pub struct InstallOptions {
    /// Override image tag (defaults to [`DEFAULT_IMAGE`]).
    pub image: Option<String>,
    /// Override console port (defaults to [`DEFAULT_PORT`]).
    pub http_port: Option<u16>,
}

impl Stack {
    /// An unregistered stack at `home` — its project is derived from the
    /// directory name, exactly as before the registry existed.
    pub fn at(home: impl Into<PathBuf>) -> Self {
        Self {
            home: home.into(),
            slug: None,
            label: None,
            project: None,
        }
    }

    /// Resolve the stack: `ATELIER_HOME` > the registry's active site >
    /// `~/.atelier`. With no registry on disk this is exactly the historical
    /// `ATELIER_HOME`-else-`~/.atelier` behaviour.
    pub fn locate() -> Result<Self> {
        Self::locate_site(None)
    }

    /// [`locate`](Self::locate) with an explicit `--site <slug>`, which outranks
    /// everything (see [`crate::sites::resolve`]).
    pub fn locate_site(site: Option<&str>) -> Result<Self> {
        Ok(crate::sites::locate(site)?.into_stack())
    }

    pub fn compose_path(&self) -> PathBuf {
        self.home.join("compose.yaml")
    }

    /// The nginx rule the `edge` service mounts (see [`EDGE_CONF_TEMPLATE`]).
    pub fn edge_conf_path(&self) -> PathBuf {
        self.home.join("edge.conf")
    }

    /// True when both stack files are exactly this manager's templates, or an
    /// untouched superseded one the next start or update refreshes. False for a
    /// stack laid down by an older manager (pre-`edge`) or hand-edited —
    /// `doctor` reports it and `--fix` rewrites them (keeping the originals).
    pub fn stack_files_current(&self) -> bool {
        std::fs::read_to_string(self.compose_path())
            .ok()
            .is_some_and(|s| is_shipped_compose(&s))
            && std::fs::read_to_string(self.edge_conf_path())
                .ok()
                .is_some_and(|s| is_shipped_edge_conf(&s))
    }

    /// Replace an `edge.conf` that is exactly a superseded shipped template with
    /// the current one. Anything else (current, hand-edited, missing) is left
    /// alone. Returns whether the file changed, so the caller can reload `edge`.
    pub fn refresh_shipped_edge_conf(&self) -> Result<bool> {
        let path = self.edge_conf_path();
        let Ok(current) = std::fs::read_to_string(&path) else {
            return Ok(false);
        };
        if !SUPERSEDED_EDGE_CONF_TEMPLATES.contains(&current.as_str()) {
            return Ok(false);
        }
        // scenario: none — refreshing a superseded edge.conf; no scenario ships an old edge.conf
        std::fs::write(&path, EDGE_CONF_TEMPLATE)
            .with_context(|| format!("could not write {}", path.display()))?;
        Ok(true)
    }

    /// Replace a `compose.yaml` that is a superseded shipped template (see
    /// [`SUPERSEDED_COMPOSE_TEMPLATES`]) with the current one, keeping its `db`
    /// and `edge` images. Anything else is left alone. Returns whether the file
    /// changed: the containers only take it on their next `up`.
    pub fn refresh_shipped_compose(&self) -> Result<bool> {
        let path = self.compose_path();
        let Ok(current) = std::fs::read_to_string(&path) else {
            return Ok(false);
        };
        let Some(refreshed) = refreshed_compose(&current) else {
            return Ok(false);
        };
        // scenario: start_after_the_shared_tag_moved_keeps_the_sites_image
        std::fs::write(&path, refreshed)
            .with_context(|| format!("could not write {}", path.display()))?;
        Ok(true)
    }

    /// The Docker Compose **project name** for this stack — the namespace its
    /// containers, volumes and network live under.
    ///
    /// Derived from the stack directory so that a custom `ATELIER_HOME` gets a
    /// genuinely independent set of containers/volumes (compose otherwise keys
    /// everything off the project name, and the on-disk `compose.yaml` pins a
    /// literal `name: atelier` — so without an explicit `-p` two homes would
    /// silently share one appliance). The canonical `~/.atelier` sanitizes to
    /// `atelier`, matching the template's `name:`, so existing installs keep the
    /// exact same containers and volumes — this is backward compatible.
    ///
    /// A registered site returns its **pinned** project instead (registry sites
    /// are `atelier-<slug>`; the adopted `~/.atelier` stays `atelier`).
    pub fn project_name(&self) -> String {
        if let Some(project) = &self.project {
            return project.clone();
        }
        let base = self
            .home
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("atelier");
        // Compose project names allow only [a-z0-9_-] and must start with an
        // alphanumeric. Lowercase, map anything else to '-', then trim leading
        // separators (so `.atelier` → `atelier`).
        let mapped: String = base
            .to_lowercase()
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '-'
                }
            })
            .collect();
        let trimmed = mapped.trim_start_matches(|c: char| !c.is_ascii_alphanumeric());
        if trimmed.is_empty() {
            "atelier".to_string()
        } else {
            trimmed.to_string()
        }
    }

    pub fn env_path(&self) -> PathBuf {
        self.home.join(".env")
    }

    pub fn backups_dir(&self) -> PathBuf {
        self.home.join("backups")
    }

    /// Where this site's identity lives: `<home>/site-id` (m2-6, D-04).
    pub fn site_id_path(&self) -> PathBuf {
        self.home.join(SITE_ID_FILE)
    }

    /// This site's identity, if it has one yet: a random UUID minted on its
    /// first backup and kept beside its `.env`. Not Drupal's `system.site`
    /// uuid — every appliance installs from the same `config/sync`, so they
    /// all share that one.
    pub fn site_id(&self) -> Option<String> {
        let raw = std::fs::read_to_string(self.site_id_path()).ok()?;
        let id = raw.trim();
        is_site_id(id).then(|| id.to_string())
    }

    /// Where the owner's-wipe marker lives: `<home>/.database-wiped`.
    pub fn database_wiped_path(&self) -> PathBuf {
        self.home.join(DATABASE_WIPED_FILE)
    }

    /// Where an unfinished update's final image is kept:
    /// `<home>/.update-target` ([`UPDATE_TARGET_FILE`]).
    pub fn update_target_path(&self) -> PathBuf {
        self.home.join(UPDATE_TARGET_FILE)
    }

    /// The image an unfinished stepped update is heading for, when one stopped
    /// before its last hop answered. `None` when no update is under way.
    pub fn update_target(&self) -> Option<String> {
        let raw = std::fs::read_to_string(self.update_target_path()).ok()?;
        let image = raw.trim();
        (!image.is_empty()).then(|| image.to_string())
    }

    /// Record the image a stepped update is heading for, before its first hop.
    pub fn set_update_target(&self, image: &str) -> Result<()> {
        let path = self.update_target_path();
        // scenario: none — a stepped (multi-hop) update; no scenario has hops
        std::fs::write(&path, format!("{image}\n"))
            .with_context(|| format!("could not write {}", path.display()))
    }

    /// The route is finished (or abandoned for another channel): forget it.
    /// Best effort: a leftover only makes the next update head for it again.
    pub fn clear_update_target(&self) {
        // scenario: update_applies_changed_settings_on_the_same_image_without_a_backup, update_of_a_running_site_whose_backup_fails_is_refused_then_proceeds_without_a_backup
        let _ = std::fs::remove_file(self.update_target_path());
    }

    /// Whether the owner wiped this site's database on purpose and it hasn't
    /// been started again since (see [`DATABASE_WIPED_FILE`]).
    pub fn database_wiped(&self) -> bool {
        self.database_wiped_path().is_file()
    }

    /// [`site_id`](Self::site_id), minting and saving one when there is none.
    pub fn ensure_site_id(&self) -> Result<String> {
        if let Some(id) = self.site_id() {
            return Ok(id);
        }
        let id = new_site_id()?;
        std::fs::create_dir_all(&self.home)
            .with_context(|| format!("could not create {}", self.home.display()))?;
        let path = self.site_id_path();
        let tmp = self
            .home
            .join(format!(".{SITE_ID_FILE}.tmp-{}", std::process::id()));
        // scenario: start_reconnects_a_db_the_stale_endpoint_clear_left_without_networks, checkup_names_a_detached_db_and_start_reconnects_it
        std::fs::write(&tmp, format!("{id}\n"))
            .with_context(|| format!("could not write {}", tmp.display()))?;
        // scenario: start_reconnects_a_db_the_stale_endpoint_clear_left_without_networks, checkup_names_a_detached_db_and_start_reconnects_it
        if let Err(e) = std::fs::rename(&tmp, &path) {
            // scenario: none — cleanup after a failed site-id rename; not reached
            let _ = std::fs::remove_file(&tmp);
            return Err(e).with_context(|| format!("could not write {}", path.display()));
        }
        Ok(id)
    }

    /// How to name this site in a message: `Label (slug)`, else its folder.
    pub fn display_name(&self) -> String {
        match (&self.label, &self.slug) {
            (Some(label), Some(slug)) if label != slug => format!("{label} ({slug})"),
            (_, Some(slug)) => slug.clone(),
            _ => self.home.display().to_string(),
        }
    }

    /// True once a `compose.yaml` exists — i.e. the stack has been laid down.
    pub fn exists(&self) -> bool {
        self.compose_path().is_file()
    }

    /// Parse the `.env` into key/value pairs. Missing file → empty map.
    pub fn read_env(&self) -> BTreeMap<String, String> {
        let mut map = BTreeMap::new();
        let Ok(text) = std::fs::read_to_string(self.env_path()) else {
            return map;
        };
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some((k, v)) = line.split_once('=') {
                map.insert(k.trim().to_string(), v.trim().to_string());
            }
        }
        map
    }

    pub fn env_get(&self, key: &str) -> Option<String> {
        self.read_env().get(key).cloned().filter(|v| !v.is_empty())
    }

    pub fn http_port(&self) -> u16 {
        self.env_get("HTTP_PORT")
            .and_then(|v| v.parse().ok())
            .unwrap_or(DEFAULT_PORT)
    }

    /// URL of the Atelier **console** (the chat workspace at `/atelier`), not the
    /// bare site root — this is what "open console" should land on.
    pub fn console_url(&self) -> String {
        format!("http://localhost:{}/atelier", self.http_port())
    }

    /// URL of Drupal's login form. "Login" sends the operator straight here to
    /// sign in themselves — the manager never displays the admin password.
    pub fn login_url(&self) -> String {
        format!("http://localhost:{}/user/login", self.http_port())
    }

    /// URL of the public site root — the front page a visitor sees, as opposed
    /// to the console at `/atelier`. Anonymous-viewable, so "View my site" lands
    /// here with no login wall.
    pub fn site_url(&self) -> String {
        format!("http://localhost:{}", self.http_port())
    }

    pub fn image(&self) -> String {
        self.env_get("AINCIENT_IMAGE")
            .unwrap_or_else(|| DEFAULT_IMAGE.to_string())
    }

    /// Which channel this install is actually on — derived from the image, which
    /// is the only thing Docker obeys. [`CHANNEL_KEY`] is never consulted here:
    /// it records a *choice*, and a hand-edited `AINCIENT_IMAGE` must win over a
    /// stale marker rather than be contradicted by it.
    pub fn channel(&self) -> Channel {
        Channel::of_image(&self.image())
    }

    /// The channel the operator explicitly chose, if they ever did — `None` on an
    /// install that predates channels or was never switched.
    pub fn chosen_channel(&self) -> Option<Channel> {
        self.env_get(CHANNEL_KEY).and_then(|v| Channel::parse(&v))
    }

    /// Point the stack at a channel's tag and record the choice. Returns the image
    /// now configured.
    ///
    /// Writing `.env` is the whole of it — the image only actually changes on the
    /// next pull, which is why callers follow this with an update rather than
    /// claiming the switch already happened.
    pub fn set_channel(&self, channel: Channel) -> Result<String> {
        let image = channel
            .image()
            .context("`pinned` isn't a channel you can switch to — name an image instead")?;
        let mut env = self.read_env();
        env.insert("AINCIENT_IMAGE".to_string(), image.clone());
        env.insert(CHANNEL_KEY.to_string(), channel.name().to_string());
        self.write_env(&env)?;
        Ok(image)
    }

    /// Point the stack at one exact image, WITHOUT recording a channel choice.
    ///
    /// This is how a stepped upgrade walks its waypoints: each hop runs a specific
    /// `:vX.Y.Z` tag, which by [`Channel::of_image`] reads as `pinned`. Writing
    /// [`CHANNEL_KEY`] here would turn a transient hop into a permanent decision —
    /// the operator would come out of a routine update pinned to a version tag,
    /// receiving no further releases, because a step on the way was mistaken for a
    /// destination. The chosen channel is a fact about the operator, not about
    /// which image happens to be running mid-route.
    pub fn set_image(&self, image: &str) -> Result<()> {
        let mut env = self.read_env();
        env.insert("AINCIENT_IMAGE".to_string(), image.to_string());
        self.write_env(&env)
    }

    /// Move an install that never chose a channel off the old `:edge` default and
    /// onto stable, once. Returns `Some((from, to))` if it moved anything.
    ///
    /// Before there were releases to point at, `:edge` *was* the default, so every
    /// install made in that era is following unreleased builds without ever having
    /// asked to. Flipping [`DEFAULT_IMAGE`] alone wouldn't reach them: the tag was
    /// baked into their `.env` at install time and nothing re-reads the default.
    ///
    /// The guard is [`CHANNEL_KEY`] plus an exact match on [`LEGACY_DEFAULT_IMAGE`]:
    /// a marker means the operator picked this channel and must be left alone, and
    /// any other image (a version tag, a fork, a local build) is a decision too.
    /// The migration writes the marker itself, so it can only ever fire once and a
    /// deliberate move back to edge afterwards sticks.
    pub fn migrate_default_channel(&self) -> Result<Option<(String, String)>> {
        if !self.pending_default_channel_migration() {
            return Ok(None);
        }
        let to = self.set_channel(Channel::Stable)?;
        Ok(Some((LEGACY_DEFAULT_IMAGE.to_string(), to)))
    }

    /// Move an install off the retired [`LEGACY_IMAGE_REPO`] and onto [`IMAGE_REPO`],
    /// keeping its tag. Returns `Some((from, to))` if it rewrote anything.
    ///
    /// Unlike [`migrate_default_channel`](Self::migrate_default_channel) this is
    /// **not** guarded by [`CHANNEL_KEY`], and that asymmetry is the whole design: a
    /// channel is a preference, so a recorded choice must be respected, but a
    /// repository that no longer answers is a dead pointer — there is no intent in it
    /// worth preserving, and leaving it in place only preserves the failure. It
    /// deliberately writes through [`set_image`](Self::set_image) rather than
    /// `set_channel`, because renaming a repository decides nothing about which
    /// channel the operator follows.
    ///
    /// Idempotent by construction: once rewritten the reference no longer matches, so
    /// this can only fire once per install.
    pub fn migrate_image_repo(&self) -> Result<Option<(String, String)>> {
        let Some((from, to)) = self.pending_image_repo_migration() else {
            return Ok(None);
        };
        self.set_image(&to)?;
        Ok(Some((from, to)))
    }

    /// Whether [`migrate_image_repo`](Self::migrate_image_repo) would rewrite this
    /// install, and to what — asked separately for the same reason as the channel
    /// migration's counterpart.
    pub fn pending_image_repo_migration(&self) -> Option<(String, String)> {
        if !self.exists() {
            return None;
        }
        let from = self.env_get("AINCIENT_IMAGE")?;
        rename_legacy_repo(&from).map(|to| (from, to))
    }

    /// Move the `edge` service off an nginx line that no longer receives security
    /// fixes, onto [`EDGE_IMAGE`]. Returns `Some((from, to))` if it rewrote anything.
    ///
    /// Rewrites that one `image:` line in place rather than re-scaffolding, so a
    /// hand-edited `compose.yaml` keeps its edits. Unguarded for the same reason as
    /// [`migrate_image_repo`](Self::migrate_image_repo): nobody chose an unpatched
    /// web server. Idempotent: once rewritten the line no longer matches.
    pub fn migrate_edge_image(&self) -> Result<Option<(String, String)>> {
        let Some((from, to)) = self.pending_edge_image_migration() else {
            return Ok(None);
        };
        self.rewrite_image_line(&from, &to)?;
        Ok(Some((from, to)))
    }

    /// Rewrite every `image: <from>` line of `compose.yaml` to `<to>` in place, so a
    /// hand-edited file keeps its edits.
    fn rewrite_image_line(&self, from: &str, to: &str) -> Result<()> {
        let path = self.compose_path();
        let compose = std::fs::read_to_string(&path)
            .with_context(|| format!("could not read {}", path.display()))?;
        let rewritten: String = compose
            .split_inclusive('\n')
            .map(|line| match line.trim_start().strip_prefix("image:") {
                Some(value) if value.trim() == from => line.replacen(from, to, 1),
                _ => line.to_string(),
            })
            .collect();
        // scenario: update_moves_the_db_image_once_it_downloads_and_keeps_the_data
        std::fs::write(&path, rewritten)
            .with_context(|| format!("could not write {}", path.display()))
    }

    /// Move the `db` service off the bookworm image onto [`DB_IMAGE`]. Returns
    /// `Some((from, to))` if it rewrote anything; idempotent like the edge move.
    ///
    /// NOT called from the legacy repairs that run before every pull: the new
    /// image's glibc sorts text differently, and only an app image whose converge
    /// rebuilds indexes on a collation change may start against it. The caller
    /// (`ops::move_db_image`) checks that in the running container first.
    pub fn migrate_db_image(&self) -> Result<Option<(String, String)>> {
        let Some((from, to)) = self.pending_db_image_migration() else {
            return Ok(None);
        };
        self.rewrite_image_line(&from, &to)?;
        Ok(Some((from, to)))
    }

    /// Whether [`migrate_db_image`](Self::migrate_db_image) would rewrite this
    /// install, and to what.
    pub fn pending_db_image_migration(&self) -> Option<(String, String)> {
        let compose = std::fs::read_to_string(self.compose_path()).ok()?;
        compose.lines().find_map(|line| {
            let from = line.trim_start().strip_prefix("image:")?.trim();
            db_image_upgrade(from).map(|to| (from.to_string(), to))
        })
    }

    /// Whether [`migrate_edge_image`](Self::migrate_edge_image) would rewrite this
    /// install, and to what.
    pub fn pending_edge_image_migration(&self) -> Option<(String, String)> {
        let compose = std::fs::read_to_string(self.compose_path()).ok()?;
        compose.lines().find_map(|line| {
            let from = line.trim_start().strip_prefix("image:")?.trim();
            edge_nginx_upgrade(from).map(|to| (from.to_string(), to))
        })
    }

    /// The image this install will be configured to run once the legacy repairs have
    /// been applied — what the *registry* has to be asked about, as opposed to
    /// [`image`](Self::image), which is what Docker is running right now.
    ///
    /// The two diverge on exactly the installs those repairs exist for, and a caller
    /// that conflates them gets a wrong answer rather than a failed one: probing the
    /// registry for the recorded image asks a name that no longer exists, while
    /// probing the local daemon for the prospective one asks for an image that was
    /// never pulled ("install Atelier first" — to someone whose site is running).
    ///
    /// Composed in the order the repairs run, because the second reads the first's
    /// output: a pre-rename `…/atelier:edge` becomes [`LEGACY_DEFAULT_IMAGE`], which
    /// is then the very string the channel migration moves onto stable.
    pub fn prospective_image(&self) -> String {
        // Held on its kept image after a failed update ([`Self::held_on_kept_image`]):
        // the kept tag is no download, so what it heads for is the tag the
        // update was heading for, else the channel it chose, else stable.
        if self.held_on_kept_image() {
            return self
                .update_target()
                .or_else(|| self.chosen_channel().and_then(Channel::image))
                .or_else(|| Channel::Stable.image())
                .unwrap_or_else(|| self.image());
        }
        let image = self.image();
        let image = rename_legacy_repo(&image).unwrap_or(image);
        if self.chosen_channel().is_none() && image == LEGACY_DEFAULT_IMAGE {
            if let Some(stable) = Channel::Stable.image() {
                return stable;
            }
        }
        image
    }

    /// Whether `.env` names this site's kept image (`atelier-keep/…`), as a
    /// failed update leaves it until an update works ([`crate::last_ready`]).
    /// That tag exists only on this computer: never pulled, never asked of a
    /// registry.
    pub fn held_on_kept_image(&self) -> bool {
        let image = self.image();
        let name = image.split('@').next().unwrap_or(&image);
        let repo = match name.rsplit_once(':') {
            Some((r, tag)) if !tag.contains('/') => r,
            _ => name,
        };
        crate::last_ready::is_keep_repo(repo)
    }

    /// Whether [`migrate_default_channel`](Self::migrate_default_channel) would
    /// move this install — asked separately so a caller can take precautions (a
    /// snapshot, a warning) *before* the `.env` changes under it.
    pub fn pending_default_channel_migration(&self) -> bool {
        self.exists()
            && self.chosen_channel().is_none()
            && self.env_get("AINCIENT_IMAGE").as_deref() == Some(LEGACY_DEFAULT_IMAGE)
    }

    /// Serialize the env map back to `.env`, keeping its `0600` perms.
    fn write_env(&self, env: &BTreeMap<String, String>) -> Result<()> {
        let body: String = env.iter().map(|(k, v)| format!("{k}={v}\n")).collect();
        // scenario: start_and_doctor_refuse_an_erased_database_and_a_restore_brings_it_back
        write_private(&self.env_path(), &body)
    }

    /// Lay down `compose.yaml` + `.env` if absent. Never clobbers an existing
    /// `.env` (preserves `HASH_SALT`); reconciles the image and port tunables on
    /// a re-run, mirroring `install.sh`.
    ///
    /// A fresh `.env` also gets a random `DB_PASSWORD`, but only when Docker
    /// confirms this stack has no database volume yet — see
    /// [`ensure_scaffold_with`](Self::ensure_scaffold_with).
    ///
    /// When an untouched older `edge.conf` was replaced, a running `edge` is
    /// told to reload it here, so every caller (install, `sites add`, a pack's
    /// dev stack) serves the new rule without waiting for edge's next restart.
    pub fn ensure_scaffold(&self, opts: &InstallOptions) -> Result<Scaffolded> {
        let done = self.ensure_scaffold_with(opts, || db_volume_probe(self))?;
        if done.edge_conf_refreshed {
            edge_reload(self);
        }
        Ok(done)
    }

    /// [`ensure_scaffold`](Self::ensure_scaffold) with the database-volume probe
    /// passed in: `Some(true)` = this stack's `<project>_db-data` exists,
    /// `Some(false)` = Docker answered and it doesn't, `None` = Docker couldn't
    /// answer. Asked only when the `.env` is being created.
    ///
    /// Postgres applies `POSTGRES_PASSWORD` once, when `db-data` is first
    /// initialised, and never again — so a new password over an existing volume
    /// locks the site out of its own database. `DB_PASSWORD` is therefore
    /// written only on `Some(false)`; otherwise compose's `aincient` fallback
    /// applies, exactly as before. An existing `.env` is never given one (no
    /// rotation). A `DB_PASSWORD` exported in the shell is ignored: `.env` is
    /// the only source of it, and [`crate::docker::docker`] keeps an exported
    /// one away from compose.
    ///
    /// A fresh `.env` over an existing volume is reported back
    /// ([`Scaffolded::existing_db_without_env`]): that database may have been
    /// made with a generated password the new `.env` no longer holds.
    pub fn ensure_scaffold_with(
        &self,
        opts: &InstallOptions,
        db_volume_exists: impl FnOnce() -> Option<bool>,
    ) -> Result<Scaffolded> {
        let mut done = Scaffolded::default();
        std::fs::create_dir_all(&self.home)
            .with_context(|| format!("could not create stack directory {}", self.home.display()))?;

        let compose = self.compose_path();
        if !compose.is_file() {
            // scenario: start_reconnects_a_db_the_stale_endpoint_clear_left_without_networks, checkup_names_a_detached_db_and_start_reconnects_it
            std::fs::write(&compose, COMPOSE_TEMPLATE)
                .with_context(|| format!("could not write {}", compose.display()))?;
        }
        // compose.yaml mounts it: a stack without it cannot start `edge`.
        let edge = self.edge_conf_path();
        if !edge.is_file() {
            // scenario: start_reconnects_a_db_the_stale_endpoint_clear_left_without_networks, checkup_names_a_detached_db_and_start_reconnects_it
            std::fs::write(&edge, EDGE_CONF_TEMPLATE)
                .with_context(|| format!("could not write {}", edge.display()))?;
        }
        done.edge_conf_refreshed = self.refresh_shipped_edge_conf()?;
        self.refresh_shipped_compose()?;

        let env_path = self.env_path();

        if !env_path.is_file() {
            let image = opts
                .image
                .clone()
                .unwrap_or_else(|| DEFAULT_IMAGE.to_string());
            let port = opts.http_port.unwrap_or(DEFAULT_PORT);
            // A fresh install has chosen its channel by definition — whatever the
            // image it was pointed at implies. Recording it here is what keeps the
            // legacy-edge migration from ever looking at this install again.
            let mut contents = format!(
                "HASH_SALT={salt}\n\
                 AINCIENT_IMAGE={image}\n\
                 AINCIENT_CHANNEL={channel}\n\
                 HTTP_PORT={port}\n\
                 ADMIN_PASS=\n",
                salt = hash_salt(),
                channel = Channel::of_image(&image).name(),
            );
            match db_volume_exists() {
                Some(false) => {
                    contents.push_str(&format!("DB_PASSWORD={}\n", random_hex(24)));
                }
                Some(true) => done.existing_db_without_env = true,
                None => {}
            }
            // scenario: start_reconnects_a_db_the_stale_endpoint_clear_left_without_networks, checkup_names_a_detached_db_and_start_reconnects_it
            write_private(&env_path, &contents)?;
        } else {
            // Reconcile only the tunables the caller explicitly chose this run;
            // keep secrets AND any previously-chosen port/image on disk. Reinstall
            // (and the GUI) pass `InstallOptions::default()`, so overriding
            // unconditionally here would silently reset a custom port or image to
            // the defaults on every re-run. Fall back to the defaults only when a
            // value is genuinely absent.
            let mut env = self.read_env();
            match &opts.image {
                Some(image) => {
                    env.insert("AINCIENT_IMAGE".to_string(), image.clone());
                    // Naming an image is choosing a channel (often `pinned`), so
                    // the marker moves with it — otherwise the legacy-edge
                    // migration could later "correct" a deliberate `--image
                    // …:edge` back to stable.
                    env.insert(
                        CHANNEL_KEY.to_string(),
                        Channel::of_image(image).name().to_string(),
                    );
                }
                None => {
                    env.entry("AINCIENT_IMAGE".to_string())
                        .or_insert_with(|| DEFAULT_IMAGE.to_string());
                }
            }
            match opts.http_port {
                Some(port) => {
                    env.insert("HTTP_PORT".to_string(), port.to_string());
                }
                None => {
                    env.entry("HTTP_PORT".to_string())
                        .or_insert_with(|| DEFAULT_PORT.to_string());
                }
            }
            self.write_env(&env)?;
        }
        Ok(done)
    }

    /// Repair the stack's own files — what `doctor --fix` calls when
    /// `compose.yaml` is missing/unparseable or `.env` lost its `HASH_SALT`.
    ///
    /// Distinct from [`ensure_scaffold`](Self::ensure_scaffold), which is
    /// deliberately non-destructive: it never overwrites an existing
    /// `compose.yaml` and never adds keys to an existing `.env`. Those are the
    /// right semantics for install (don't clobber a user's edits) and exactly
    /// the wrong ones for repair, where the file is already broken.
    ///
    /// A replaced `compose.yaml` is moved aside rather than deleted — if the
    /// operator had hand-edited it (a custom port mapping, an extra volume), the
    /// repair must not silently eat that. **Data volumes are never touched**:
    /// they're named in the template identically, so the rewritten file
    /// re-adopts the same `db-data`/`files`/`private` volumes.
    ///
    /// Returns a line per change, for the report.
    pub fn repair_scaffold(&self) -> Result<Vec<String>> {
        let mut changes = Vec::new();
        std::fs::create_dir_all(&self.home)
            .with_context(|| format!("could not create stack directory {}", self.home.display()))?;

        for (path, template, name) in [
            (self.compose_path(), COMPOSE_TEMPLATE, "compose.yaml"),
            (self.edge_conf_path(), EDGE_CONF_TEMPLATE, "edge.conf"),
        ] {
            if path.is_file() {
                let current = std::fs::read_to_string(&path).unwrap_or_default();
                if current != template {
                    let aside = self.home.join(format!(
                        "{name}.replaced-{}",
                        jiff::Zoned::now().strftime("%Y%m%d-%H%M%S")
                    ));
                    // scenario: start_and_doctor_refuse_an_erased_database_and_a_restore_brings_it_back
                    std::fs::rename(&path, &aside).with_context(|| {
                        format!("could not move the old {name} to {}", aside.display())
                    })?;
                    // scenario: start_and_doctor_refuse_an_erased_database_and_a_restore_brings_it_back
                    std::fs::write(&path, template)
                        .with_context(|| format!("could not write {}", path.display()))?;
                    changes.push(format!(
                        "rewrote {name} (previous kept as {})",
                        aside.file_name().unwrap_or_default().to_string_lossy()
                    ));
                }
            } else {
                // scenario: none — repair_scaffold writing a missing file; scenario 8 repairs a changed one
                std::fs::write(&path, template)
                    .with_context(|| format!("could not write {}", path.display()))?;
                changes.push(format!("wrote a fresh {name}"));
            }
        }

        // Fill in only what's missing. An existing salt is never regenerated —
        // rotating it would invalidate every session and every one-time login
        // link for no reason.
        let mut env = self.read_env();
        if env.get("HASH_SALT").map(|s| s.len() < 32).unwrap_or(true) {
            env.insert("HASH_SALT".to_string(), hash_salt());
            changes.push("generated a new HASH_SALT".to_string());
        }
        match env
            .get("AINCIENT_IMAGE")
            .and_then(|i| rename_legacy_repo(i))
        {
            // A reference to the retired repository is a broken stack file in the same
            // sense as a missing key: it names somewhere that cannot answer. Repaired
            // here as well as in `migrate_image_repo` so a checkup fixes it without
            // requiring the operator to attempt an update first.
            Some(fixed) => {
                changes.push(format!(
                    "repointed the image at {fixed} (the old name is retired)"
                ));
                env.insert("AINCIENT_IMAGE".to_string(), fixed);
            }
            None if !env.contains_key("AINCIENT_IMAGE") => {
                env.insert("AINCIENT_IMAGE".to_string(), DEFAULT_IMAGE.to_string());
                changes.push("restored the image setting".to_string());
            }
            None => {}
        }
        if !env.contains_key("HTTP_PORT") {
            env.insert("HTTP_PORT".to_string(), DEFAULT_PORT.to_string());
            changes.push("restored the port setting".to_string());
        }
        if !changes.is_empty() {
            self.write_env(&env)?;
        }
        Ok(changes)
    }
}

/// Write a file containing secrets with `0600` perms where the platform supports it.
fn write_private(path: &Path, contents: &str) -> Result<()> {
    std::fs::write(path, contents)
        .with_context(|| format!("could not write {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// 32 random bytes, hex-encoded — a Drupal `HASH_SALT` (matches `openssl rand -hex 32`).
fn hash_salt() -> String {
    random_hex(32)
}

/// `n` random bytes, lowercase-hex-encoded (matches `openssl rand -hex n`).
fn random_hex(n: usize) -> String {
    let mut buf = vec![0u8; n];
    getrandom::getrandom(&mut buf).expect("OS RNG unavailable");
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

/// Whether this stack's database volume exists, asked of Docker. Unit tests
/// never reach Docker: they get "couldn't answer", which writes no password, and
/// exercise the decision through [`Stack::ensure_scaffold_with`] instead.
#[cfg(not(test))]
fn db_volume_probe(stack: &Stack) -> Option<bool> {
    crate::docker::db_volume_exists(stack)
}

#[cfg(test)]
fn db_volume_probe(_stack: &Stack) -> Option<bool> {
    None
}

/// Reload a running `edge` after its `edge.conf` was refreshed. Unit tests
/// never reach Docker.
#[cfg(not(test))]
fn edge_reload(stack: &Stack) {
    crate::docker::reload_edge(stack);
}

#[cfg(test)]
fn edge_reload(_stack: &Stack) {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A unique temp directory per test, cleaned up on drop.
    struct TempStack(Stack);
    impl TempStack {
        fn new() -> Self {
            static N: AtomicU32 = AtomicU32::new(0);
            let dir = std::env::temp_dir().join(format!(
                "atelier-test-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            TempStack(Stack::at(dir))
        }
    }
    impl Drop for TempStack {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0.home);
        }
    }

    #[test]
    fn scaffold_writes_compose_and_env() {
        let ts = TempStack::new();
        let stack = &ts.0;
        assert!(!stack.exists());

        stack.ensure_scaffold(&InstallOptions::default()).unwrap();

        assert!(stack.exists());
        assert_eq!(
            std::fs::read_to_string(stack.compose_path()).unwrap(),
            COMPOSE_TEMPLATE
        );
        assert_eq!(
            std::fs::read_to_string(stack.edge_conf_path()).unwrap(),
            EDGE_CONF_TEMPLATE
        );
        assert!(stack.stack_files_current());

        let env = stack.read_env();
        assert_eq!(env.get("HASH_SALT").unwrap().len(), 64);
        assert!(env
            .get("HASH_SALT")
            .unwrap()
            .chars()
            .all(|c| c.is_ascii_hexdigit()));
        assert_eq!(
            env.get("AINCIENT_IMAGE").map(String::as_str),
            Some(DEFAULT_IMAGE)
        );
        assert_eq!(env.get("HTTP_PORT").map(String::as_str), Some("41221"));
        // No AI key is written — a provider is connected via in-app onboarding.
        assert_eq!(env.get("AINCIENT_AI_KEY"), None);
    }

    #[test]
    fn scaffold_records_provided_port() {
        let ts = TempStack::new();
        let opts = InstallOptions {
            image: None,
            http_port: Some(8080),
        };
        ts.0.ensure_scaffold(&opts).unwrap();

        assert_eq!(ts.0.http_port(), 8080);
        assert_eq!(ts.0.console_url(), "http://localhost:8080/atelier");
        assert_eq!(ts.0.site_url(), "http://localhost:8080");
    }

    #[test]
    fn re_scaffold_preserves_secrets_but_reconciles_tunables() {
        let ts = TempStack::new();
        let stack = &ts.0;
        ts.0.ensure_scaffold(&InstallOptions::default()).unwrap();
        let salt = stack.env_get("HASH_SALT").unwrap();

        // Re-run pointing at a new image + port.
        stack
            .ensure_scaffold(&InstallOptions {
                image: Some("ghcr.io/aincient-labs/atelier-cms:v2".into()),
                http_port: Some(9000),
            })
            .unwrap();

        assert_eq!(
            stack.env_get("HASH_SALT"),
            Some(salt),
            "salt must be preserved"
        );
        assert_eq!(stack.image(), "ghcr.io/aincient-labs/atelier-cms:v2");
        assert_eq!(stack.http_port(), 9000);
    }

    fn assert_db_password(stack: &Stack) -> String {
        let pw = stack.env_get("DB_PASSWORD").expect("DB_PASSWORD written");
        assert_eq!(pw.len(), 48, "24 random bytes, hex");
        assert!(
            pw.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')),
            "lowercase hex: {pw}"
        );
        pw
    }

    #[test]
    fn a_new_site_gets_a_random_db_password_when_no_volume_exists() {
        let (a, b) = (TempStack::new(), TempStack::new());
        a.0.ensure_scaffold_with(&InstallOptions::default(), || Some(false))
            .unwrap();
        b.0.ensure_scaffold_with(&InstallOptions::default(), || Some(false))
            .unwrap();
        assert_ne!(assert_db_password(&a.0), assert_db_password(&b.0));
        // The compose fallback stays for every .env without one.
        assert!(COMPOSE_TEMPLATE.contains("POSTGRES_PASSWORD: ${DB_PASSWORD:-aincient}"));
        assert!(COMPOSE_TEMPLATE.contains("pgsql://aincient:${DB_PASSWORD:-aincient}@db/"));
    }

    #[test]
    fn no_db_password_over_an_existing_volume_or_when_docker_cannot_answer() {
        // Postgres keeps the password the volume was initialised with; a new
        // one in .env would lock the site out of its database.
        for probe in [Some(true), None] {
            let ts = TempStack::new();
            let done =
                ts.0.ensure_scaffold_with(&InstallOptions::default(), || probe)
                    .unwrap();
            assert_eq!(ts.0.env_get("DB_PASSWORD"), None, "probe {probe:?}");
            assert_eq!(ts.0.env_get("HASH_SALT").unwrap().len(), 64);
            // Only a volume Docker confirmed earns the "restore your password" note.
            assert_eq!(done.existing_db_without_env, probe == Some(true));
            assert_eq!(done.notice(&ts.0).is_some(), probe == Some(true));
        }
    }

    #[test]
    fn a_fresh_env_over_an_existing_database_says_how_to_recover() {
        let ts = TempStack::new();
        let notice =
            ts.0.ensure_scaffold_with(&InstallOptions::default(), || Some(true))
                .unwrap()
                .notice(&ts.0)
                .expect("a notice");
        assert!(notice.contains(&ts.0.env_path().display().to_string()));
        assert!(notice.contains("restore DB_PASSWORD"));
        assert!(notice.contains(DB_PASSWORD_RECOVERY_URL));
        assert!(notice.contains("Databases from older versions keep working."));
        // A re-run over the now-existing .env doesn't repeat it.
        let again =
            ts.0.ensure_scaffold_with(&InstallOptions::default(), || Some(true))
                .unwrap();
        assert_eq!(again, Scaffolded::default());
        // Nor does a brand-new site.
        let fresh = TempStack::new();
        let done = fresh
            .0
            .ensure_scaffold_with(&InstallOptions::default(), || Some(false))
            .unwrap();
        assert_eq!(done, Scaffolded::default());
    }

    #[test]
    fn an_existing_env_never_gains_or_changes_a_db_password() {
        // Without one: re-scaffold (the probe is not even asked) and repair
        // both leave it absent — no rotation onto an initialised volume.
        let ts = TempStack::new();
        let stack = &ts.0;
        stack
            .ensure_scaffold_with(&InstallOptions::default(), || Some(true))
            .unwrap();
        stack
            .ensure_scaffold_with(&InstallOptions::default(), || {
                panic!("an existing .env must not ask about the volume")
            })
            .unwrap();
        assert_eq!(stack.env_get("DB_PASSWORD"), None);
        let mut env = stack.read_env();
        env.remove("HASH_SALT");
        stack.write_env(&env).unwrap();
        let changes = stack.repair_scaffold().unwrap();
        assert_eq!(changes, vec!["generated a new HASH_SALT".to_string()]);
        assert_eq!(stack.env_get("DB_PASSWORD"), None);

        // With one: kept byte-for-byte across re-scaffold and repair.
        let ts = TempStack::new();
        let stack = &ts.0;
        stack
            .ensure_scaffold_with(&InstallOptions::default(), || Some(false))
            .unwrap();
        let pw = assert_db_password(stack);
        stack
            .ensure_scaffold_with(
                &InstallOptions {
                    image: None,
                    http_port: Some(9001),
                },
                || Some(false),
            )
            .unwrap();
        stack.repair_scaffold().unwrap();
        assert_eq!(stack.env_get("DB_PASSWORD"), Some(pw));
    }

    #[test]
    fn re_scaffold_with_defaults_preserves_existing_tunables() {
        // A reinstall passes `InstallOptions::default()`. It must NOT reset a
        // custom port/image back to the defaults — the whole appliance would move
        // ports out from under the user.
        let ts = TempStack::new();
        let stack = &ts.0;
        stack
            .ensure_scaffold(&InstallOptions {
                image: Some("ghcr.io/aincient-labs/atelier-cms:pinned".into()),
                http_port: Some(51000),
            })
            .unwrap();

        // Re-run exactly as reinstall does — no overrides.
        stack.ensure_scaffold(&InstallOptions::default()).unwrap();

        assert_eq!(
            stack.image(),
            "ghcr.io/aincient-labs/atelier-cms:pinned",
            "a default re-run must keep the previously-chosen image"
        );
        assert_eq!(
            stack.http_port(),
            51000,
            "a default re-run must keep the previously-chosen port"
        );
    }

    #[test]
    fn project_name_defaults_to_atelier_for_canonical_home() {
        // ~/.atelier must sanitize to `atelier`, matching the template's `name:`,
        // so existing installs keep the same containers/volumes.
        let stack = Stack::at(PathBuf::from("/Users/someone/.atelier"));
        assert_eq!(stack.project_name(), "atelier");
    }

    #[test]
    fn a_pinned_project_wins_over_the_derived_one() {
        let mut stack = Stack::at("/home/u/.atelier/sites/blog");
        assert_eq!(stack.project_name(), "blog", "derived, unregistered");
        stack.project = Some("atelier-blog".to_string());
        assert_eq!(stack.project_name(), "atelier-blog");
    }

    #[test]
    fn project_name_is_distinct_for_custom_home() {
        let stack = Stack::at(PathBuf::from("/tmp/atelier-staging"));
        assert_eq!(stack.project_name(), "atelier-staging");

        // Sanitizes odd characters and leading separators.
        let odd = Stack::at(PathBuf::from("/tmp/.My Stack!"));
        assert_eq!(odd.project_name(), "my-stack-");
    }

    #[test]
    fn repair_rewrites_a_broken_compose_but_keeps_the_original() {
        let ts = TempStack::new();
        let stack = &ts.0;
        stack.ensure_scaffold(&InstallOptions::default()).unwrap();
        let salt = stack.env_get("HASH_SALT").unwrap();
        std::fs::write(
            stack.compose_path(),
            "services:\n  app:\n    image: [[[broken\n",
        )
        .unwrap();

        let changes = stack.repair_scaffold().unwrap();

        assert_eq!(
            std::fs::read_to_string(stack.compose_path()).unwrap(),
            COMPOSE_TEMPLATE,
            "the broken compose.yaml must be replaced by the template"
        );
        assert_eq!(
            stack.env_get("HASH_SALT"),
            Some(salt),
            "a healthy salt must never be rotated — it would drop every session"
        );
        assert!(changes.iter().any(|c| c.contains("rewrote compose.yaml")));
        // The operator's file is moved aside, not deleted — they may have
        // hand-edited it.
        let kept: Vec<_> = std::fs::read_dir(&stack.home)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("compose.yaml.replaced-"))
            .collect();
        assert_eq!(kept.len(), 1, "the previous compose.yaml is preserved");
    }

    #[test]
    fn a_pre_edge_stack_is_not_current_and_repair_brings_it_up_to_date() {
        let ts = TempStack::new();
        let stack = &ts.0;
        stack.ensure_scaffold(&InstallOptions::default()).unwrap();
        // What an older manager laid down: no edge.conf, a different topology.
        std::fs::remove_file(stack.edge_conf_path()).unwrap();
        std::fs::write(
            stack.compose_path(),
            COMPOSE_TEMPLATE.replace("  edge:\n", "  legacy-marker:\n"),
        )
        .unwrap();
        assert!(!stack.stack_files_current());

        let changes = stack.repair_scaffold().unwrap();

        assert!(stack.stack_files_current());
        assert!(changes.iter().any(|c| c.contains("rewrote compose.yaml")));
        assert!(changes
            .iter()
            .any(|c| c.contains("wrote a fresh edge.conf")));
        assert!(
            changes.iter().all(|c| !c.contains("HASH_SALT")),
            "a stale topology must not rotate the salt"
        );
    }

    #[test]
    fn repair_restores_a_missing_hash_salt_without_touching_other_keys() {
        let ts = TempStack::new();
        let stack = &ts.0;
        stack
            .ensure_scaffold(&InstallOptions {
                image: Some("ghcr.io/aincient-labs/atelier-cms:pinned".into()),
                http_port: Some(51000),
            })
            .unwrap();
        // Drop the salt, exactly as a truncated/hand-edited .env would.
        std::fs::write(
            stack.env_path(),
            "AINCIENT_IMAGE=ghcr.io/aincient-labs/atelier-cms:pinned\nHTTP_PORT=51000\n",
        )
        .unwrap();

        let changes = stack.repair_scaffold().unwrap();

        let new_salt = stack.env_get("HASH_SALT").expect("a salt is written back");
        assert_eq!(new_salt.len(), 64);
        assert!(new_salt.chars().all(|c| c.is_ascii_hexdigit()));
        assert!(changes.iter().any(|c| c.contains("HASH_SALT")));
        // The repair must not reset the operator's chosen image/port.
        assert_eq!(stack.image(), "ghcr.io/aincient-labs/atelier-cms:pinned");
        assert_eq!(stack.http_port(), 51000);
    }

    #[test]
    fn repair_is_a_no_op_on_a_healthy_stack() {
        let ts = TempStack::new();
        let stack = &ts.0;
        stack.ensure_scaffold(&InstallOptions::default()).unwrap();
        let before = std::fs::read_to_string(stack.env_path()).unwrap();

        let changes = stack.repair_scaffold().unwrap();

        assert!(changes.is_empty(), "nothing to repair: {changes:?}");
        assert_eq!(std::fs::read_to_string(stack.env_path()).unwrap(), before);
        // And no stray backup file was created.
        let strays = std::fs::read_dir(&stack.home)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains("replaced-"))
            .count();
        assert_eq!(strays, 0);
    }

    #[test]
    fn repair_builds_a_stack_from_nothing() {
        let ts = TempStack::new();
        let stack = &ts.0;
        assert!(!stack.exists());

        stack.repair_scaffold().unwrap();

        assert!(stack.exists());
        assert_eq!(stack.env_get("HASH_SALT").unwrap().len(), 64);
        assert_eq!(stack.image(), DEFAULT_IMAGE);
        assert_eq!(stack.http_port(), DEFAULT_PORT);
    }

    #[test]
    fn a_fresh_install_is_on_the_stable_channel() {
        let ts = TempStack::new();
        ts.0.ensure_scaffold(&InstallOptions::default()).unwrap();

        assert_eq!(ts.0.image(), "ghcr.io/aincient-labs/atelier-cms:latest");
        assert_eq!(ts.0.channel(), Channel::Stable);
        // The marker is written on install, so this stack can never be mistaken
        // for one that never chose.
        assert_eq!(ts.0.chosen_channel(), Some(Channel::Stable));
    }

    #[test]
    fn channels_are_classified_from_the_image() {
        assert_eq!(
            Channel::of_image("ghcr.io/aincient-labs/atelier-cms:latest"),
            Channel::Stable
        );
        assert_eq!(
            Channel::of_image("ghcr.io/aincient-labs/atelier-cms:edge"),
            Channel::Edge
        );
        // A version tag doesn't move, so it isn't a channel.
        assert_eq!(
            Channel::of_image("ghcr.io/aincient-labs/atelier-cms:v0.1.2"),
            Channel::Pinned
        );
        assert_eq!(
            Channel::of_image("ghcr.io/aincient-labs/atelier-cms@sha256:abc123"),
            Channel::Pinned
        );
        // Someone else's `:latest` is not our stable channel.
        assert_eq!(
            Channel::of_image("example.com/fork/atelier-cms:latest"),
            Channel::Pinned
        );
        assert_eq!(Channel::of_image("atelier-cms-local"), Channel::Pinned);
    }

    #[test]
    fn set_channel_rewrites_the_image_and_records_the_choice() {
        let ts = TempStack::new();
        let stack = &ts.0;
        stack.ensure_scaffold(&InstallOptions::default()).unwrap();
        let salt = stack.env_get("HASH_SALT").unwrap();

        let image = stack.set_channel(Channel::Edge).unwrap();

        assert_eq!(image, "ghcr.io/aincient-labs/atelier-cms:edge");
        assert_eq!(stack.image(), image);
        assert_eq!(stack.channel(), Channel::Edge);
        assert_eq!(stack.chosen_channel(), Some(Channel::Edge));
        assert_eq!(
            stack.env_get("HASH_SALT"),
            Some(salt),
            "salt must survive a switch"
        );
    }

    #[test]
    fn a_legacy_edge_install_is_moved_to_stable_once() {
        // Exactly what the pre-channels installer wrote: the old default image,
        // and no channel marker at all.
        let ts = legacy_stack(LEGACY_DEFAULT_IMAGE);
        let stack = &ts.0;

        let moved = stack.migrate_default_channel().unwrap();

        assert_eq!(
            moved,
            Some((LEGACY_DEFAULT_IMAGE.to_string(), DEFAULT_IMAGE.to_string()))
        );
        assert_eq!(stack.channel(), Channel::Stable);

        // Once only: a deliberate move back to edge afterwards must stick, even
        // though the image is once again the legacy string.
        stack.set_channel(Channel::Edge).unwrap();
        assert_eq!(stack.migrate_default_channel().unwrap(), None);
        assert_eq!(stack.channel(), Channel::Edge);
    }

    /// Write exactly what a pre-channels installer left behind: an image string and
    /// no channel marker at all.
    fn legacy_stack(image: &str) -> TempStack {
        let ts = TempStack::new();
        std::fs::create_dir_all(&ts.0.home).unwrap();
        std::fs::write(ts.0.compose_path(), COMPOSE_TEMPLATE).unwrap();
        std::fs::write(
            ts.0.env_path(),
            format!(
                "HASH_SALT={}\nAINCIENT_IMAGE={image}\nHTTP_PORT=41221\n",
                "a".repeat(64)
            ),
        )
        .unwrap();
        ts
    }

    #[test]
    fn the_retired_repository_is_renamed_without_eating_the_current_one() {
        // The trap: `…/atelier` is a prefix of `…/atelier-cms`, so the current
        // repository must not be renamed into `…/atelier-cms-cms`.
        assert_eq!(rename_legacy_repo(DEFAULT_IMAGE), None);
        assert_eq!(rename_legacy_repo(LEGACY_DEFAULT_IMAGE), None);
        assert_eq!(
            rename_legacy_repo("ghcr.io/aincient-labs/atelier-cms@sha256:abc"),
            None
        );

        assert_eq!(
            rename_legacy_repo("ghcr.io/aincient-labs/atelier:edge").as_deref(),
            Some("ghcr.io/aincient-labs/atelier-cms:edge")
        );
        // A pinned tag and a digest keep what they named — the package moved, so
        // both still resolve under the new name.
        assert_eq!(
            rename_legacy_repo("ghcr.io/aincient-labs/atelier:v0.1.1").as_deref(),
            Some("ghcr.io/aincient-labs/atelier-cms:v0.1.1")
        );
        assert_eq!(
            rename_legacy_repo("ghcr.io/aincient-labs/atelier@sha256:abc").as_deref(),
            Some("ghcr.io/aincient-labs/atelier-cms@sha256:abc")
        );
        // Bare, i.e. an implicit `:latest`.
        assert_eq!(
            rename_legacy_repo("ghcr.io/aincient-labs/atelier").as_deref(),
            Some("ghcr.io/aincient-labs/atelier-cms")
        );
        // Someone else's repository of the same name is not ours to rewrite.
        assert_eq!(
            rename_legacy_repo("example.com/aincient-labs/atelier:edge"),
            None
        );
    }

    #[test]
    fn a_pre_rename_install_is_repaired_then_moved_to_stable() {
        // manager#1: installed by manager ≤ v0.2.0, so it carries the retired
        // repository name *and* predates channels.
        let ts = legacy_stack("ghcr.io/aincient-labs/atelier:edge");
        let stack = &ts.0;

        // Before anything: the repo is the pending repair, and the channel migration
        // cannot see this install at all — it matches on the exact legacy default.
        assert!(!stack.pending_default_channel_migration());
        assert_eq!(
            stack.pending_image_repo_migration(),
            Some((
                "ghcr.io/aincient-labs/atelier:edge".to_string(),
                LEGACY_DEFAULT_IMAGE.to_string()
            ))
        );
        // And the route is planned against where the repairs land, not `.env`.
        assert_eq!(stack.prospective_image(), DEFAULT_IMAGE);

        let renamed = stack.migrate_image_repo().unwrap();
        assert_eq!(
            renamed,
            Some((
                "ghcr.io/aincient-labs/atelier:edge".to_string(),
                LEGACY_DEFAULT_IMAGE.to_string()
            ))
        );
        // Renaming a repository decides nothing about channels, so no marker yet…
        assert_eq!(stack.chosen_channel(), None);
        // …which is precisely what lets the channel migration now recognise it.
        assert!(stack.pending_default_channel_migration());
        assert_eq!(
            stack.migrate_default_channel().unwrap(),
            Some((LEGACY_DEFAULT_IMAGE.to_string(), DEFAULT_IMAGE.to_string()))
        );
        assert_eq!(stack.image(), DEFAULT_IMAGE);
        assert_eq!(stack.chosen_channel(), Some(Channel::Stable));

        // Once only.
        assert_eq!(stack.migrate_image_repo().unwrap(), None);
        assert_eq!(stack.migrate_default_channel().unwrap(), None);
    }

    #[test]
    fn the_rename_fixes_the_repository_but_respects_a_chosen_channel() {
        let ts = legacy_stack("ghcr.io/aincient-labs/atelier:edge");
        let stack = &ts.0;
        // An operator who asked for edge keeps edge — on the repository that answers.
        stack.set_channel(Channel::Edge).unwrap();
        stack
            .set_image("ghcr.io/aincient-labs/atelier:edge")
            .unwrap();

        assert_eq!(stack.prospective_image(), LEGACY_DEFAULT_IMAGE);
        assert_eq!(
            stack.migrate_image_repo().unwrap().map(|(_, to)| to),
            Some(LEGACY_DEFAULT_IMAGE.to_string())
        );
        assert_eq!(stack.chosen_channel(), Some(Channel::Edge));
        assert_eq!(
            stack.migrate_default_channel().unwrap(),
            None,
            "the choice stands"
        );
    }

    #[test]
    fn a_pinned_legacy_version_keeps_its_version() {
        let ts = legacy_stack("ghcr.io/aincient-labs/atelier:v0.1.1");
        let stack = &ts.0;

        assert_eq!(
            stack.prospective_image(),
            "ghcr.io/aincient-labs/atelier-cms:v0.1.1"
        );
        stack.migrate_image_repo().unwrap();
        assert_eq!(stack.image(), "ghcr.io/aincient-labs/atelier-cms:v0.1.1");
        // A pinned install was never a candidate for the channel move.
        assert_eq!(stack.migrate_default_channel().unwrap(), None);
    }

    #[test]
    fn the_template_runs_the_maintained_edge_image() {
        assert!(COMPOSE_TEMPLATE.contains(&format!("    image: {EDGE_IMAGE}\n")));
        assert_eq!(edge_nginx_upgrade(EDGE_IMAGE), None);
    }

    #[test]
    fn only_unmaintained_nginx_lines_are_moved() {
        assert_eq!(
            edge_nginx_upgrade("nginx:1.28-alpine").as_deref(),
            Some(EDGE_IMAGE)
        );
        assert_eq!(
            edge_nginx_upgrade("nginx:1.27-alpine").as_deref(),
            Some(EDGE_IMAGE)
        );
        // The floor line's full image moves to slim (cms #87).
        assert_eq!(
            edge_nginx_upgrade("nginx:1.30-alpine").as_deref(),
            Some(EDGE_IMAGE)
        );
        assert!(edge_nginx_upgrade_reason("nginx:1.28-alpine").contains("no longer receives"));
        assert!(edge_nginx_upgrade_reason("nginx:1.30-alpine").contains("full nginx image"));
        // A newer line, an unpinned tag, another flavour or another image is a choice.
        assert_eq!(edge_nginx_upgrade("nginx:1.30-alpine-slim"), None);
        assert_eq!(edge_nginx_upgrade("nginx:1.31-alpine"), None);
        assert_eq!(edge_nginx_upgrade("nginx:alpine"), None);
        assert_eq!(edge_nginx_upgrade("nginx:1.28"), None);
        assert_eq!(edge_nginx_upgrade("nginx:1.28-bookworm"), None);
        assert_eq!(
            edge_nginx_upgrade("ghcr.io/aincient-labs/atelier-cms:v0.19.1"),
            None
        );
    }

    #[test]
    fn an_old_edge_is_moved_and_hand_edits_survive() {
        let ts = TempStack::new();
        let stack = &ts.0;
        stack.ensure_scaffold(&InstallOptions::default()).unwrap();
        // An install from before the move, with an operator's own line added.
        let old = COMPOSE_TEMPLATE
            .replace(EDGE_IMAGE, "nginx:1.28-alpine")
            .replace(
                "    restart: unless-stopped\nvolumes:",
                "    restart: unless-stopped\n    # mine\nvolumes:",
            );
        std::fs::write(stack.compose_path(), &old).unwrap();

        assert_eq!(
            stack.pending_edge_image_migration(),
            Some(("nginx:1.28-alpine".to_string(), EDGE_IMAGE.to_string()))
        );
        assert!(stack.migrate_edge_image().unwrap().is_some());

        let now = std::fs::read_to_string(stack.compose_path()).unwrap();
        assert_eq!(now, old.replace("nginx:1.28-alpine", EDGE_IMAGE));
        assert!(now.contains("    # mine\n"), "hand edits survive");
        // Once only.
        assert_eq!(stack.migrate_edge_image().unwrap(), None);
    }

    #[cfg(feature = "scenario-seams")]
    #[test]
    fn a_scenario_db_move_stands_in_only_while_held() {
        let (legacy, current) = (
            "atelier-scn-x-db:legacy",
            "localhost:1/atelier-scn-x-db:new",
        );
        assert_eq!(db_image_upgrade(legacy), None);
        {
            let _held = scenario_seams::stand_in_db_move(legacy, current);
            assert_eq!(db_image_upgrade(legacy).as_deref(), Some(current));
            // The real pair still moves; nothing else does.
            assert_eq!(db_image_upgrade(LEGACY_DB_IMAGE).as_deref(), Some(DB_IMAGE));
            assert_eq!(db_image_upgrade(current), None);
            assert_eq!(db_image_upgrade("postgres:16"), None);
        }
        assert_eq!(db_image_upgrade(legacy), None, "dropped: gone");
    }

    #[cfg(feature = "scenario-seams")]
    #[test]
    #[should_panic(expected = "only scenario images")]
    fn a_scenario_db_move_refuses_real_images() {
        let _held = scenario_seams::stand_in_db_move(LEGACY_DB_IMAGE, DB_IMAGE);
    }

    #[test]
    fn the_template_runs_the_trixie_db_image() {
        assert!(COMPOSE_TEMPLATE.contains(&format!("    image: {DB_IMAGE}\n")));
        assert_eq!(db_image_upgrade(DB_IMAGE), None);
        assert_eq!(db_image_upgrade(LEGACY_DB_IMAGE).as_deref(), Some(DB_IMAGE));
        // A digest, another tag or another image is the operator's choice.
        assert_eq!(db_image_upgrade("pgvector/pgvector:pg16-bookworm"), None);
        assert_eq!(db_image_upgrade("pgvector/pgvector:pg17"), None);
        assert_eq!(db_image_upgrade("postgres:16"), None);
    }

    #[test]
    fn an_old_db_image_is_moved_and_hand_edits_survive() {
        let ts = TempStack::new();
        let stack = &ts.0;
        stack.ensure_scaffold(&InstallOptions::default()).unwrap();
        let old = COMPOSE_TEMPLATE.replace(DB_IMAGE, LEGACY_DB_IMAGE).replace(
            "    restart: unless-stopped\nvolumes:",
            "    restart: unless-stopped\n    # mine\nvolumes:",
        );
        std::fs::write(stack.compose_path(), &old).unwrap();

        assert_eq!(
            stack.pending_db_image_migration(),
            Some((LEGACY_DB_IMAGE.to_string(), DB_IMAGE.to_string()))
        );
        // The edge move must not touch the db line, nor the db move the edge line.
        assert_eq!(stack.pending_edge_image_migration(), None);
        assert!(stack.migrate_db_image().unwrap().is_some());

        let now = std::fs::read_to_string(stack.compose_path()).unwrap();
        assert_eq!(
            now,
            COMPOSE_TEMPLATE.replace(
                "    restart: unless-stopped\nvolumes:",
                "    restart: unless-stopped\n    # mine\nvolumes:",
            )
        );
        assert_eq!(stack.migrate_db_image().unwrap(), None);
    }

    #[test]
    fn a_current_install_has_nothing_to_repair() {
        let ts = TempStack::new();
        ts.0.ensure_scaffold(&InstallOptions::default()).unwrap();

        assert_eq!(ts.0.pending_image_repo_migration(), None);
        assert_eq!(ts.0.migrate_image_repo().unwrap(), None);
        assert_eq!(ts.0.pending_edge_image_migration(), None);
        assert_eq!(ts.0.migrate_edge_image().unwrap(), None);
        assert_eq!(ts.0.prospective_image(), DEFAULT_IMAGE);
        assert_eq!(ts.0.image(), DEFAULT_IMAGE);

        // And with no stack at all there is nothing to repair either.
        let empty = TempStack::new();
        assert_eq!(empty.0.pending_image_repo_migration(), None);
        assert_eq!(empty.0.migrate_edge_image().unwrap(), None);
        assert_eq!(empty.0.migrate_image_repo().unwrap(), None);
    }

    #[test]
    fn migration_leaves_pinned_and_chosen_installs_alone() {
        // A pinned version tag is a decision, not a leftover default.
        let pinned = TempStack::new();
        pinned
            .0
            .ensure_scaffold(&InstallOptions {
                image: Some("ghcr.io/aincient-labs/atelier-cms:v0.1.1".into()),
                http_port: None,
            })
            .unwrap();
        assert_eq!(pinned.0.migrate_default_channel().unwrap(), None);
        assert_eq!(pinned.0.image(), "ghcr.io/aincient-labs/atelier-cms:v0.1.1");

        // `--image …:edge` records the choice, so the migration must not undo it.
        let chose_edge = TempStack::new();
        chose_edge
            .0
            .ensure_scaffold(&InstallOptions {
                image: Some(LEGACY_DEFAULT_IMAGE.into()),
                http_port: None,
            })
            .unwrap();
        assert_eq!(chose_edge.0.chosen_channel(), Some(Channel::Edge));
        assert_eq!(chose_edge.0.migrate_default_channel().unwrap(), None);
        assert_eq!(chose_edge.0.channel(), Channel::Edge);

        // And with no stack at all there is nothing to migrate.
        let empty = TempStack::new();
        assert_eq!(empty.0.migrate_default_channel().unwrap(), None);
    }

    #[test]
    fn defaults_apply_without_a_stack() {
        let ts = TempStack::new();
        assert_eq!(ts.0.image(), DEFAULT_IMAGE);
        assert_eq!(ts.0.http_port(), DEFAULT_PORT);
        assert!(ts.0.read_env().is_empty());
    }

    #[test]
    fn superseded_edge_conf_is_current_and_refreshed_silently() {
        let ts = TempStack::new();
        let stack = &ts.0;
        stack.ensure_scaffold(&InstallOptions::default()).unwrap();
        std::fs::write(stack.edge_conf_path(), SUPERSEDED_EDGE_CONF_TEMPLATES[0]).unwrap();

        // An untouched older template is not a doctor warning…
        assert!(stack.stack_files_current());
        // …and is swapped for the current one on the next refresh.
        assert!(stack.refresh_shipped_edge_conf().unwrap());
        assert_eq!(
            std::fs::read_to_string(stack.edge_conf_path()).unwrap(),
            EDGE_CONF_TEMPLATE
        );
        assert!(!stack.refresh_shipped_edge_conf().unwrap());

        // Scaffolding reports a refresh (so a running edge is reloaded), and
        // only when the file actually changed.
        std::fs::write(stack.edge_conf_path(), SUPERSEDED_EDGE_CONF_TEMPLATES[1]).unwrap();
        assert!(
            stack
                .ensure_scaffold(&InstallOptions::default())
                .unwrap()
                .edge_conf_refreshed
        );
        assert!(
            !stack
                .ensure_scaffold(&InstallOptions::default())
                .unwrap()
                .edge_conf_refreshed
        );
    }

    /// The `db` service's block of a compose file, up to the next service.
    fn db_block(compose: &str) -> &str {
        let start = compose.find("  db:\n").unwrap();
        let end = compose[start..].find("  app:\n").unwrap();
        &compose[start..start + end]
    }

    #[test]
    fn db_restarts_with_docker() {
        // Without it a Docker Desktop restart leaves db stopped while app and
        // edge come back, and the site answers "starting" for good.
        assert!(db_block(COMPOSE_TEMPLATE).contains("    restart: unless-stopped\n"));
        assert!(!db_block(SUPERSEDED_COMPOSE_TEMPLATES[0]).contains("restart:"));
    }

    #[test]
    fn superseded_compose_is_rewritten_with_the_db_restart_policy() {
        let ts = TempStack::new();
        let stack = &ts.0;
        stack.ensure_scaffold(&InstallOptions::default()).unwrap();
        std::fs::write(stack.compose_path(), SUPERSEDED_COMPOSE_TEMPLATES[0]).unwrap();
        // An untouched older template is not a doctor warning…
        assert!(stack.stack_files_current());

        assert!(stack.refresh_shipped_compose().unwrap());
        assert_eq!(
            std::fs::read_to_string(stack.compose_path()).unwrap(),
            COMPOSE_TEMPLATE
        );
        assert!(stack.stack_files_current());
        assert!(!stack.refresh_shipped_compose().unwrap(), "only once");

        // A scaffold (install / sites add over an existing stack) does it too.
        std::fs::write(stack.compose_path(), SUPERSEDED_COMPOSE_TEMPLATES[0]).unwrap();
        stack.ensure_scaffold(&InstallOptions::default()).unwrap();
        assert_eq!(
            std::fs::read_to_string(stack.compose_path()).unwrap(),
            COMPOSE_TEMPLATE
        );
    }

    #[test]
    fn container_logs_are_limited_also_for_a_site_from_before() {
        assert_eq!(
            COMPOSE_TEMPLATE.matches("    logging: *logging\n").count(),
            3
        );
        for old in SUPERSEDED_COMPOSE_TEMPLATES {
            assert!(!old.contains("logging"));
            assert_eq!(refreshed_compose(old).as_deref(), Some(COMPOSE_TEMPLATE));
        }
    }

    #[test]
    fn older_compose_keeps_its_images_when_rewritten() {
        // The 0.10.0 – 0.12.0 file as shipped: bookworm db, nginx 1.28. Its
        // images move on their own migrations (the db one only once the app
        // can rebuild indexes), so the rewrite must not move them.
        let ts = TempStack::new();
        let stack = &ts.0;
        stack.ensure_scaffold(&InstallOptions::default()).unwrap();
        let old = SUPERSEDED_COMPOSE_TEMPLATES[0]
            .replace(DB_IMAGE, LEGACY_DB_IMAGE)
            .replace(EDGE_IMAGE, "nginx:1.28-alpine");
        std::fs::write(stack.compose_path(), &old).unwrap();

        assert!(stack.refresh_shipped_compose().unwrap());
        let now = std::fs::read_to_string(stack.compose_path()).unwrap();
        assert_eq!(
            now,
            COMPOSE_TEMPLATE
                .replace(DB_IMAGE, LEGACY_DB_IMAGE)
                .replace(EDGE_IMAGE, "nginx:1.28-alpine")
        );
        assert!(db_block(&now).contains("    restart: unless-stopped\n"));
        assert_eq!(
            stack.pending_db_image_migration(),
            Some((LEGACY_DB_IMAGE.to_string(), DB_IMAGE.to_string()))
        );
        assert!(stack.pending_edge_image_migration().is_some());
    }

    #[test]
    fn a_compose_from_before_edge_only_gains_the_db_restart_policy() {
        for (db, app) in [
            (DB_IMAGE, APP_IMAGES_BEFORE_EDGE[0]),
            (DB_IMAGE, APP_IMAGES_BEFORE_EDGE[1]), // First Contact's
            (LEGACY_DB_IMAGE, APP_IMAGES_BEFORE_EDGE[2]),
        ] {
            let old = COMPOSE_BEFORE_EDGE
                .replace(DB_IMAGE, db)
                .replace(APP_IMAGES_BEFORE_EDGE[0], app);
            assert!(!db_block(&old).contains("restart:"));
            let new = refreshed_compose(&old).expect("a shipped file");
            assert!(db_block(&new).ends_with("      retries: 10\n    restart: unless-stopped\n"));
            assert_eq!(
                new.replacen("    restart: unless-stopped\n", "", 1),
                old,
                "nothing else changed"
            );
            assert_eq!(refreshed_compose(&new), None, "only once");
        }
        let edited = COMPOSE_BEFORE_EDGE.replace("retries: 10", "retries: 20");
        assert_eq!(refreshed_compose(&edited), None, "the owner's own file");
        let own_image = COMPOSE_BEFORE_EDGE.replace(APP_IMAGES_BEFORE_EDGE[0], "my/fork:1");
        assert_eq!(refreshed_compose(&own_image), None);
    }

    #[test]
    fn hand_edited_compose_is_never_rewritten() {
        let ts = TempStack::new();
        let stack = &ts.0;
        stack.ensure_scaffold(&InstallOptions::default()).unwrap();
        let edited = SUPERSEDED_COMPOSE_TEMPLATES[0].replace(
            "    restart: unless-stopped\nvolumes:",
            "    restart: unless-stopped\n    # mine\nvolumes:",
        );
        assert_ne!(edited, SUPERSEDED_COMPOSE_TEMPLATES[0]);
        std::fs::write(stack.compose_path(), &edited).unwrap();

        assert!(!stack.refresh_shipped_compose().unwrap());
        assert_eq!(
            std::fs::read_to_string(stack.compose_path()).unwrap(),
            edited
        );
        // The current file is left as is too.
        std::fs::write(stack.compose_path(), COMPOSE_TEMPLATE).unwrap();
        assert!(!stack.refresh_shipped_compose().unwrap());
    }

    #[test]
    fn hand_edited_edge_conf_is_never_refreshed() {
        let ts = TempStack::new();
        let stack = &ts.0;
        stack.ensure_scaffold(&InstallOptions::default()).unwrap();
        let edited = format!("{}# mine\n", SUPERSEDED_EDGE_CONF_TEMPLATES[0]);
        std::fs::write(stack.edge_conf_path(), &edited).unwrap();

        assert!(!stack.stack_files_current());
        assert!(!stack.refresh_shipped_edge_conf().unwrap());
        assert_eq!(
            std::fs::read_to_string(stack.edge_conf_path()).unwrap(),
            edited
        );
    }
}
