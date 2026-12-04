# Release process

Releases are git tags; the tag-push workflow attaches the built
artifacts — the macOS installer .pkg, the `cargo-binstall` client
tarball, the guest-server bundle, the CycloneDX SBOM, and
`THIRD-PARTY-NOTICES.yaml` ([packaging]). Same conventions as
container-distro's [release
process](https://github.com/daphnediane/container-distro/blob/main/docs/design/release.md).

## Versioning

- One version for the package, in the root `Cargo.toml`
  (`[package].version`); the `container-mount` binary and library share it.
- [SemVer]: `MAJOR.MINOR.PATCH`. Pre-1.0, minor bumps (`0.x.0`) may
  break CLI and wire-protocol behavior; patch bumps (`0.x.y`) are
  fixes only. The wire protocol has its own version (`proto::VERSION`,
  in the handshake and the embedded stamp) — bumping it is a protocol
  change, not just a release.
- Tags are `v<version>` (`v0.1.0`), annotated. Maintenance branches
  are `release/<major>.<minor>` (`release/0.1`).
- **Only tagged commits carry a clean `X.Y.Z` version.** Every other
  commit carries a prerelease suffix: `main` sits at
  `<next-minor>.0-dev` and `release/X.Y` at `<next-patch>-dev`, so a
  dev build can't be mistaken for a release.

## Cutting a release (from `main`)

1. Run the gate: `scripts/release-gate.sh` — fmt, clippy on host
   (with and without `fskit`) *and* both musl targets, release musl
   builds, `cargo test` (with and without `fskit`), an ad-hoc
   `ContainerMount.app` build, shell syntax, `cargo audit`, `cargo
   deny`, `THIRD-PARTY-NOTICES.yaml` freshness (regenerate with `cargo
   bundle-licenses -f yaml --features fskit -p THIRD-PARTY-NOTICES.yaml
   -o THIRD-PARTY-NOTICES.yaml` if stale; `-p` keeps the hand-filled
   objc2 license texts), `tests/e2e.sh` when an OCI
   engine is up, and `tests/plugin-e2e.sh` when Apple `container` is
   running (`PLUGIN_E2E_MACHINE=1` adds the slow machine target — run
   it at least once per release). Confirm [work] lists only still-open work and the
   docs reflect what shipped.
2. Update `CHANGELOG.md`: rename the running `## X.Y.Z-dev` section to
   `## X.Y.Z -- YYYY-MM-DD` and audit it against `git log --oneline
   v<prev>..HEAD`. Commit before releasing — `cargo release` needs a
   clean tree.
3. Preview then cut:

   ```bash
   cargo release release                  # dry run: 0.1.0-dev -> 0.1.0
   cargo release release -x --no-confirm  # commits "chore: release X.Y.Z",
                                          # tags vX.Y.Z
   ```

   (`[package.metadata.release]` config: `publish = false`, `push =
   false`, `allow-branch = ["main", "release/*"]` — publish and push
   stay manual.)
4. Create the maintenance branch on the tag: `git branch release/X.Y
   vX.Y.Z`.
5. Push: `git push origin main release/X.Y vX.Y.Z`.
6. The tag push runs `.github/workflows/release.yml`: verify tag ==
   package version, re-run tests, `scripts/build-pkg.sh`, draft GitHub
   Release with the changelog section as notes and the `-unsigned`
   artifacts attached. CI has no signing keychain — rebuild signed and
   replace before publishing:

   ```bash
   scripts/build-pkg-signed.sh                 # worktree of the tag; signs +
                                               # notarizes/staples; tarball
                                               # gets .sig (+.asc)
   scripts/upload-release-artifacts.sh vX.Y.Z  # verifies them and swaps
                                               # the signed artifacts in
                                               # for the unsigned ones
   ```

   Review the draft and publish (`gh release edit vX.Y.Z
   --draft=false`).
7. Publish to crates.io from a clean worktree of the tag, after the
   GitHub Release is public (a crates.io install fetches its servers
   from it):

   ```bash
   git worktree add --detach scratch/publish vX.Y.Z
   (cd scratch/publish && cargo publish --dry-run && cargo publish)
   git worktree remove scratch/publish
   ```

   `cargo release` keeps `publish = false`: the upload can't be undone,
   so it stays a deliberate step. 0.x releases carry no stability
   promise beyond semver's; the 1.0 commitment is [work]'s item.
8. Close the issues the release resolves, naming `vX.Y.Z` in each
   comment.
9. Re-open development on `main`:

   ```bash
   cargo release version X.Y.0-dev -x --no-confirm
   git commit -am "chore: start X.Y development"
   git push
   ```

   The same commit starts a fresh `## X.Y.0-dev` CHANGELOG section.

## Patch releases (on `release/X.Y`)

Same as container-distro: if the branch head is still the last tag,
open the patch dev cycle first (`cargo release version X.Y.Z-dev -x
--no-confirm`, commit `chore: start X.Y.Z development`); cherry-pick
fixes with `-x`; draft the changelog section from the branch commits;
`cargo release release -x --no-confirm`; push branch + tag; publish
the draft; re-open the dev cycle.

## Changelog

`CHANGELOG.md` records user-facing changes per release, newest first —
`## X.Y.Z -- YYYY-MM-DD` sections grouped Added / Changed / Fixed. The
top section is the running draft (`## X.Y.Z-dev`) fed as work lands;
at release time it's renamed and audited, so the changelog stays the
permanent record and `docs/work/` stays a list of work that remains.

[packaging]: packaging.md
[SemVer]: https://semver.org
[work]: ../work/
