# container-mount

Host access to a Linux guest's filesystem — a `\\wsl$`-style file
bridge, split out of [container-distro] so any container/VM
environment can use it.

The project has two layers:

- **The file bridge** — the wire protocol, the guest file server, and
  the validating host client, all in one `container-mount` binary
  (below). It was called `distrofs` before the first release.
- **`container mount`** — a `podman mount`-style plugin for Apple's
  `container`. `ls`, `stat`, `cat`, and `copy` reach any *running*
  container or machine with no create-time flags (vsock dial through
  the apiserver), addressed scp-style — `container mount copy
  notes.txt alice@web:` lands in alice's home, owned by her; `copy
  web:/etc/hosts db:/tmp/` goes guest to guest. On macOS 27, `attach`
  mounts a running container as a real volume through the **FSKit
  file server** ([below](#mounting-with-fskit-early-alpha) — early
  alpha). Stopped disks and images are still in design.
  container-distro will call it through its CLI alone. See
  [docs/design/mount-backends.md](docs/design/mount-backends.md) and,
  for the upstream internals it depends on,
  [docs/design/container-internals.md](docs/design/container-internals.md).

One `container-mount` binary, both ends:

- **Guest server** (`container-mount serve`) — a static `*-linux-musl` build
  that runs inside the container/VM as root, serves the rootfs over a
  Unix socket (or `--listen tcp:`), and exits when idle. Symlink
  targets are confined to the guest root; virtiofs/pseudo filesystems
  present as empty read-only directories.
- **Host client** (`container-mount ls|stat|get|put|check`) — connects over a
  Unix socket (`--socket`, or a managed path from `socket-path`), an
  inherited fd (`--fd`), or TCP (`--tcp`). It owns the whole connect
  path: socket-directory and leaf hygiene, an optional macOS
  code-signing check on the socket peer (`--peer-requirement`), and a
  mutual HMAC-SHA256 handshake over a per-session token
  (`CONTAINER_MOUNT_TOKEN`).

The embedder — container-distro, or your own tooling — supplies the
socket, the token, and the mapped command arguments. It never needs to
know the wire protocol.

## Layout

- `src/proto.rs` — the wire protocol (postcard-framed serde types,
  mutual-handshake constants)
- `src/connect.rs` — transports + socket-path hygiene + peer check
- `src/client.rs`, `src/symlink.rs` — the validating host client
  (the FSKit module links it directly)
- `src/servers.rs` — locate/report installed and in-tree server
  binaries by arch + version stamp
- `src/release.rs` — release lookup, SHA-256-verified downloads
- `src/dial.rs` — the apiserver vsock dial (raw XPC, signature-pinned)
- `src/fskit/`, `src/bin/container-mount-fskit/` — the FSKit module
  (pure Rust on `objc2`) and its agent hand-off (`fskit` feature)
- `src/bin/container-mount/plugin/` — the `container mount` plugin
- `src/bin/container-mount/` — the binary: `serve`, the fs commands, and
  `servers`/`server-path`/`fetch-servers`/`update`

## Installing

The macOS `.pkg` on each [GitHub
Release](https://github.com/daphnediane/container-mount/releases)
installs everything (binary, servers, plugin) under `/usr/local`, and
on macOS 27 or later also `/Applications/ContainerMount.app`, the
FSKit file server. From crates.io (no FSKit app):

```bash
cargo binstall container-mount   # the signed release tarball, or
cargo install container-mount    # build it
container-mount install-all      # this release's servers + the plugin
```

## Server binaries

Releases ship `container-mount-servers-<ver>.tar.gz` with static musl builds
for `aarch64` and `x86_64`, one `<triple>/container-mount` per platform.
Install the ones matching this `container-mount`'s own release next to it
(or under any prefix) with:

```bash
container-mount fetch-servers            # <prefix>/libexec/container-mount/<triple>/
container-mount fetch-servers --prefix /usr/local
container-mount server-path --triple arm64 --fetch   # fetch if missing, print path
```

`container-mount servers` reports what it can find (platform, version, protocol)
without executing anything. `container-mount update` self-updates an
installed binary — it verifies the SHA-256 the release API reports,
checks the macOS code signature on signed builds, and never
self-elevates.

## The `container mount` plugin

On macOS with Apple's `container`, register the plugin so `container
mount ...` works:

```bash
container-mount install-all      # fetch missing servers + install the plugin
container-mount uninstall-all    # remove the plugin again
```

The `.pkg` installs it already. The plugin is a **copy** of this
binary plus its servers under `<container
prefix>/libexec/container-plugins/mount/` (not a link: that directory
is root-owned, and other users run what's in it); `install-all` uses
`sudo` only for those file operations, and a re-run with nothing new
doesn't prompt. `container-mount update` replaces only the main
binary and says when the plugin copy needs an `install-all`.

## Mounting with FSKit (early alpha)

> **Early alpha.** The FSKit front end works end to end in testing —
> mount, read, write, cache invalidation — but expect rough edges and
> changes to options and behavior between releases. Keep backups of
> anything you edit through a mount, and report problems on
> [#7](https://github.com/daphnediane/container-mount/issues/7).

`ContainerMount.app` shows a running container's filesystem as a real
macOS volume: an FSKit module written in Rust that links the same
validating client as the CLI, plus a small launchd agent that starts
the guest server for it. Design:
[docs/design/fskit.md](docs/design/fskit.md).

Requirements: macOS 27 or later, Apple `container` running, and the
signed `.pkg` (or a build signed with your own provisioning profile —
see [DEV.md](DEV.md#the-fskit-app); unsigned and ad-hoc builds can't
be enabled).

```bash
container-mount fskit install        # once per user: agent + module registration
# then enable it once: System Settings → General → Login Items &
# Extensions → File System Extensions → ContainerMount
mkdir -p ~/mnt/web
container mount web ~/mnt/web        # attach (read-write)
container mount attach -r -o symlinks=shares web ~/mnt/web
container mount list
container mount detach web           # or: container umount ~/mnt/web
```

The same mount without the plugin: `mount -F -t containermount -o
OPTIONS container-mount://web ~/mnt/web`.

