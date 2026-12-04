# Changelog

User-facing changes per release, newest first. The top `## X.Y.Z-dev`
section is the running draft for the in-flight release (matching the
dev version in `Cargo.toml`): entries land there as work completes. At
release time the `-dev` heading is renamed to `## X.Y.Z -- YYYY-MM-DD`
and audited against the commit log.

## 0.3.0-dev

## 0.2.0 -- 2026-12-03

### Added

- **FSKit front end (early alpha, `fskit` cargo feature):** real mount points
  through a pure-Rust FSKit module — `mount -F -t containermount -o
  OPTIONS container-mount://TARGET DIR` — with a launchd agent that
  starts and dials the server, all shipped as one
  `ContainerMount.app` (`scripts/build-fskit.sh`, then `ContainerMount
  fskit install`). Mount options: `symlinks=guarded` (default; links
  stay inside the volume), `symlinks=shares` (links into the
  container's own host shares resolve to the host path), and
  `symlinks=native` (verbatim, for trusted distros); `user=`,
  `owners=guest|mapped`, `xattrs=user|all|off`, `rdonly`, `name=`.
  Defaults are the safe choices and each relaxation is a named opt-in:
  mounts come up `noowners,nosuid,nodev` like other macOS user mounts,
  presented modes drop setuid/setgid unless `-o suid`, and devices show
  as plain files. The module needs a provisioning profile for the FSKit
  entitlement, even for local testing. Mounting, reading, and writing an
  alpine container is verified end to end, including all three symlink
  modes, `rdonly`, option rejection, `suid`, and the write ops
  (create, rename, remove, links, xattrs); on macOS 27 `name=` is not
  yet honored, since mount options arrive after the volume name is
  fixed. Early alpha ([#7]).

- **`container mount attach` / `detach` / `list` ([#20]):** the plugin
  attaches a running container as a real volume — `container mount
  TARGET [DIR]` (or the explicit `attach`) mounts at DIR via
  `mount -F`; `container umount` and `detach [-a]` unmount, and `list
  [--format json]` reports attached mounts. `attach` defaults to
  `nobrowse` so Finder doesn't index guest files; `--browse` lifts it
  and `-o` passes module options through. With no DIR, attach asks
  FSKit to mount under `/Volumes` itself (`FSClient`, macOS 27) —
  that path needs a profile-signed binary carrying the restricted
  `fskit.mount` entitlement ([#30]). `container-mount fskit settings`
  opens the File System Extensions pane.

- **Cache invalidation ([#8]):** guest-side changes show on a mounted
  volume without remounting. The server places inotify watches on
  directories the client has read and files it has opened and pushes
  `Event::Invalidate`s; the module adopts
  `FSVolumeDataCacheHandler`, grants read-cache or write-through
  coherency (never write-back) to watched files, and turns events
  into kernel cache invalidations — including name-cache purges for
  changed directories and reclamation for deleted ones. Wire change:
  `Reply::Opened` carries `watched`, so hosts only grant caching
  where a watch actually landed.

- **`ContainerMount.app` in the signed `.pkg` ([#30]):** on macOS 27
  and later the installer also places the FSKit app in
  `/Applications` — module, agent, and their own guest servers,
  Developer ID signed with its provisioning profile and notarized with
  the pkg. Each user then runs `container-mount fskit install` once
  (the CLI finds the installed app) and enables the module in System
  Settings. Release host builds carry the `fskit` feature, the
  uninstaller removes the app (unregistering it for the invoking user
  first), and `THIRD-PARTY-NOTICES.yaml` and the SBOM now cover the
  objc2 crates. Older macOS and unsigned builds install without the
  app. Verified with a notarized test pkg: install, `fskit install`,
  enable, then mount, read, and write a container.

- **`packaged` release builds (partial [#4]):** the pkg and release
  tarball binaries know they ship their servers, so `container-mount
  fetch-servers` reports the bundled servers instead of downloading
  the same bytes again when every one is present and matches this
  release. The per-user servers directory is still to come.

### Changed

- **Default eject on FSKit session loss (#32):** the serving module now
  exits when its guest connection ends or fails, rather than leaving
  requests failing on a mounted volume. Normal unmount suppresses this
  exit, and closed sessions receive no new cache grants. Request
  timeouts alone do not eject; reconnect and rebind remain deferred.
  Verified on macOS 27.2.1 / FSKit v3: guest-server crash and container
  stop remove the mount, existing cached-file descriptors fail with
  `EIO`, another mount stays usable, and a fresh mount after container
  restart works at the same mount point.

- **FSKit module and agent pin each other's team ([#31]):** besides the
  code identifier, a profile-signed build now requires its peer to
  carry an Apple-issued certificate from the team it was signed by,
  so a binary with our identifier signed by another team or ad-hoc is
  refused. The team is stamped at build time
  (`CONTAINER_MOUNT_TEAM_ID`, set from the provisioning profile by
  `scripts/build-fskit.sh`), so a fork signing with its own team pins
  its own; `ContainerMount fskit requirements` prints both pins.

- The protocol's attributes carry the guest device (`dev`), so a mount
  can tell files on different guest filesystems apart. A wire change:
  0.1.0 servers and clients refuse 0.2.0 ones, as with any release.

## 0.1.0 -- 2026-10-26

First release of container-mount, the `\\wsl$`-style file bridge split
out of [container-distro](https://github.com/daphnediane/container-distro)
(developed as `distrofs`): one `container-mount` binary that is the
static-musl guest server, the validating host client, and the
`container mount` plugin for Apple's `container`. Protocol 0 and
plugin interface 0 (1 is kept for 1.0.0); until then a fingerprint of
the protocol source in the handshake and the version stamp keeps builds
that differ on the wire apart, with a clear error.

### Added

- **`container mount` — files in any running container or machine,
  no create-time flags.** `ls`, `stat`, `cat`, and `copy` (`cp`),
  addressed scp-style as `[USER@]TARGET:PATH`: TARGET is a container id
  or machine name, relative paths and `~`/`~USER` resolve against the
  guest user's home, and new files belong to that user and their
  primary group (`root@web:x` → `/root/x` as `0:0`). The user is a home
  and an owner, not a permission check — the server is guest root, the
  reach `container exec` already gives. `copy` handles files and
  directories host to guest, guest to host, within a guest
  (server-side, reflinked where possible), and guest to guest; copies
  out keep only symlinks that stay inside the copied tree, never write
  through a host symlink, and drop setuid/setgid. `--user`, `--` to end
  verb recognition, "did you mean" for near-miss verbs, `list` and
  `--version [--format json]` for embedders. `attach`/`detach` (real
  mount points, with FSKit), stopped targets, and further verbs are
  reserved for later releases.
- **How the plugin reaches a guest:** it copies its own server in with
  `container copy`, starts it as root on a random vsock port below 1024
  with a fresh per-command token, and dials it through
  `container-apiserver` over an XPC connection pinned to Apple's
  signature. It warns on `container` releases outside the verified
  range; the upstream internals it relies on are listed in
  `docs/design/container-internals.md`.
- **Host client:** `ls`, `stat`, `get`, `put`, `cp`, `check`, and `user`
  over a Unix socket (`--socket`, managed paths via `socket-path`), an
  inherited fd (`--fd`), or TCP (`--tcp`) for engines that only publish
  ports. A mutual HMAC-SHA256 handshake over `CONTAINER_MOUNT_TOKEN`,
  an optional macOS `--peer-requirement` code-signature check on the
  socket peer, socket directory/leaf hygiene, and guest symlink
  confinement all live in the client. `get`/`put` keep sparse files
  sparse in both directions.
- **Guest server (`serve`):** serves the guest root with every lookup
  `*at()`-relative and no-follow, hides virtiofs and pseudo
  filesystems, and listens on a Unix socket, TCP, or vsock
  (`--listen vsock:PORT`). `--user NAME|UID[:GID]` resolves a user by
  the guest's own rules (libc, then its `/etc/passwd`/`/etc/group`) and
  owns host-created files as them; `--once`, `--remove-binary`, and
  `--token-env` support per-command servers. Optional ops behind
  capability bits: server-side `Copy`/`CopyRange`, `Seek`
  (`SEEK_DATA`/`SEEK_HOLE`), `Fallocate`, `FsyncDir`/`SyncFs`, xattrs,
  and `LookupUser`.
- **Installing:** `install-all` / `uninstall-all` (and
  `install-plugin` / `uninstall-plugin`) fetch this release's servers
  when missing and register the plugin as a self-contained, root-owned
  copy under `<container prefix>/libexec/container-plugins/mount/`,
  using `sudo` only for those file operations. Servers live at
  `libexec/container-mount/<triple>/container-mount` ([#3]);
  `servers`, `server-path --triple T [--fetch]`, and `fetch-servers`
  find and download them, always for the binary's own release.
- **Updating:** `update` self-updates from the release tarball with a
  digest check and, on macOS, a Developer ID and same-team check; on a
  pkg install it downloads the signed `.pkg` and hands it to
  Installer.app instead ([#2]). It notes when the plugin copy needs an
  `install-all`.
- **Releases:** a signed, notarized macOS `.pkg` (binary, servers,
  plugin, uninstall/update helpers), a binstall client tarball (with a
  detached code signature and a GPG `.asc`), and a servers bundle,
  built by `scripts/build-pkg.sh` from a worktree of the release tag;
  the README's *Verifying downloads* lists the signers.
- **Tests:** `tests/e2e.sh` drives the client against the server in
  Apple `container`, Podman, or Docker; `tests/plugin-e2e.sh` drives the
  plugin against alpine, amd64, `FROM scratch`, and machine targets.
  Both run in `scripts/release-gate.sh`.

[#2]: https://github.com/daphnediane/container-mount/issues/2
[#3]: https://github.com/daphnediane/container-mount/issues/3
[#4]: https://github.com/daphnediane/container-mount/issues/4
[#7]: https://github.com/daphnediane/container-mount/issues/7
[#8]: https://github.com/daphnediane/container-mount/issues/8
[#20]: https://github.com/daphnediane/container-mount/issues/20
[#30]: https://github.com/daphnediane/container-mount/issues/30
[#31]: https://github.com/daphnediane/container-mount/issues/31
