# WebDAV sync development

Source synchronization is separate from the existing ZIP backup client. Its
commands are registered in `src-tauri/src/ipc.rs`; the DTOs live in
`src-tauri/src/feat/webdav_sync.rs`. The generated contract is
`src/services/bindings.ts`, including
`verge://webdav-sync-status-changed`. Status timestamps use Unix milliseconds
encoded as strings; absent timestamps are `null`.
Provider paths, cache projection and portable ZIP assets are covered in
[WebDAV provider assets](webdav-provider-assets.md).

## Sharing profiles with AgenticClash

In **Settings → Verge Advanced Setting → WebDAV Synchronization**, save the server,
account and directory used by the phone. Choose **Inspect** to see remote and
local profiles. Editing the connection invalidates the previous selection.
Enable automatic synchronization only after all clients writing to that
directory support this protocol.

* A selected pull applies only the selected subscription identities. It reads
  the directory to resolve aliases, revisions, usage and deletions. A missing
  or unsupported selection is deferred. Only the separate full pull sends
  an empty UUID list. Neither pull publishes changes to WebDAV.
* A local subscription matching a remote source stays untouched until it is
  explicitly linked. Choose one local copy per source for enrollment. The push
  also includes pending changes from previously managed profiles. Restored
  copies need a new link before they can publish.
* The wire format requires explicit v1 markers in both metadata and profile
  documents. Cached responses must match the filename and have valid markers.
  A directory listing may omit the quotes around the GET ETag. Only cache
  comparisons normalize the wrappers. Conditional writes still require a
  fresh strong ETag or a create-only precondition.

The AgenticClash specification is `docs/systems/webdav/protocol-v1.md` in
the Android repository. Keep the [shared vectors](../src-tauri/src/core/webdav_sync/fixtures/cross-client-v1.json)
byte-identical to its `service/src/test/resources/webdav/cross-client-v1.json`.
Run the Android service unit tests and the Rust tests below after changing
the vectors. The frontend selection tests use mocked commands.

## Checking a round trip

Use a disposable, authenticated WebDAV directory on a loopback server with
conditional PUT and DELETE support, such as WsgiDAV. Keep both clients on
isolated data directories, with automatic sync off. Allow private HTTP only
when testing a private HTTP endpoint. Use synthetic profiles and credentials.

1. Use the Android client to write two profiles with different sources. Include
   a provider snapshot, an Android policy and unknown JSON fields. Record both
   profile revisions and the original files.
2. On the desktop, inspect the directory and pull one supported profile.
   Check that only that profile is linked, no current profile is selected
   automatically, and the server sees only GET and PROPFIND. Repeat inspection
   with unchanged ETags and check for redundant profile downloads.
3. Edit the linked source on the desktop and sync. Read the directory with
   the Android client. Check the new revision, policy and unknown fields,
   provider bytes and unchanged second profile. Sync again and check that
   no profile is republished.
4. In fresh directories, try two unlinked local copies of one source, then
   metadata without its version markers. A pull must preserve both local
   copies. Only one copy can be enrolled per source. Invalid metadata must
   stop synchronization before any writes.

## Lifecycle

`feat/webdav_sync_scheduler.rs` starts after Core initialization. Successful
source commits persist a dirty revision before waking the scheduler. Automatic
writes use an eight-second debounce; periodic reads run every fifteen minutes.
Manual actions and automatic actions share the backend operation lock and
cancellation token. Turning off automation or changing the connection cancels
the previous generation. Restore pauses new operations before taking the
profile write lock, then invalidates transport caches and pending operations;
the durable device restore epoch also invalidates historical scopes when they
are next loaded. Restored files do not become automatic upload intent. Runtime
application failures retain a pending retry after the source files have been
committed; with automation enabled, manual failures wake an eight-second pure
pull retry as well.
Rate-limited endpoints honor `Retry-After` in both manual and automatic actions;
HTTP-date deadlines follow the host clock and cooldowns last for the process.

## Local checks

Use the toolchain pinned in `rust-toolchain.toml`. Linux development packages
are listed in [CONTRIBUTING](../CONTRIBUTING.md). After dependency installation:

```bash
cargo fetch --locked
cargo test -p clash-verge --features headless webdav_sync --locked
cargo test -p clash-verge --features headless frontend_event_wire_contract --locked
pnpm test src/components/setting/mods/webdav-sync-viewer.test.ts
cargo make contract-generate
```

The `headless` feature uses the existing mock application context and skips Tauri
packaging, so backend checks do not need the sidecar binaries or a frontend
distribution. To generate the same IPC contract in that environment:

```bash
cargo run -p clash-verge --example frontend-contract --features headless --locked -- src/services/bindings.ts
pnpm exec biome format --write src/services/bindings.ts
```

On the shared `/sdd` development host, large build caches are kept outside the
space-constrained home partition:

```bash
export RUSTUP_HOME=/sdd/.codex-cache/clash-verge-build/rustup
export CARGO_HOME=/sdd/.codex-cache/clash-verge-build/cargo
export COREPACK_HOME=/sdd/.codex-cache/clash-verge-build/corepack
export PATH="$(dirname "$(rustup which cargo)"):$PATH"
export CARGO_BUILD_JOBS=4
export CARGO_PROFILE_DEV_DEBUG=0
pnpm install --frozen-lockfile --store-dir /sdd/.codex-cache/clash-verge-build/pnpm-store
```

These caches are local build inputs. They are excluded from commits and ZIP
backups, and do not contain synchronization configuration or device identity.

## Building and checking a Linux desktop package

From the desktop repository root, use the normal release configuration for
a Debian installation. Prebuild fetches the service version selected by
`src-tauri/Cargo.toml`, the bundled Mihomo executable and the geographic data.

```bash
pnpm run prebuild
NODE_OPTIONS=--max-old-space-size=4096 pnpm exec tauri build --ci --no-bundle -- --locked
pnpm exec tauri bundle --bundles deb --config '{"bundle":{"createUpdaterArtifacts":false}}'
```

The bundle command produces a local installer without generating signed
online update artifacts. If a standard build already compiled the release
executable and stopped at the updater signing step, run just this bundle
command. Keep the application's updater public key unchanged.

The Debian package is under `target/release/bundle/deb/`. Set `DEB` to the
specific file produced by this build. Check the package metadata and test
the bundled kernel with the [offline provider check](webdav-provider-assets.md)
before upgrading a machine that routes traffic through Clash Verge.

```bash
dpkg-deb --field "$DEB" Package Version Architecture
sudo dpkg --dry-run --install "$DEB"
```

Preserve the existing profiles and settings. Exit the old application before
installing. The previous package's removal script can stop the system service
on upgrade, temporarily interrupting TUN and proxy traffic. Install with
`sudo dpkg --install "$DEB"`. On systemd machines that were already using
Service mode with the bundled stable core, run the matching installer from
the desktop user's shell before restarting the app.

```bash
sudo /usr/bin/clash-verge-service-install --prepare-install --gid "$(id -g)" \
  --core verge-mihomo /usr/bin/verge-mihomo
systemctl is-active clash-verge-service.service
dpkg --verify clash-verge
```

Start Clash Verge from the desktop menu. Verify the selected profile and
core, the previous proxy and TUN settings, and the local proxy listener.
An upgrade does not require enabling automatic WebDAV synchronization or
writing to a remote account.
