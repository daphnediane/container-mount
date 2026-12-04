#!/bin/sh
# Compile the release binaries in DIR — pure build step, nothing
# copied out (pkg/collect.sh gathers outputs afterward): the two static
# musl guest servers, then the host client and the FSKit module, both
# with the `fskit` and `packaged` features — the client is also ContainerMount.app's
# executable (docs/design/fskit.md "The bundle"). Prefers `cargo
# auditable` for the host binaries so they embed their dep tree
# (`cargo audit bin` can scan an installed copy — interim until native
# cargo SBOM embedding lands). To reuse an existing build, don't invoke
# this at all — that's the orchestrator's --skip-build.
#
# $CONTAINER_MOUNT_TEAM_ID (from pkg/fskit-profile.sh, via the
# orchestrator) stamps the team the module and agent pin (#31); empty
# for unsigned builds.
set -eu

dir=${1:?"usage: $0 DIR"}
cd "$dir"

step() { printf '\n==> %s\n' "$*"; }

for TARGET_TRIPLE in aarch64-unknown-linux-musl x86_64-unknown-linux-musl; do
    step "cargo build --release --target $TARGET_TRIPLE"
    cargo build --release --target "$TARGET_TRIPLE"
done

CARGO="cargo build"
if command -v cargo-auditable >/dev/null; then
    CARGO="cargo auditable build"
else
    echo "  (no cargo auditable — the host binaries won't embed their dep tree; recommended for releases)"
fi
export CONTAINER_MOUNT_TEAM_ID="${CONTAINER_MOUNT_TEAM_ID:-}"
# The client runs on 26; the FSKit module adopts the macOS 27
# FSVolumeHandler API, so it is built — and declared — for 27 only.
step "$CARGO --release --features fskit,packaged (client${CONTAINER_MOUNT_TEAM_ID:+, team $CONTAINER_MOUNT_TEAM_ID})"
# Same features for both, so the second build reuses the library.
FEATURES=fskit,packaged
MACOSX_DEPLOYMENT_TARGET=26.0 $CARGO --release --features $FEATURES --bin container-mount
step "$CARGO --release --features $FEATURES (module)"
MACOSX_DEPLOYMENT_TARGET=27.0 $CARGO --release --features $FEATURES --bin container-mount-fskit
