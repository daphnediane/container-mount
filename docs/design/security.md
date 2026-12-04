# container-mount — threat model

What container-mount protects, what it deliberately doesn't, and the
trust-boundary rules for anyone changing code on either side.

## The shape

A `container-mount serve` process runs as **root inside the guest** and
serves the guest's whole root filesystem over a socket. A host
`container-mount` client connects, proves a shared 32-byte token (and makes
the server prove it back), then issues filesystem operations. Whoever
launches the server — the `container mount` plugin for each command,
or an embedder such as container-distro — supplies the transport,
generates the token, and passes the client its arguments.

## Deliberate trade-offs (not bugs)

- **The server is a root daemon for its guest.** Serving `/etc/shadow`
  to the host user is the point — the same reach as `exec`/`cp` as
  root, which whoever can launch the server already has.
- **The client trusts its launcher.** `CONTAINER_MOUNT_TOKEN`, `--socket`,
  and `--peer-requirement` come from whoever spawned it — a hostile
  launcher gains nothing it didn't already have (it launched us).
- **The guest server trusts its launcher.** Whoever can `exec` inside
  the guest as root controls it anyway.
- **TCP listeners are token-only.** `--listen tcp:`/`--tcp` exist for
  engines that publish ports, not sockets; there is no peer-identity
  check on TCP, so the token is the only gate. Bind loopback and
  prefer the unix transport wherever the engine supports it.
