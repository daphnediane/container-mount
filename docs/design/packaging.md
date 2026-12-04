# Packaging

How releases reach users, and why. Modeled on container-distro's
[packaging](https://github.com/daphnediane/container-distro/blob/main/docs/design/packaging.md);
decided: a **macOS Installer `.pkg`** plus a **`cargo-binstall`-compatible
client tarball** and a **guest-server bundle** attached to each GitHub
Release by `.github/workflows/release.yml`, alongside
`THIRD-PARTY-NOTICES.yaml` and a CycloneDX SBOM when
`cargo-cyclonedx` is present. The crate is on crates.io too (from
0.1.0, published by hand from each tag): `cargo install
container-mount` builds it, `cargo binstall container-mount` takes the
release tarball, and either follows with `install-all` for servers and
the plugin. What a 1.0 crate promises is a [work
item](../work/packaging/1.0/crates-io-publishing.md).

## Assets

`scripts/build-pkg.sh` produces, under `scratch/pkg/`:

| Asset                                    | Contents                                                                                                     | Consumer                                   |
| ---------------------------------------- | ------------------------------------------------------------------------------------------------------------ | ------------------------------------------ |
| `container-mount-<ver>.pkg`              | binary, both musl servers, uninstall/update scripts, license docs under `/usr/local`; `ContainerMount.app`   | manual double-click install                |
| `container-mount-servers-<ver>.tar.gz`   | `aarch64-unknown-linux-musl/container-mount` + `x86_64-unknown-linux-musl/container-mount` (per-triple dirs) | `container-mount fetch-servers`            |
| `container-mount-<triple>-v<ver>.tar.gz` | `container-mount` + the per-triple server dirs + LICENSE/notices                                             | `cargo binstall`, `container-mount update` |
| `container-mount-<ver>-sbom.cdx.json`    | CycloneDX 1.5 dep inventory                                                                                  | CVE scanners                               |

Unsigned CI builds keep the same names plus `-unsigned` (pkg and
client tarball — `update` only takes the unsigned tarball with
consent, matching container-distro's pkg rule). The server bundle has
no signed variant: musl binaries are ELF and can't carry a Mac
signature — their integrity is the embedded `container-mount-version:` stamp
plus the API-reported SHA-256 digest checked at download
(`src/release.rs`).

## The `.pkg`

Same shape as container-distro's: `pkgbuild` component packages wrapped
by `productbuild --distribution` (`packaging/Distribution.xml`),
`hostArchitectures="arm64"`, `rootVolumeOnly`, no install scripts —
the payload is files only, so the installer adds no code-execution
surface. Two components:

| Component                                 | Installs to     | When                                |
| ----------------------------------------- | --------------- | ----------------------------------- |
| `io.github.daphnediane.container-mount`     | `/usr/local`    | always                              |
| `io.github.daphnediane.container-mount.app` | `/Applications` | signed builds, on macOS 27 or later |

Unlike container-distro there's no `container` prerequisite, so no
overall minimum-OS gate. The app's choice is selected by a
`system.compareVersions` check in the distribution script (evaluated by
Installer, not a script run on the system); on older systems the core
installs alone. Unsigned builds leave the app out entirely: without a
provisioning profile its module can't be enabled (see
[fskit.md](fskit.md)). The app component is marked non-relocatable, so
Installer writes `/Applications/ContainerMount.app` even when
LaunchServices knows a development copy elsewhere.

Installing the app registers nothing per user — that would take a
postinstall script. Each user runs `container-mount fskit install`
once (it finds `/Applications/ContainerMount.app`, writes the launchd
agent plist, and registers the module) and turns the module on under
System Settings → General → Login Items & Extensions → File System
Extensions.

Core payload — the per-triple layout of
[install-layout.md](install-layout.md). Release host builds carry the
`fskit` feature (the client is also the app's executable) and
`packaged` (#4: the bundled servers count as already fetched). (The
planned `clap` feature, #5, will be set on release builds too.)

- `bin/container-mount` — host client/CLI
- `bin/uninstall-container-mount.sh`, `bin/update-container-mount.sh` — the
  receipt-driven remover and the `container-mount update` wrapper, shipped so
  the layout carries its own maintenance tools like Apple's container
  pkg does
- `libexec/container-mount/<triple>/container-mount` — the guest servers, one dir
  per guest platform (`aarch64-`/`x86_64-unknown-linux-musl` today),
  where `servers::server_dir_for` discovers them
- `libexec/container-plugins/mount/{config.toml,bin/mount,libexec/container-mount/<triple>/container-mount}`
  — the `container mount` plugin: a copy of the (signed) binary and
  the servers, produced by `install-all --no-fetch --plugin-dir
  <payload>/libexec/container-plugins` like container-distro's payload
  plugin; Apple's `container` shares the `/usr/local` root, so this is
  where it looks
- `share/doc/container-mount/{LICENSE,THIRD-PARTY-NOTICES.yaml}`
- `share/man/man1/container-mount*.1` — planned with the clap feature
  (#5): `clap_mangen` output staged via `install-man`, like
  container-distro's; not in 0.1.0

App payload: `ContainerMount.app` — the FSKit module (appex, with its
embedded provisioning profile), the agent (a copy of the client), and
its own copies of the guest servers in `Contents/Resources`, so the
three always share a wire fingerprint ([fskit.md](fskit.md#the-agent)).

Upgrades obsolete stale files the same way: Installer removes
receipt-owned paths the new payload doesn't carry. Uninstall is
`pkgutil`-receipt-driven (never a hardcoded list) over both receipts —
see the header of `packaging/uninstall-container-mount.sh`. Before the
app goes it runs `ContainerMount fskit uninstall` for the invoking
user, and it refuses while a `containermount` volume is mounted. container-mount keeps no
per-user state in 0.1.0; the planned per-user servers dir (#4) is the
first, and uninstall gains a keep/delete-data prompt with it.

## Self-update and fetch

`container-mount update` replaces the running binary from the client tarball
(digest-verified, codesign + same-team check on macOS) — except on a
pkg install, where the receipt's root holds the running binary: there
it downloads the signed `.pkg` (digest, `pkgutil --check-signature`,
installer team vs the installed binary's) and `exec`s into
Installer.app, which asks for admin rights itself. It never
self-elevates either way; `update-container-mount.sh` stays a thin
wrapper. A cargo copy elsewhere keeps the tarball path even when a pkg
is also installed. `container-mount fetch-servers` installs just the servers — the piece
`cargo install` can't provide and the download path for users who
only need the guest side (e.g. container-distro installs). It fetches
the bundle matching its own version and lands servers under
`<prefix>/libexec/container-mount/<triple>/`. Planned (#4): the
per-user servers dir when the prefix isn't writable, and `packaged`
builds counting the bundled servers as already fetched. The full semantics and the
embedder contract are in [install-layout.md](install-layout.md).

## Signing and notarization

CI has no keychain, so `release.yml` attaches `-unsigned` artifacts;
the maintainer adds the signed ones at draft review:

```bash
scripts/build-pkg-signed.sh                 # sources packaging/signing.local.conf
scripts/upload-release-artifacts.sh vX.Y.Z  # verifies, uploads, drops -unsigned
```

`packaging/signing.local.conf` is gitignored (see
`signing.conf.example`) and supplies the identities; the private keys
stay on the maintainer's Mac — CI signing is deliberately unwired,
same as container-distro.

The app needs one more input: a provisioning profile for the App ID
`io.github.daphnediane.container-mount.fskit` with the FSKit Module
capability (`FSKIT_PROFILE`, or the newest usable one in Xcode's
profile folder; `scripts/pkg/fskit-profile.sh` checks it). A signed
build resolves it before compiling — its team is stamped into the
binaries as the module/agent pin ([#31]) — and fails without one
unless `--no-fskit` is given. Notarizing requires a **Developer ID**
profile issued for `CODESIGN_IDENTITY`'s certificate, so the whole pkg
has one signer; a development profile only serves `--no-notarize` test
builds. Notarization covers the app through the pkg (the notary
service checks nested code), and the ticket is stapled to the pkg.
`upload-release-artifacts.sh` refuses a pkg without the app component
or whose app isn't Developer ID signed.

| What         | Identity                                                     | Tool                                          |
| ------------ | ------------------------------------------------------------ | --------------------------------------------- |
| host binary  | `Developer ID Application` (hardened runtime, `--timestamp`) | `codesign`                                    |
| app + module | the FSKit profile's certificate, plus the profile itself     | `codesign` (`scripts/pkg/fskit-app.sh`)       |
| `.pkg`       | `Developer ID Installer`                                     | `productbuild --sign`                         |
| tarball      | `Developer ID Application` detached signature (`.sig`)       | `codesign --detached --timestamp`             |
| tarball      | `GPG_KEY_ID` armored signature (`.asc`, optional)            | `gpg --detach-sign`                           |
| notarization | `NOTARY_PROFILE` keychain profile                            | `notarytool submit --wait` + `stapler staple` |

The tarball's `.sig` is a detached code signature of the archive
itself, so it verifies with `codesign --verify --detached=<file>.sig
<file>` against the same Apple PKI chain as the binary inside; the
`.asc` covers people who expect a PGP signature on a tarball. Both
are sidecars because the `{name}-{target}-v{version}.tar.gz` name is
fixed by the binstall metadata. That fixed name is also why unsigned
builds mangle the archive name (`-unsigned.tar.gz`) instead of
shipping the canonical name unsigned: the canonical assets only ever
appear in their final signed form, so a signed upload adds assets
instead of changing ones already on the release.
`upload-release-artifacts.sh` verifies the pkg signature, the `.sig`,
and the `.asc` when present, refuses to touch a release that is no
longer a draft, and deletes the `-unsigned` pkg and tarball CI
attached. The server bundle stays as CI built it — it has no signed
variant.

### Build provenance

`build-pkg.sh` is an orchestrator over `scripts/pkg/`: `name.sh`
computes artifact naming, `worktree.sh` manages build worktrees,
`build.sh` compiles, `collect.sh` gathers the binaries and every
source-tree input into the output dir, and `bundle.sh` signs and
assembles from the output dir alone (`sign.sh` is its signing
primitive). Because bundling is source-free, a build worktree only
has to span compile + collect.

- A clean checkout compiles inside a `git worktree` under `scratch/`
  — of the `v<version>` tag when it exists, else of HEAD — so
  uncommitted changes and a branch switch mid-build can't reach the
  artifacts. The worktree build prefers the tag's own `scripts/pkg/`
  helpers.
- Unanchored builds mangle their names ahead of `-unsigned`:
  `-<hash>` when HEAD isn't the tag, `-dirty` on a dirty tree. A
  canonical name always means tag content.
- Auto-detected signing only happens at the release tag. Elsewhere
  the build stays unsigned unless `--sign` is explicit, and `--sign`
  on an unanchored checkout refuses unless `--allow-dirty` is given
  (a test build).
- `--no-worktree` builds in place with the tag + clean requirement
  still enforced — CI uses it, since the runner's checkout is already
  the verified tag.
- Every run re-checks HEAD, version, and tree status before bundling,
  so a checkout that moved mid-build fails before anything is signed.

[#31]: https://github.com/daphnediane/container-mount/issues/31
