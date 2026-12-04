# FSKit front end

How a container's files appear as a real macOS mount point: a
sandboxed FSKit module that speaks the container-mount protocol, a
small unsandboxed agent that does the `container` work, and the mount
options that decide how much of the guest's view the host trusts —
symlinks above all. Tracked as [#7]; the `attach`/`detach` verbs that
drive it are [#20].

Written 2026-10-26 against macOS 27 / Xcode 27.1 and `container`
1.6.1. Facts marked *verified* were checked on that setup; everything
else is design intent. Companion to [protocol.md](protocol.md) (the
client that does the validating), [security.md](security.md), and
[mount-backends.md](mount-backends.md) (how a server gets into a
container at all).

## TL;DR

- **All Rust.** The module is a Rust executable built with `objc2`
  and `block2`: it subclasses FSKit's Objective-C classes directly and
  links the same `client` code the CLI uses. There is no Swift, no C
  ABI, and no bridge process. The FSKit declarations are our own
  (`src/fskit/sys.rs`), written against the SDK headers, so we don't
  wait for `objc2-fs-kit` releases (see [Bindings](#bindings)).
- **Generic URL resources**, like Apple's own `ftp` module (*verified*:
  `/System/Library/ExtensionKit/Extensions/com.apple.fskit.ftp.appex`
  declares `FSSupportsGenericURLResources` and `FSSupportedSchemes`):
  `mount -F -t containermount -o OPTIONS container-mount://TARGET DIR`.
- **The agent brokers the connection.** A sandboxed module can't run
  `container` or reach the apiserver, so `container-mount fskit agent`
  — a launchd agent with one Mach service — inspects the target,
  delivers and starts a server, dials it, and hands the module the
  connected fd and session token over XPC. The module does the
  handshake itself, so it verifies its own peer.
- **One app, one build.** `ContainerMount.app` carries the module, the
  agent (the app's own executable is the `container-mount` binary), and
  the guest servers, so all three always share a wire fingerprint.
- **Symlinks have three modes.** `guarded` (the default) confines
  every link to the volume, as the CLI does today. `shares` also lets
  links into the container's host shares resolve to the host path of
  that share — reach the guest already has. `native` passes targets
  through verbatim, for trusted distros whose links are meant to land
  on the host.
- **Even development builds need a provisioning profile.** System
  Settings won't keep a module enabled unless it claims the restricted
  `com.apple.developer.fskit.fsmodule` entitlement, and AMFI refuses to
  launch one that claims it without a profile ("No matching profile
  found"). A macOS App Development profile for the module's App ID
  covers local work; Developer ID distribution needs its own profile.
  Ad-hoc builds still compile and sign, but can't mount.

## Components

```text
 macOS                                                       Linux guest
+-------------------------------------------------------+   +-------------------+
| Finder / shell                                        |   |                   |
|      | VFS                                            |   |  container-mount  |
| +----v------------------------+  XPC: connect(target) |   |  serve --once     |
| | ContainerMount.appex        |----------------+      |   |  (root, vsock)    |
| | sandboxed FSKit module      |<-- fd + token -+      |   |        ^          |
| |  - mount options            |                |      |   |        |          |
| |  - client (validation)      |   +------------v----+ |   |        |          |
| +------------^----------------+   | fskit agent     | |   |        |          |
|              |                    | (unsandboxed,   | |   |        |          |
|              |  protocol over     |  launchd)       | |   |        |          |
|              |  the vsock fd      +--+--------------+ |   |        |          |
|              |                       | inspect, copy, |   |        |          |
|              |                       | exec, dial     |   |        |          |
+--------------|-----------------------|----------------+   +--------|----------+
               +-----------------------+---- apiserver containerDial ---+
```

1. `container mount attach web ~/mnt` (or a bare `mount -F …`) asks
   FSKit to load `container-mount://web` with the given options.
2. `loadResource` validates the URL and holds a pending volume; on
   macOS 27 the task options are delivered to `activate`, not to
   `loadResource` (*verified*: `taskOptions` at load is empty even with
   `-o` given; at `activate` it is `["-o", "…"]`), so the parse happens
   there. `activate` sends the agent `connect { target, user,
   read_only }`.
3. The agent does exactly what `container mount ls` does today —
   inspect, deliver, `exec -d … serve --once`, dial — and replies with
   the dialed fd, the token, and the container's share table (for
   `symlinks=shares`).
4. `activate` runs `Client::handshake` on the fd and finishes the
   volume. From then on the agent is out of the data path; the server
   exits when the volume unmounts and its one session ends.

### Session loss

The default policy is eject: after activation, terminal session loss
(EOF, a frame-read error, or a failed request write) makes the serving
module log the loss and exit. This applies equally to a container
stop/restart and a guest-server crash; the socket cannot distinguish
the cause, and a fresh server cannot reuse the old session's handles,
node ids, or watches. Request timeouts alone do not end the session;
sleep, VM pause, and a silent stall are not proof of disconnection.

The client delivers disconnect once, even if it happens before the
handler is registered, after failing pending calls and outside client
locks. Normal unmount suppresses eject; deactivation/unload closes the
session and releases the event handler. Closed sessions grant no new
read-cache/write-through coherency. Eject relies on FSKit tearing down
the mount and its existing caches/access when the serving module exits.
This was verified on macOS 27.2.1 / FSKit v3 for guest-server crash and container
stop with warmed file/directory caches: the mount disappeared and an
existing file descriptor returned `EIO`. A second mount remained usable,
and a fresh mount after container restart worked at the same mount point.
Normal unmount also ended its guest session. There is no reconnect,
automatic write replay, or in-place rebind.
Optional recovery policies and their mount option are deferred in #32.

### The module

`ContainerMount.appex`, bundle id
`io.github.daphnediane.container-mount.fskit`, built from
`src/bin/container-mount-fskit/` (cargo feature `fskit`):

- An ordinary Rust `main` registers our `FSUnaryFileSystem` subclass
  (`ContainerMountFileSystem`, the `EXExtensionPrincipalClass`) and
  calls Foundation's `NSExtensionMain(argc, argv)` — the same entry
  Apple's `ftp` module imports (*verified* with `nm -u`), with no
  linker `-e` override or constructor section needed.
- FSKit is linked through the one C function we call
  (`fs_errorForPOSIXError`), which also keeps it loaded for objc2's
  run-time class lookups.
- Sandboxed (required for app extensions), plus a
  `temporary-exception.mach-lookup.global-name` for the agent's
  service. No file or network entitlements: its only stream is the fd
  it is handed.

`Info.plist` `EXAppExtensionAttributes`:

| Key                                        | Value                      |
| ------------------------------------------ | -------------------------- |
| `EXExtensionPointIdentifier`               | `com.apple.fskit.fsmodule` |
| `FSShortName`                              | `containermount`           |
| `FSSupportedSchemes`                       | `[container-mount]`        |
| `FSSupportsGenericURLResources`            | true                       |
| `FSSupportsBlockResources`, `PathURLs`     | false                      |
| `FSActivateOptionSyntax.shortOptions`      | `o:` (as `ftp`)            |
| `FSRequiresSecurityScopedPathURLResources` | false                      |

`FSShortName` is the `-t` type and the `f_fstypename` (at most 15
bytes). The URL host is the target (container id or machine name);
nothing else in the URL is used, so a user name or path in it is
refused rather than silently ignored.

### The agent

`ContainerMount fskit agent` — the app's own executable — launched on
demand by launchd from
`~/Library/LaunchAgents/io.github.daphnediane.container-mount.agent.plist`
(`MachServices` = `io.github.daphnediane.container-mount.agent`). It
is the plugin's session code (`launch`: inspect, copy, `exec -d`,
dial) behind an XPC listener (`src/fskit/agent.rs`,
`src/bin/container-mount/plugin/fskit.rs`):

- **Request:** `{ op: "connect", target, user?, read_only }`.
- **Reply:** `{ fd, token (32 bytes), user, shares (JSON
  [[guest, host], …]) }` or `{ error }`.
- **Peer checks, both ways:** the agent requires `identifier
  "io.github.daphnediane.container-mount.fskit"` of every incoming
  connection, and the module requires `identifier
  "io.github.daphnediane.container-mount"` of the agent. A build
  stamped with `CONTAINER_MOUNT_TEAM_ID` adds `anchor apple generic
  and certificate leaf[subject.OU] = "<team>"` to both ([#31]). The
  team comes from the build, not the source: `build-fskit.sh` and the
  release pipeline set it from the provisioning profile, so a fork
  signing with its own team pins its own. An ad-hoc build is
  unstamped and pins the identifier only; it can't be enabled, so
  nothing relies on that weaker pin. `ContainerMount fskit
  requirements` prints both. These are defense in depth: any
  same-user process can already run `container mount`, the same reach
  as `container exec`.
- **Idle exit** a minute after its last request; launchd starts it
  again on the next lookup.

**The bundle.** `scripts/build-fskit.sh [--debug] [--profile PATH |
--adhoc] [--identity ID] [--install]` builds `target/fskit/ContainerMount.app`:

```text
ContainerMount.app/Contents/
  Info.plist                      io.github.daphnediane.container-mount
  MacOS/ContainerMount            the container-mount binary (agent)
  Resources/container-mount/<triple>/container-mount   guest servers
  Extensions/ContainerMount.appex/Contents/
    Info.plist                    the module (table above)
    MacOS/container-mount-fskit
```

Server discovery (`src/servers.rs`) maps an executable in
`X.app/Contents/MacOS/` to `X.app/Contents/Resources/container-mount/`.
Templates and entitlements live in `packaging/fskit/`. Two helpers
shared with the release pipeline do the work: `scripts/pkg/fskit-profile.sh`
picks the profile (`--profile`, or the newest usable one in Xcode's
profile folder, Developer ID before development) and checks that it
names the module's App ID, grants `fskit.fsmodule`, is unexpired, and
carries a certificate with a keychain identity; `scripts/pkg/fskit-app.sh`
assembles the bundle from built binaries and signs it inside-out
(module with its sandbox entitlements, then the app). The profile is
embedded as the module's `embedded.provisionprofile`, its App ID and
team entitlements are added, and the bundle is signed with that
certificate (hardened runtime, secure timestamp); the script then
checks both signatures against the team pin ([#31]) and that the
binaries were built to enforce it. `--adhoc` builds can't be enabled.

**Release packaging ([#30]).** Signed `.pkg` builds run the same two
helpers on the release binaries and ship the app as a second component
installed to `/Applications`, selected only on macOS 27 and later
([packaging.md](packaging.md#the-pkg)). The pkg registers nothing per
user: each user runs `container-mount fskit install` once (the CLI
finds `/Applications/ContainerMount.app`, then `~/Applications`) and
turns on the module in System Settings. A development copy in
`~/Applications` and the pkg's copy share bundle ids, so keep one.

`--install` copies the app to `~/Applications` and runs its own
`ContainerMount fskit install`, which writes the agent plist (pointing
at that copy, never a build tree, and never written through a planted
symlink), bootstraps it with `launchctl`, registers the module with
`lsregister` and `pluginkit -a`, and explains the one-time **System
Settings → General → Login Items & Extensions → File System
Extensions** switch. `fskit uninstall` reverses each step, and `fskit
status` shows both registrations.

**Why an agent, not a socket.** The alternative was a rendezvous Unix
socket whose path the module gets as a security-scoped `-o` option.
It needs no launchd job, but whether a sandboxed module may
`connect(2)` a granted socket path is undocumented, and `mount(8)`
would have to pass a path option through to FSKit. An XPC Mach service
with a lookup exception is the documented pattern, and it lets a bare
`mount -F` work without the plugin running.

## Mount options

FSKit hands the module `mount`'s arguments as `FSTaskOptions`
(`-o a,b=c` arrives as `-o` `a,b=c`; the unary-filesystem contract
adds `--rdonly` and `-f`). macOS 27 delivers them at `activate`, so
`src/fskit/options.rs` parses them there (a `loadResource`-time parse
still covers older systems, which pass them at load). An unknown or
malformed option fails the mount instead of being ignored. One
consequence: `name=` fixes the Finder volume name at
`initWithVolumeID:volumeName:`, which runs at `loadResource` — before
the options exist — so `name=` is only honored where options arrive
at load.

**Safe defaults, explicit relaxation.** Every default is the
conservative choice, and each relaxation is a named option the user
passes per mount, accepting the risk it states (see
[Security](#security)). Nothing relaxes implicitly: no option turns
on another, and `attach` never adds one the user didn't name.

| Option                 | Default  | Meaning                                |
| ---------------------- | -------- | -------------------------------------- |
| `symlinks=guarded`     | yes      | targets confined to the volume         |
| `symlinks=shares`      |          | guarded, plus host paths of shares     |
| `symlinks=native`      |          | targets verbatim (trusted guests)      |
| `user=NAME\|UID[:GID]` | plugin's | guest user that owns new files         |
| `owners=guest`         | yes      | real guest uid/gid                     |
| `owners=mapped`        |          | `user=`'s ids shown as the host user's |
| `xattrs=user`          | yes      | host names <-> guest `user.*`          |
| `xattrs=all`           |          | also other guest namespaces, verbatim  |
| `xattrs=off`           |          | no xattr ops (FSKit emulates)          |
| `rdonly` / `ro`        | no       | refuse every mutating op in the module |
| `suid` / `nosuid`      | `nosuid` | keep setuid/setgid bits (see below)    |
| `name=NAME`            | target   | volume name shown in Finder            |

The other standard `mount(8)` flags — `nobrowse`, `nodev`, `noexec`,
`owners`/`noowners` — belong to the kernel, not the module; the module
accepts and ignores them. A user's `mount -F` mounts
`nodev,nosuid,noowners,noatime` without being asked (observed on
macOS 27), as it does for external disks, and keeps `nodev,nosuid`
even when `-o dev,suid` is passed; only a root mount can lift them.
`attach` keeps those defaults and adds `nobrowse`.

**`suid`** is read by both. The module drops setuid and setgid from
the modes it presents unless the mount says `suid`; with it, the real
bits show, which is what `rsync -a` or a backup out of the mount needs
to copy them faithfully. Whether they're *honored* is the kernel's
call: a user's mount stays `nosuid`, so the bits are only displayed,
but `sudo mount -F -o suid` makes a guest-root setuid binary run as
host root. That is the risk the option names.

**`dev`** changes nothing: FSKit has no `rdev`, so devices are always
presented as empty regular files.

### Symlinks

macOS resolves symlinks in the kernel, against the *host's* root, so
whatever text `readSymbolicLink` returns decides where a path walk
lands. A guest link is guest data: in a hostile container
`/etc/x -> /Users/me/.ssh` is an attack, while in a trusted distro
with the home share at the same path it's exactly what the user
wants. One rule can't serve both, hence the modes.

**`guarded` (default).** Today's [`symlink::confine`]: resolve the
target lexically with chroot semantics inside the guest root
(absolute means from the root, `..` stops at the root), then emit it
relative to the link's directory. The result can never climb above
the volume root, so the kernel never leaves the mount. A link into a
host share lands on the share's mountpoint inside the volume, which
the server presents as an empty directory.

**`shares`.** As `guarded`, but when the resolved target falls inside
one of the container's virtiofs shares (from `container inspect`:
`destination` in the guest, `source` on the host), the module returns
the host path instead: `/Users/me/src/x` from guest share
`/Users/me -> /Users/me` stays `/Users/me/src/x`, and a share
`/work -> /Volumes/Data/work` turns `/work/a` into
`/Volumes/Data/work/a`. Everything else stays confined. This is the
mode for distros that link into their host mounts. It adds no new
host reach: the guest can already read and write those paths through
its own share. The match is on whole components after lexical
resolution, so `/Users/meow` doesn't match a share at `/Users/me` and
`/Users/me/../x` doesn't count as inside it. What happens past the
share's root follows host rules, including host symlinks inside it —
exposure the share created, not this mode.

**`native`.** Targets verbatim, as the guest kernel stores them. For
trusted distros and machines whose links are meant to name host
paths: links to the host home, to other container-mount mounts, or
to anything else the user mounts where the guest expects it. A
relative link that climbs past the volume root lands beside the mount
point on the host, and an absolute one lands wherever it names. The
module still never *follows* a link itself; only the host kernel and
host tools do, with the user's own permissions. Opting in is per
mount and explicit (see [Security](#security)).

**Creating links** from the host stores the target verbatim in every
mode — the host user's own text. Reading it back goes through the
mode like any other link.

**Depth must match the kernel's view.** `confine` emits `..` steps
counted from the link's directory, so the module must know that
directory's real depth *in the mount* as the kernel sees it.
Overestimating it would let a relative target climb out. Each item
records its parent item and name rather than a path, so renames
carry their subtrees along. Symlink items are keyed by (parent, name),
not by node: a hard-linked symlink at two depths is two items. Hard
links to directories don't exist on Linux.

### Owners

**`noowners` (the macOS default) is the intended mode.** The kernel
ignores ownership on the volume: every item appears owned by whoever
looks, and only the mode bits apply. That is the Mac convention for
removable and network volumes, and it fits a container: guest uids
mean nothing on the host. Host-created files are still owned by the
session user in the guest (`user=`, resolved by `LookupUser`), as with
`copy`. It hides no data the mounting user lacks already —
`container exec -u` reaches every guest file regardless of owner — and
it keeps guest uids from ever acting as host accounts.

**`-o owners`** makes the kernel enforce the ownership the module
presents, against the host's own uids and gids. That is rarely what
you want: guest uid 0 is host root, an image's uid 70 or 501 is
whichever Mac account (`_www`, the first user) holds that number, and
group ids land on host groups the same way. Those accounts get owner
or group access to the matching guest files through the mount, and
the mounting user is shut out of guest-root files. `nosuid` still
keeps a guest file from running *as* any of them. Use it only where
the ids line up on purpose — container-distro provisions the guest
user with the host uid — and then pick how the module presents them:

- `owners=guest`: the real guest uid/gid.
- `owners=mapped`: items owned by the `user=` guest user are shown as
  the mounting host user's; everything else keeps its real ids.

Under `noowners` the `owners=` choice has no visible effect.

### Xattrs

Linux xattr names need a namespace (`user.`, `security.`, `trusted.`,
`system.`), while macOS names (`com.apple.quarantine`,
`com.apple.FinderInfo`) have none, so a raw passthrough fails every
Finder copy. `xattrs=user` maps host name `N` to guest `user.N` and
lists only `user.*`, which is Samba's convention for macOS attributes on
Linux. `xattrs=all` additionally exposes the other guest namespaces
under their own names (`security.selinux`), writable as the guest-root
server allows. `xattrs=off` reports none and lets FSKit fall back.

## Bindings

The module needs about twenty FSKit types: `FSUnaryFileSystem` and its
operations protocol, `FSResource`/`FSGenericURLResource`,
`FSTaskOptions`, `FSProbeResult`, `FSContainerStatus`, `FSVolume` and
its operations protocols (base, path-conf, open/close, read/write,
xattr), `FSItem`, `FSItemAttributes`, the get/set attribute requests,
`FSFileName`, `FSDirectoryEntryPacker`, `FSStatFSResult`,
`FSMutableFileDataBuffer`, and `FSVolumeSupportedCapabilities`.

| Option                       | Why not (or why)                           |
| ---------------------------- | ------------------------------------------ |
| own declarations on `objc2`  | chosen -- see below                        |
| `objc2-fs-kit` 0.3.2         | no macOS 27 API until objc2's next release |
| Swift module + C ABI         | two languages, an ABI to keep safe         |
| `fskit-native` 0.1           | read-only: writes fail `EROFS`             |
| `fskit-rs` 0.2 + FSKitBridge | loopback TCP bridge -- any local user      |
| `swift-bridge` / `swift-rs`  | still Swift, plus codegen                  |
| raw runtime, no `objc2`      | re-implements the block ABI per reply      |

`objc2-fs-kit` is generated mechanically from the SDK headers by
objc2's translator. Version 0.3.2 covers the macOS 15.4/26
`FSVolume.Operations` API. The macOS 27 `Handler` protocols,
`FSContext`, and `FSVolume.DataCacheHandler` are on objc2's main
branch (the Xcode 27 update, 2026-09-24) but unreleased. Writing the
subset ourselves with `extern_class!`/`extern_protocol!` keeps the
dependency set to `objc2`, `block2`, and `objc2-foundation`, all from
the same project. Those are pre-1.0 but the de facto runtime bindings,
pinned to their minor (semver-major) versions in `Cargo.toml`. The
module adopts the macOS 27 `Handler` protocols only
(`FSVolumeHandler`, `FSVolumeXattrHandler`,
`FSVolumeOpenCloseHandler`, `FSVolumeReadWriteHandler`): `container`
is only partially featured on macOS 26 anyway, so the appex builds and
declares `LSMinimumSystemVersion`/`MACOSX_DEPLOYMENT_TARGET` 27.0
while the `container-mount` plugin binary stays at 26.0 ([#27]).
`FSVolumeDataCacheHandler` is adopted too: opens grant
read-cache/write-through coherency (never write-back), and server
inotify events (`CAP_EVENTS`) become `setCacheStateForItem`
invalidations — `Invalidate` also purges a directory's name cache,
`Revoke` starts reclamation ([#8]).

**macOS 27 dropped `FSVolumeOperations` from FSKit's image** — the
deprecated predecessor of `FSVolumeHandler`; the module once
re-registered it at run time, and the Handler port makes that
unnecessary. The Handler surface differs in two ways: every callback
except read/write takes an `FSContext` (the caller's ids — unused
today), and replies carry `FSVolumeHandlerResult` subclasses with the
post-operation attributes FSKit wants up front (`FSLookupItemResult`,
`FSRenameItemResult`, …), which costs a `Getattr` or two per mutating
call where the old API asked for none. `FSFreeSpace` is left `nil`,
letting FSKit fall back to `volumeStatistics`. Two unit tests guard
the bindings: registering the classes runs objc2's debug checks (every
method under a protocol is that protocol's own, and every required one
is present), and every implemented method's type encoding is compared
with FSKit's, since objc2 doesn't compare signatures and a mismatch is
undefined behavior at call time.

The `fskit` feature pulls these in only for macOS targets, so the
musl server build and a default `cargo install` never compile them.

## Item model

- An item is an `FSItem` subclass holding the server `NodeId`, its
  parent item and name (for symlink depth), and the last attributes.
- `lookupItem` -> `Lookup` (single component, as FSKit already
  guarantees); `reclaimItem` -> `Forget` with the lookup count the
  item accumulated.
- `enumerateDirectory` -> `ReadDir`, which returns entries *with*
  attributes. Server cookies pass through as FSKit cookies, and the
  verifier is the directory's mtime+ctime, so a changed directory
  restarts enumeration.
- `getAttributes` maps `Attr` to `FSItemAttributes`. Linux and Darwin
  agree on mode bits and file types. FSKit reserves file ids 0 and 1
  and gives the root 2. Files on the root's guest filesystem keep their
  inode number; files on any other guest filesystem (a tmpfs, an
  overlay) get a 63-bit hash of `(dev, ino)` with the top bit set, since
  their inode numbers overlap and host tools read equal ids as hard
  links (`src/fskit/present.rs`). That needed `dev` in the protocol's
  `Attr`.
- **Presented modes drop setuid and setgid** unless the mount says
  `suid` ([Mount options](#mount-options)). User mounts come up
  `nosuid` already; stripping by default means a root mount, or a
  future mount path that loses the kernel default, still can't run a
  guest-root setuid binary as host root without the user asking for
  it. **Devices are shown as empty regular
  files**: FSKit has no `rdev`, and a device node the host kernel
  opened itself would bypass the server. FIFOs and sockets keep their
  type (host-local, harmless).
- `open`/`close` -> `Open`/`Release` per mode set, `read`/`write` ->
  positional `Read`/`Write` capped at `MAX_IO`.
- Errors surface as `NSPOSIXErrorDomain` with the Darwin errno from
  `Error::darwin_errno`; a lost connection is `EIO` on every
  subsequent call (reconnect is future work).
- The volume is case-sensitive (`FSVolume.CaseFormat.sensitive`) and
  reports the server's `StatFs`.

## Security

To land in [security.md](security.md) with the code:

- **New host surface:** a launchd Mach service that starts a root file
  server in any running container for any same-user caller that passes
  the peer check — the reach `container exec` already gives, and the
  plugin's own trade-off.
- **The module is the trusted side,** exactly like the CLI: it links
  `client.rs`, so frames, names, attributes, and link targets get the
  same validation. Guest data reaches the host kernel only through it.
- **Symlink modes are a trust decision.** `guarded` keeps the CLI's
  guarantee: no path walk through the mount lands on the host.
  `shares` widens that only to host paths the guest already reaches.
  `native` drops the guarantee, so its docs say so next to the option,
  `list` reports it, and `attach` requires it to be named explicitly
  every time — it is never implied by another setting.
- **Finder, Quick Look, and Spotlight** parse guest files once they're
  mounted: `attach` mounts `nobrowse` unless told otherwise.
- **Ownership is ignored by default** (`noowners`, see
  [Owners](#owners)): no new reach for the mounting user, who already
  has `container exec -u`. `-o owners` hands guest-owned files to the
  host accounts with the same ids, so it is for id-aligned distros
  only.
- **`suid` is an explicit opt-in** at both layers: the module keeps
  setuid/setgid only when asked, and the kernel honors them only on a
  root mount that also asked. Together they let a guest-root setuid
  binary run as host root — acceptable for a trusted distro image the
  user would run anyway, never a default.
- **Read-only** (`rdonly`) is enforced in the module, before any
  request goes out, not only by the kernel flag; a server-side
  read-only mode (mount-backends) is the stronger version for
  snapshots.
- **Ad-hoc builds** only check that the bundle builds and signs; they
  can't be enabled. Profile-signed builds pin the peer's team as well
  as its identifier ([The agent](#the-agent)); ad-hoc ones carry no
  team to pin.

## Phases

| Phase | Scope                                                                  | Exit criteria                              |
| ----- | ---------------------------------------------------------------------- | ------------------------------------------ |
| 0     | this document; option parsing and symlink modes in the lib             | unit tests                                 |
| 1     | bindings, volume, agent, ad-hoc bundle, `fskit install`                | `ls -R` over a mounted alpine container    |
| 1     | remaining checks: live mount options; `-o suid` ([#28])                | live-mount checks pass                     |
| 2     | writes: create, mkdir, rename, remove, setattr, links, xattrs ([#29])  | Finder copy in and out, `git clone` inside |
| 3     | `attach`/`detach`/`list` ([#20])                                       | `container mount web ~/mnt`                |
| 4     | Developer ID signing, `.pkg` payload, notices, team pin ([#30], [#31]) | notarized pkg installs a mountable app     |
| 5     | inotify events -> `FSVolumeDataCacheHandler` ([#8])                    | guest edits show without remount           |
| later | reconnect ([#32])                                                      | TBD                                        |

## Open questions

Answered by the first mount (alpine, macOS 27, development-signed
module): the dialed vsock fd works inside the module's sandbox, and
the kernel flags reach the kernel (`nosuid,nodev,noowners` by
default, `-o owners` honored). A caution found during the #29 write
checks: FSKit sometimes hands callbacks `FSItem` objects it
synthesized itself rather than our `Item` subclass (seen on
`getAttributes` during a rename), so `item()` walks the isa chain —
`downcast_ref` panics on them, and a panic inside an ObjC method is
an abort that takes the mount down.

Answered by the first rebuild (2026-12-01): enabling the module does
**not** persist — replacing the app drops both its pluginkit
registration and the System Settings switch, so every reinstall needs
`fskit install` and the toggle again.

Answered by the first notarized pkg (2026-12-03, macOS 27.2.1): Apple's
notary service accepts the module signed with a Developer ID
provisioning profile carrying `fskit.fsmodule` (no issues in the
log), Gatekeeper accepts the stapled pkg, and the installed
`/Applications` copy registers, enables, and serves mounts with the
team pins in force.

[#7]: https://github.com/daphnediane/container-mount/issues/7
[#8]: https://github.com/daphnediane/container-mount/issues/8
[#20]: https://github.com/daphnediane/container-mount/issues/20
[#27]: https://github.com/daphnediane/container-mount/issues/27
[#28]: https://github.com/daphnediane/container-mount/issues/28
[#29]: https://github.com/daphnediane/container-mount/issues/29
[#30]: https://github.com/daphnediane/container-mount/issues/30
[#31]: https://github.com/daphnediane/container-mount/issues/31
[#32]: https://github.com/daphnediane/container-mount/issues/32
[`symlink::confine`]: ../../src/symlink.rs
