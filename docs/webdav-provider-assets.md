# Shared provider assets and portable backups

Source synchronization preserves the original `config.yaml` bytes and provider
snapshots. Its wire contract is the AgenticClash WebDAV v1 specification; the
Rust contract samples live in `src-tauri/src/core/webdav_sync/fixtures/`.
Runtime projection does not rewrite the shared YAML or its hashes.

## Storage and runtime paths

`profiles/webdav-sync/<syncUuid>/` contains `profile.json`, the original
`config.yaml`, and portable `providers/` assets. Account settings, device
identity, ETags, raw transport caches, tombstones and pending operations remain
under the separate application-root `webdav-sync/` directory.

Android resolves an explicit provider path `p` to `providers/p`, after removing
leading `./` components. Thus a shared YAML path of `providers/rules.yaml`
refers to the packaged asset `providers/providers/rules.yaml`. A provider with
no explicit path uses `providers/proxies/<MD5(url)>` or
`providers/rules/<MD5(url)>`. These hashes reproduce mihomo's cache naming;
they are not integrity or authentication checks.

The desktop enhancer projects only providers declared by the source profile.
It stores each working copy below
`webdav-sync/runtime/<syncUuid>/<providerIdentity>/<sourceContentSha>/` and
changes the generated runtime's provider path to that copy. Provider identity
includes its section, name, type, URL and original path. Changing profile or
provider source cannot claim another source's runtime cache. A complete seed is
published without replacing an existing cache that the core may have updated.

The source `config.yaml` in the asset directory proves which declaration owns
each snapshot. A newly edited provider source without a matching snapshot is
deferred; a new URL never receives the previous URL's cached bytes. Missing
snapshots, parent traversal, absolute/drive/UNC paths, symbolic links and
oversized files fail before projection. Limits come from
`core/webdav_sync/models.rs`.

At the next synchronization snapshot, the exporter reads changed working
copies back into the original asset set. It requires the applied runtime's
section, name, type, URL and projected path to match the shared declaration.
Providers added or redirected by local scripts and overrides are excluded.
The exporter then assigns the ordinary source revision to actual asset
changes. A runtime update is not an edit to the original YAML.

Sidecar reads the seeded files from its application-root working directory.
Service file providers use the existing `RuntimeAsset` transfer. The current
Service IPC cannot seed an HTTP remote provider and its asset at the same
destination. Synchronized HTTP providers therefore remain deferred in Service
mode, even when a local Sidecar cache exists. This is an explicit bundle
refusal: staging preserves the working Service runtime, and Windows startup
does not fall back to Sidecar for this refusal. Provider types are preserved.
Supporting Service HTTP seeding requires a separately versioned Service/IPC
change; no third-repository change is included here.

## ZIP backup and restore

ZIP creation includes the nested portable assets for active bindings and a
`profiles/webdav-sync-bindings.json` manifest containing only `uid` and
`syncUuid`. It does not copy the application-root synchronization directory or
the account credentials in `verge.yaml`. It rejects symbolic links instead of
following them into unrelated local files.

Restore validates every entry before advancing the synchronization restore
epoch. Only the normal configuration files, top-level profile files and
portable shared assets are accepted. Traversal, archive or destination
symlinks, duplicate paths, private synchronization state and oversized entries
are rejected. New shared identities are associated from the portable
manifest; a legacy ZIP without the manifest clears old synchronization
bindings instead of inheriting an unproven association.

The restore scheduler cancels the old generation and holds the profile write
boundary through file restoration, association replacement and cache
invalidation. Device identity and current account settings stay local. Restored
profiles require a remote read and reassociation before publication. Extraction
commits files individually; a filesystem or configuration error can leave a
partial local restore. This is not an atomic transaction for the whole archive.

## Focused checks

Use the pinned toolchain and the development setup in
[CONTRIBUTING](../CONTRIBUTING.md). These tests protect the provider provenance,
offline file projection, Service capability boundary and ZIP state exclusion:

```bash
cargo test -p clash-verge --features headless provider_projection --locked
cargo test -p clash-verge --features headless synchronized_file_assets --locked
cargo test -p clash-verge --features headless backup::portable --locked
```

They verify file and protocol behavior. They do not establish a native
Sidecar/Service offline runtime acceptance result; that requires launching the
actual core with the imported assets.

An explicit native smoke test launches the supplied binary in a temporary
directory, with TUN and DNS disabled and no proxy listener. Its HTTP provider
points to an unavailable loopback port; the controller must report the seeded
proxy while the original source bytes remain unchanged:

```bash
WEBDAV_MIHOMO_SMOKE_BINARY=/absolute/path/to/mihomo \
  cargo test -p clash-verge --features headless \
  native_sidecar_loads_the_seeded_http_provider_offline --locked -- --ignored --nocapture
```

The supplied binary's version is part of the result. A locally cached kernel
passing this test does not verify the packaged Sidecar, the desktop lifecycle
or Service HTTP seeding.

On 2026-10-28 the native smoke passed on Linux amd64 using the local Go build
cache's `Mihomo Meta 1.10.0`, built with Go 1.25.5 and no declared VCS revision.
The controller returned `OfflineSeed` with `vehicleType: HTTP` while the source
URL was unavailable, and both raw source files stayed byte-identical. The
local evidence is retained under the shared development cache as
`native-provider-smoke.log`; this result covers that kernel binary only.
