# Developing container-mount

Building, testing, and releasing the `container-mount` crate and
binary. Contributing conventions live in
[CONTRIBUTING.md](CONTRIBUTING.md).

## Prerequisites

- a current stable Rust toolchain (edition 2024; `rustup` recommended)
- `rustup target add aarch64-unknown-linux-musl x86_64-unknown-linux-musl`
  for the guest-server builds — `rust-lld` links them against Rust's
  self-contained musl (`.cargo/config.toml`), no cross C toolchain
- `cargo deny` and `cargo audit` for the release gate
- an OCI engine (`container`, `podman`, or `docker`) to run
  `tests/e2e.sh` — skipped without one

## Build and test

```bash
cargo build                                              # host binary
cargo build --release --target aarch64-unknown-linux-musl  # guest server (arm64)
cargo build --release --target x86_64-unknown-linux-musl   # guest server (amd64)
```

CI-equivalent before committing:

```bash
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy --target aarch64-unknown-linux-musl --all-targets -- -D warnings
cargo clippy --target x86_64-unknown-linux-musl --all-targets -- -D warnings
cargo test --workspace
cargo clippy --features fskit --all-targets -- -D warnings   # FSKit front end
cargo test --features fskit
tests/e2e.sh     # if an OCI engine is available
scripts/release-gate.sh   # all of the above + audit + deny
```

Keep the dependency tree pure Rust — the musl build must link without
a C toolchain (no `ring`, `openssl`, `cc`).

## The e2e test

`tests/e2e.sh` picks the first engine among `container`, `podman`,
`docker` (override: `E2E_ENGINE=…`), builds a `FROM scratch` image
containing the musl server as PID 1, and exercises it through the
host binary:

- Apple `container`: guest `--socket` relayed to a managed host socket
  (`container-mount socket-path`), client connects with `--peer-requirement`
  pinned to the runtime helper's signature — the production-shaped
  path.
- docker/podman: `serve --listen tcp:` published to a loopback port,
  client connects with `--tcp` — no peer check applies (TCP has no
  audit token).

Asserts: `check`, `ls`, `stat`, `get`, `put`, symlink confinement,
and bad-token rejection.

## The FSKit app

The mount front end ([docs/design/fskit.md](docs/design/fskit.md)) is
behind the `fskit` cargo feature (macOS only; it pulls in `objc2`,
`block2`, and `objc2-foundation`). `cargo test --features fskit`
registers the module's classes, which checks every FSKit protocol
method and its type encoding against the framework's own.

```bash
scripts/build-fskit.sh --debug             # target/fskit/ContainerMount.app
scripts/build-fskit.sh --debug --install   # ~/Applications + launchd agent + pluginkit
~/Applications/ContainerMount.app/Contents/MacOS/ContainerMount fskit status
mount -F -t containermount -o symlinks=guarded container-mount://TARGET ~/mnt/TARGET
umount ~/mnt/TARGET
~/Applications/ContainerMount.app/Contents/MacOS/ContainerMount fskit uninstall
```

The release pkg builds the same bundle through the same helpers
(`scripts/pkg/fskit-profile.sh`, `scripts/pkg/fskit-app.sh`) and installs
it to `/Applications` ([docs/design/packaging.md]). Don't keep a
`build-fskit.sh --install` copy in `~/Applications` next to a pkg
install: both register the same bundle ids, and `fskit install` from
the CLI prefers `/Applications`.

