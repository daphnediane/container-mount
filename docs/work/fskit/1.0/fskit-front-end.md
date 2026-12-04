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

Status: phases 0-3 and cache invalidation are done and verified live
on macOS 27 with a development-signed module. Phase 4 is done and
verified (2026-12-03): the signed `.pkg` ships `ContainerMount.app` to
`/Applications` on macOS 27+, signed with a Developer ID provisioning
profile and notarized with the pkg; the module/agent pin each other's
team ([#30], [#31]). A notarized test pkg installed, registered with
`container-mount fskit install`, and mounted, read, and wrote an
alpine container. Left for 1.0: polish found in alpha use; recovery
policies stay deferred in #32.

[#7]: https://github.com/daphnediane/container-mount/issues/7
[fskit.md]: ../../../design/fskit.md
[#30]: https://github.com/daphnediane/container-mount/issues/30
[#31]: https://github.com/daphnediane/container-mount/issues/31