Mount options keep the safe choice as the default; each relaxation is
a named opt-in:

| Option                    | Default  | Meaning                                                  |
| ------------------------- | -------- | -------------------------------------------------------- |
| `symlinks=guarded`        | yes      | links stay inside the volume                             |
| `symlinks=shares`         |          | links into the container's host shares reach that path   |
| `symlinks=native`         |          | targets verbatim -- trusted distros only                 |
| `owners`                  | off      | kernel enforces ownership -- id-aligned distros only     |
| `owners=guest` / `mapped` | `guest`  | with `owners`: real guest ids, or `user=`'s ids as yours |
| `xattrs=user`/`all`/`off` | `user`   | which extended attributes pass through                   |
| `user=SPEC`               | target's | the guest user new files belong to                       |
| `rdonly`, `suid`, `name=` |          | read-only; keep setuid bits; volume name                 |

Mounts come up `noowners,nosuid,nodev` and, through `attach`,
`nobrowse` (pass `--browse` to let Finder and Spotlight index them).
The trade-offs behind each option are in
[docs/design/fskit.md](docs/design/fskit.md#mount-options).

Known limitations:

- A mount **ejects** when its container stops or its guest server
  dies; there is no reconnect yet — mount again after a restart
  ([#32](https://github.com/daphnediane/container-mount/issues/32)).
- Only running containers; stopped disks and images aren't mountable.
- `name=` isn't honored on macOS 27 yet.
- `attach` without a DIR (mount under `/Volumes`) needs the restricted
  `fskit.mount` entitlement and may not work from the plugin.
- Replacing the app (an upgrade or reinstall) drops its registration
  and the System Settings switch: run `container-mount fskit install`
  and enable it again.
- `/usr/local/bin/uninstall-container-mount.sh` removes the app too;
  other users who registered it should run `container-mount fskit
  uninstall` first.

## Verifying downloads

Signed builds sign the pkg, the host binary, and the client tarball
-- the tarball gets a detached code signature (`.tar.gz.sig`) and a
`gpg --detach-sign` signature (`.tar.gz.asc`). Drafts and prereleases
may still carry the `-unsigned` CI build.

| Artifact                    | Check                                            |
| --------------------------- | ------------------------------------------------ |
| `.pkg`                      | `pkgutil --check-signature <file>.pkg`           |
| `*.tar.gz` (code signature) | `codesign --verify --detached=<file>.sig <file>` |
| `*.tar.gz` (GPG)            | `gpg --verify <file>.asc <file>`                 |
| extracted `container-mount` | `codesign -dv <path>`                            |
| installed FSKit app         | `codesign -dv /Applications/ContainerMount.app`  |

Expected signers:

<!-- cspell:ignore AEDF dvvv -->

- `.pkg`: `Developer ID Installer: Daphne Pfister (YN9EG6U9PY)`;
  detached `.sig` + binary: `Developer ID Application: Daphne
  Pfister (YN9EG6U9PY)`. The certificates chain to the Apple Root CA
  (`codesign -dvvv --detached=` lists them under `Authority=`); the
  signer name + team ID `YN9EG6U9PY` are the stable check. The binary
  (and the plugin's `bin/mount` copy) is signed as
  `io.github.daphnediane.container-mount` — what `update` requires.
  `ContainerMount.app` is signed by the same identity, its module as
  `io.github.daphnediane.container-mount.fskit` with an embedded
  Developer ID provisioning profile; the module and its agent each
  refuse a peer not signed by team `YN9EG6U9PY`.
- `.asc`: GPG `29F8 7CBD 7DF6 A40E 2A44 7111 6F4D 7952 6D9B AEDF`
  (Daphne Pfister <daphnediane@mac.com>). Fetch the public key with
  `curl https://github.com/daphnediane.gpg | gpg --import` or `gpg
  --keyserver keys.openpgp.org --recv-keys
  29F87CBD7DF6A40E2A4471116F4D79526D9BAEDF` -- or import the copy in
  [packaging/release-pubkey.asc](packaging/release-pubkey.asc).

The musl servers are ELF and can't carry a Mac signature: the server
bundle's integrity is the release digest `fetch-servers` checks plus
the servers' embedded version stamp.

## Testing

`tests/e2e.sh` exercises the real path against the first available OCI
engine — Apple's `container` (Unix-socket relay + peer check), Podman,
or Docker (TCP) — building a `FROM scratch` image with the musl server
and running `check`/`ls`/`stat`/`get`/symlink-confinement/bad-token
assertions. It skips cleanly with no engine.

`tests/plugin-e2e.sh` (macOS, Apple `container`) drives the plugin
path instead: no create-time flags, copy delivery, vsock dial —
against alpine, amd64, `FROM scratch`, and (with `--machine`)
`container machine` targets.

## Security model

The token never touches argv (environment only), the client proves it
to the server as well as the reverse, and every host-side defense —
directory/leaf ownership, peer signature, symlink confinement — is in
the client where it can't be skipped; the FSKit module links that same
client, so a mount gets the same checks as the CLI. See
[docs/design/security.md](docs/design/security.md) for the threat
model and its deliberate trade-offs, and
[docs/design/protocol.md](docs/design/protocol.md) for the wire
protocol, transports, and client validation.

## License

[BSD-2-Clause](LICENSE).

[container-distro]: https://github.com/daphnediane/container-distro