Signing needs a provisioning profile for the App ID
`io.github.daphnediane.container-mount.fskit` with the **FSKit Module**
capability (developer portal → Certificates, IDs & Profiles). Prefer a
**Developer ID** profile (Profiles → Distribution → Developer ID, with
the Developer ID Application certificate): it isn't tied to registered
Macs and is the one releases use — a notarized pkg requires one,
issued for the same certificate as `CODESIGN_IDENTITY`. A profile is a
plain file, not a keychain item; only its certificate's private key
lives in the keychain. A macOS App Development profile
works too, on the Macs it lists. Put the profile in
`~/Library/Developer/Xcode/UserData/Provisioning Profiles/`; the script
picks the newest usable one there, Developer ID first, and signs with
its certificate (or pass `--profile PATH`). Nothing here notarizes;
notarization only matters to Gatekeeper on downloaded copies. The
profile's team is stamped into the binaries (`CONTAINER_MOUNT_TEAM_ID`)
as the module/agent peer pin (#31); `ContainerMount fskit requirements`
shows it.
`--adhoc` skips the profile and only checks that the bundle builds and
signs: System Settings won't keep an unprovisioned module enabled.

`--install` registers a launchd agent
(`~/Library/LaunchAgents/io.github.daphnediane.container-mount.agent.plist`)
and the module; enable the module once under System Settings → General
→ Login Items & Extensions → File System Extensions. The module logs to
the unified log (`log stream --predicate 'eventMessage CONTAINS
"container-mount:"'`).

## Dev-mode overrides

`--dev` is the per-invocation opt-in for seams that would be backdoors
if the environment alone could enable them:

- `CONTAINER_MOUNT_RELEASES_URL` — redirect release lookups
  (`fetch-servers`, `update`) at a local fixture tree; honored only
  behind `--dev`.
- in-tree server discovery — `servers`/`server-path` search the musl
  target dirs first.

## Release assets

`fetch-servers` expects `container-mount-servers-<ver>.tar.gz` (its
own version only) containing `<triple>/container-mount` for each musl
triple; `update` expects `container-mount-<host-triple>-v<ver>.tar.gz`
containing the `container-mount` binary plus any
`<triple>/container-mount` servers it should install -- both mirror
`libexec/container-mount/` ([install-layout]). These names and
layouts are what every released `update` looks for, so they can't
change without a fallback once shipped. Asset
integrity is the GitHub API-reported SHA-256 digest, checked before
install — the digest is the trust root, not the transport.

`scripts/build-pkg.sh` produces all release artifacts (also the
macOS `.pkg` and the SBOM) through the `scripts/pkg/` helpers. A
clean checkout builds inside a `git worktree` of the release tag (or
of HEAD for a dev build) under `scratch/`; `--no-worktree` builds in
place with tag + clean still enforced, `--allow-dirty` drops that
requirement. Unanchored builds get `-<hash>`/`-dirty` name mangling,
unsigned ones `-unsigned`. `scripts/build-pkg-signed.sh` wraps it
with the maintainer's Developer ID identities (and optional
`GPG_KEY_ID`) from the gitignored `packaging/signing.local.conf`;
signed builds also emit a detached code signature for the tarball
(`*.tar.gz.sig`) plus a GPG `.asc`, and carry `ContainerMount.app`
(set `FSKIT_PROFILE` there, or let the newest usable profile be
picked; `--no-fskit` leaves the app out); `--no-notarize` signs
everything but skips the notary round trip, for testing, and then also
accepts a development profile. `scripts/upload-release-artifacts.sh
vX.Y.Z` verifies them (and refuses a pkg without a stapled ticket) and swaps the CI-built unsigned assets on the
draft release — see [docs/design/packaging.md] and
[docs/design/release.md].

## Maintainer scripts

- `scripts/install-local.sh` — `cargo install --path .` plus
  `scripts/build-servers.sh --install ~/.cargo` (both musl servers
  into `libexec/container-mount/`), then `install-all --no-fetch` to
  register the `container mount` plugin (sudo when the plugin dir is
  root-owned).
- `scripts/dev-clean.sh` — remove every install: pkg payload, cargo
  binary, `libexec/container-mount/` server dirs (`-n` previews).
- `scripts/build-servers.sh` — just the musl builds; `--install
  PREFIX` copies them into `PREFIX/libexec/container-mount/`.
- `scripts/release-gate.sh` — the pre-tag gate (above + musl
  clippy/build, notices freshness, e2e when an engine is up, plugin
  e2e when `container` is running; `PLUGIN_E2E_MACHINE=1` adds the
  machine target).

[docs/design/packaging.md]: docs/design/packaging.md
[install-layout]: docs/design/install-layout.md
[docs/design/release.md]: docs/design/release.md
