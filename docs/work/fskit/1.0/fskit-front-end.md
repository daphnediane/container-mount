# FSKit filesystem front-end

- **Issue:** [#7]
- **Milestone:** `1.0`

The original motivation (`\\wsl$`-style mounts in Finder). Design:
[fskit.md]. A pure-Rust module on `objc2` (our own FSKit declarations,
no Swift and no C ABI) links the validating client directly; the
unsandboxed `ContainerMount fskit agent` brokers the connect/launch
and passes the dialed fd and token over XPC. Mount options choose the
symlink mode (`guarded`, `shares`, `native`), owners, xattrs, and
read-only.

Status: phases 0-1 are written and unit-tested (options, symlink modes,
item tree, file ids, bindings and protocol conformance, agent,
`scripts/build-fskit.sh`), and a development-signed module mounts an
alpine container end to end (lookup, readdir, getattr, read). Next: the rest of the
phase 1 checks (symlink modes, `rdonly`, options), then the remaining
phases in [fskit.md].

[#7]: https://github.com/daphnediane/container-mount/issues/7
[fskit.md]: ../../../design/fskit.md