- **The `container mount` plugin reaches every running container.**
  The apiserver's dial route answers any same-user process for any
  running container, with no create-time opt-in — the same reach as
  `container exec`, which the plugin also uses. The token is still the
  gate on the stream; container-distro's `files: off` is policy, not a
  wall (see [mount-backends.md](mount-backends.md#security-notes)).
- **Copy-delivered servers are guest-swappable until they start.**
  `container copy` lands the per-command server owned by the host uid.
  Under an existing `/root` (`0700`) only guest root can reach it; in
  images without `/root` (`FROM scratch`) the created parent is
  `0755`, so a guest process running as that uid could replace the
  binary between the copy and root's `exec`. The server deletes its
  copy once running, which narrows the window but doesn't close it.
  The risk is guest-internal (guest uid to guest root): everything
  that protects the host is in the client.
- **Directory copies out keep only links that stay in the copied
  tree.** Confinement to the guest root says nothing once a subtree
  lands in `~/out`, where `../../etc/passwd` names a real host file. A
  guest link is recreated on the host only if its target is relative
  and canonical — every `..` before any name, no more of them than the
  link is deep — so `..` only climbs real copied directories and every
  name lands inside (a lexical check alone is fooled by `y -> .` then
  `y/../etc`). Absolute and escaping links are skipped and listed.
  Host files open `O_NOFOLLOW` and existing directories must be real
  directories, so a planted host symlink is never written through;
  setuid, setgid, and sticky bits are dropped. Copies *in* write guest
  links verbatim — guest data, confined by the client on every read.
- **`USER@`/`--user` pick a home and an owner, not permissions.** The
  plugin's user decides where relative paths land and who owns new
  files; the server still reads and writes as guest root, so
  `alice@web:/etc/shadow` reads. Same reach as `container exec`; real
  per-user access checks would be a separate, opt-in server mode.
- **Guest root sees the session token.** The server's initial
  environment stays readable in `/proc/<pid>/environ` to guest root —
  who already has every file the token unlocks.
- **The FSKit agent starts servers for any same-user caller that
  passes its peer pin.** `ContainerMount fskit agent` is a launchd Mach
  service that inspects, copies into, and execs a root server in any
  running container, then hands back the stream and token — the
  plugin's own reach. It pins the module's code identifier and the
  module pins the agent's; a profile-signed build also requires an
  Apple-issued certificate from the team it was signed by (stamped at
  build time, #31), so a binary carrying our identifier but signed by
  another team or ad-hoc fails the pin. An unstamped (ad-hoc) build
  pins the identifier only, but can't be enabled or mount. Either way
  a same-user process could run `container mount` itself
  ([fskit.md](fskit.md#the-agent)). The pkg installs the app
  root-owned in `/Applications`, so the agent plist `fskit install`
  writes points at an executable the user can't replace; a
  development copy in `~/Applications` is user-writable, like any
  other per-user tool.
- **FSKit mounts ignore ownership by default.** A user's `mount -F`
  comes up `noowners` (with `nosuid,nodev`), the macOS convention for
  removable volumes: every guest file appears owned by whoever looks,
  and only mode bits apply, so guest-root-only files such as
  `/etc/shadow` are readable through the mount. That is no new reach
  for the mounting user, who can already `container exec -u` as any
  guest user, but the mount point should stay under a private
  directory (`~/mnt`), since other host users who can reach it get the
  same view. `-o owners` turns enforcement on against *host* ids: guest
  uid 0 is host root, and image uids and gids land on whichever Mac
  accounts and groups share the number, which then get owner or group
  access to those files — so it is only for distros whose ids are
  aligned with the host on purpose ([fskit.md](fskit.md#owners)).
- **`-o suid` keeps guest setuid/setgid bits.** FSKit mount defaults
  are the safe ones and each relaxation is a named, per-mount opt-in;
  `suid` is the sharpest. The module strips the bits unless asked. A
  user's mount stays kernel-`nosuid` regardless, so there the bits are
  only shown (for faithful `rsync -a` copies), but a root mount with
  `-o suid` runs a guest-root setuid binary as host root — guest
  content choosing host-root code. Only for images the user would run
  as root anyway ([fskit.md](fskit.md#mount-options)).
- **`symlinks=native` turns guest link text into host paths.** The
  mount option exists for trusted distros whose links are meant to name
  host paths, and it drops the confinement guarantee for that mount:
  the host kernel resolves guest-chosen targets anywhere, with the
  user's permissions. It is per mount and never the default.
  `symlinks=shares` widens confinement only to host paths the guest's
  own virtiofs shares already reach ([fskit.md](fskit.md#symlinks)).
  The modes govern only what the host reads back and follows. Writing
  a link from the host stores its text verbatim in every mode (relative
  or absolute, dangling or not), and the guest sees exactly that text.
- **Symlink confinement is a display/export guarantee, not a jail.**
  It keeps a *mount* or `get` from silently landing on a host path; a
  user with guest access can always create links — the client just
  refuses to follow them out of the guest root.

## What the client enforces

Every check lives client-side so an embedder can't accidentally skip
it:

1. **Socket placement** — for managed paths, the directory chain is
   opened `O_DIRECTORY|O_NOFOLLOW` and must be private to the user (or
   a sticky shared dir for the temp root); the leaf must be a socket
   owned by the user or root.
2. **Peer identity (macOS, when `--peer-requirement` is given)** —
   after `connect(2)`, the peer's audit token must satisfy the
   code-signing requirement. This is what makes the check-then-connect
   race irrelevant: a swapped path or foreign listener fails *after*
   connect, on the live process, with no TOCTOU.
3. **Mutual handshake** — fresh nonces each way; `mac_c` is compared
   in constant time. A guest-local process that can reach the socket
   still can't use it without the token. Both sides also require the
   same protocol `version` and, before 1.0, the same `wire`
   fingerprint, so mismatched builds fail closed at the hello.
4. **Server output is untrusted** — frames are capped (16 MiB) before
   allocation; names must be single components (no `/`, NUL,
   `.`/`..`); symlink targets are rewritten to stay inside the guest
   root before anything host-side resolves them; in-flight requests
   are bounded and calls time out.
5. **Apiserver identity (plugin dial)** — the XPC connection to
   `com.apple.container.apiserver` is pinned with
   `xpc_connection_set_peer_code_signing_requirement` (Apple's signed
   release build, team `UPBK2H6LZM`) before the dial request goes
   out, so a look-alike Mach service can't hand the client a stream.
   A guest process (even root) squatting the dialed vsock port fails
   the handshake, and the plugin refuses rather than retrying.
   Internals the plugin depends on are listed, with their version gate,
   in [container-internals.md](container-internals.md).
6. **The FSKit module is the same trusted side** — it links
   `client.rs`, so a mount gets every check above, and it adds the
   mount-only ones: link targets presented under the mount's symlink
   mode, with relative ones counted from the item tree the kernel walked
   (never deeper than the volume; a server that claims a directory
   is its own ancestor is refused); setuid/setgid dropped from presented
   modes unless the mount opts in with `suid`, even though user mounts
   come up `nosuid,nodev` already; devices shown as plain files; file ids unique per volume, so files on
   different guest filesystems never pose as hard links; `rdonly`
   refused in the module before any request goes out; and unknown mount
   options failing the mount rather than being ignored
   ([fskit.md](fskit.md)). Terminal session loss makes the serving module
   exit rather than retain a mount with no cache-invalidation channel.
   On macOS 27.2.1 / FSKit v3, guest-server crash and container stop removed
   the mount and made an existing cached-file descriptor fail with `EIO`.
   A guest can end its own session (and therefore its mount), but cannot
   select a host process to terminate or trigger a reconnect/write replay.
   Silent stalls and request timeouts do not trigger eject, so this is
   not bounded liveness detection or a guest-durability guarantee.

<!-- cspell:ignore UPBK2H6LZM -->

## What the server enforces

- A Unix-socket listener sits in a `0700` root-owned directory so
  guest users can't reach it (vsock and TCP listeners: below).
- `CONTAINER_MOUNT_TOKEN` (or the variable `--token-env` names) is read
  from the environment and cleared before serving; it never appears on
  a command line. The plugin uses a per-command name because `container
  exec -e` can't override a variable the target already defines.
- User lookups (`LookupUser`, `serve --user`) only ever pick guest ids
  and a guest path. libc's lookups follow `/etc/passwd` as the guest
  itself would; the fallback reads `/etc/passwd` and `/etc/group` by
  no-follow `openat` on served filesystems only, capped at 4 MiB. The
  host never trusts the returned home beyond "an absolute guest path"
  and resolves it through the usual confinement.
- vsock listeners (`--listen vsock:`) use ports below 1024, which need
  `CAP_NET_BIND_SERVICE` — unprivileged guest processes can't squat
  them. `--once` exits only after an *authenticated* session ends, so
  a guest process that connects first can't end the host's server.
- All filesystem access is `*at()`-relative to `O_PATH|O_NOFOLLOW`
  fds — no host path is ever opened by name.
- Idle exit: no client within 30 s of start, or 30 s after the last
  client.
- virtiofs/pseudo filesystems (`proc`, `sysfs`, `devtmpfs`,
  `virtiofs`, …) present as empty read-only directories — the server
  must not serve host shares back to the host. Hidden mountpoints
  likewise refuse writes (`EROFS`) and present no xattrs.
- Optional ops (`Copy`/`CopyRange`/`Seek`/`Fallocate`/xattrs) act only
  through `O_PATH` node fds and per-connection file handles — same
  confinement as the base ops, no paths. `Copy` creates exclusively
  (`EEXIST`); a partial copy is unlinked before the error returns.
- xattrs pass all namespaces through, including `trusted.*` and
  `security.*` — they're file content, and the server is guest root
  anyway. The host treats *values* as guest-controlled, like file
  data; mapping guest names onto host-reserved `com.apple.*` attrs is
  a host-side policy decision, not a passthrough.

## Release/download integrity

- `fetch-servers`/`update` verify the GitHub-API-reported SHA-256
  digest of each asset before installing; a mismatched or undigested
  download is refused (or loudly warned, never silent).
- `update` on macOS additionally checks `identifier
  "io.github.daphnediane.container-mount" and anchor apple generic` on the
  download, and refuses a team-ID mismatch with the installed copy
  without explicit consent.
- `install-all`/`install-plugin` **copy** the binary and servers into
  `container`'s root-owned plugin dir — a symlink there would let the
  user who owns the build output replace what every user's `container
  mount` runs, and an existing symlink at a destination is removed,
  not written through. Servers must carry our own version's stamp.
  When the dir isn't user-writable the file ops alone re-run as
  `sudo <self> install-plugin --plugin-dir ROOT --from BIN --server
  TRIPLE:PATH…` — every input explicit, so sudo's env reset can't
  change what lands; `container` is resolved as the invoking user
  first. Uninstall deletes only the files install writes, under a
  `config.toml` carrying our marker.
- On a pkg install `update` takes the signed `.pkg` instead: digest,
  `pkgutil --check-signature`, and the installer team against the
  installed binary's (consent on mismatch, and for an unsigned CI
  pkg), then `exec`s `open -a /System/Library/CoreServices/Installer.app`
  — our process is replaced, so nothing of ours runs during the
  privileged install, and Installer.app collects the password.
- `update` never self-elevates, refuses to run as root, and refuses
  to replace a copy under a container-plugins dir — that copy is
  refreshed by `install-all` (ours) or its embedder's installer.
- `fetch-servers` installs the bundle matching the binary's own
  version — client and server are lock-step — into the prefix
  `libexec` dir, after the same digest + stamp verification;
  `install-plugin` additionally refuses a server whose stamp's
  protocol or `wire` differs from its own. A per-user servers dir for
  unwritable prefixes is planned (#4); being user-writable, it would
  be acceptable only because just that user's sessions consume it. An
  explicit server-path override, if added, is a `--dev` seam only.
- `CONTAINER_MOUNT_RELEASES_URL` is a **dev-only** seam honored only behind
  `--dev` on that invocation — an env var alone can never redirect
  release downloads.

## Rules for changes on this boundary

- New transports get the same defense-in-depth treatment (leaf/dir
  hygiene first, identity proof after connect, handshake last).
- Any seam that could redirect a download, disable a check, or weaken
  confinement must hang off `--dev`, never a bare environment
  variable.
- Don't oversell: doc language should say "confined," "read-only,"
  and "checked," not "sandboxed," "hardened," or "isolated" — the
  guest root is the boundary by design.
