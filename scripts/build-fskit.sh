#!/bin/sh
# Build ContainerMount.app — the FSKit module, the agent that brokers its
# connections, and this build's guest servers, all one build so their
# wire fingerprints match — and optionally install it
# (docs/design/fskit.md).
#
#   scripts/build-fskit.sh [--debug] [--profile PATH | --adhoc] [--identity ID] [--install]
#
# --debug       debug profile: objc2 then checks every FSKit protocol
#               method we implement against the framework's own list
# --profile     provisioning profile granting the module's App ID
#               (io.github.daphnediane.container-mount.fskit) the
#               `com.apple.developer.fskit.fsmodule` entitlement. Without
#               it the module can't be enabled in System Settings, and
#               macOS refuses to launch a module that claims the
#               entitlement unprovisioned — so a mountable build needs
#               one, even for testing (DEV.md "The FSKit app"). Default:
#               the newest usable one in Xcode's profile folder, Developer
#               ID before development (a Developer ID profile isn't tied
#               to registered Macs).
# --adhoc       no profile, ad-hoc signed: checks that the bundle builds
#               and signs, but the module can't be enabled or mounted
# --identity    codesign identity; default: the profile's certificate
#               that's in the keychain
# --install     copy to ~/Applications/ContainerMount.app and register it
#               (`ContainerMount fskit install`)
#
# Output: target/fskit/ContainerMount.app
set -eu
cd "$(dirname "$0")/.."

PROFILE=release
IDENTITY=
PROVISIONING=
ADHOC=
INSTALL=
while [ $# -gt 0 ]; do
    case "$1" in
        --debug) PROFILE=debug ;;
        --identity) IDENTITY="${2:?--identity needs a value}"; shift ;;
        --profile) PROVISIONING="${2:?--profile needs a path}"; shift ;;
        --adhoc) ADHOC=1 ;;
        --install) INSTALL=1 ;;
        *) echo "usage: $0 [--debug] [--profile PATH | --adhoc] [--identity ID] [--install]" >&2; exit 2 ;;
    esac
    shift
done

step() { printf '\n==> %s\n' "$*"; }
die() { echo "build-fskit: $*" >&2; exit 1; }

[ -n "$ADHOC" ] && [ -n "$PROVISIONING" ] && die "--adhoc and --profile conflict"

# Profile selection and checks live in pkg/fskit-profile.sh, shared
# with the release build.
FSKIT_PROFILE= FSKIT_TEAM= FSKIT_APP_ID= FSKIT_IDENTITY= FSKIT_KIND=
if [ -z "$ADHOC" ]; then
    eval "$(scripts/pkg/fskit-profile.sh ${PROVISIONING:+--profile "$PROVISIONING"})"
    [ -n "$IDENTITY" ] || IDENTITY=$FSKIT_IDENTITY
    echo "profile: $FSKIT_PROFILE ($FSKIT_KIND, team $FSKIT_TEAM)"
fi

VERSION=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)
CARGO_PROFILE=
[ "$PROFILE" = release ] && CARGO_PROFILE=--release

# The module and agent pin each other to the signing team (#31); an
# ad-hoc build has none and pins the identifier only.
CONTAINER_MOUNT_TEAM_ID=$FSKIT_TEAM
export CONTAINER_MOUNT_TEAM_ID
step "cargo build ($PROFILE, --features fskit${FSKIT_TEAM:+, team $FSKIT_TEAM})"
# The plugin binary runs on 26; the FSKit module adopts the macOS 27
# FSVolumeHandler API, so it is built — and declared — for 27 only.
MACOSX_DEPLOYMENT_TARGET=26.0 cargo build $CARGO_PROFILE --features fskit \
    --bin container-mount
MACOSX_DEPLOYMENT_TARGET=27.0 cargo build $CARGO_PROFILE --features fskit \
    --bin container-mount-fskit

step "guest servers"
scripts/build-servers.sh

# Assembly and signing live in pkg/fskit-app.sh, shared with the
# release bundling step.
OUT=target/fskit/ContainerMount.app
if [ -n "$ADHOC" ]; then
    set --
else
    set -- --profile "$FSKIT_PROFILE" --identity "$IDENTITY" \
        --app-id "$FSKIT_APP_ID" --team "$FSKIT_TEAM"
fi
SERVERS=target/fskit/servers
rm -rf "$SERVERS"
for TARGET in aarch64-unknown-linux-musl x86_64-unknown-linux-musl; do
    mkdir -p "$SERVERS/$TARGET"
    cp "target/$TARGET/release/container-mount" "$SERVERS/$TARGET/"
done
scripts/pkg/fskit-app.sh --out "$OUT" --version "$VERSION" \
    --agent "target/$PROFILE/container-mount" \
    --module "target/$PROFILE/container-mount-fskit" \
    --servers "$SERVERS" --templates packaging/fskit "$@"

if [ -n "$INSTALL" ]; then
    DEST="$HOME/Applications/ContainerMount.app"
    if mount | grep -q '(containermount'; then
        echo "a containermount volume is mounted — unmount it before reinstalling" >&2
        exit 1
    fi
    step "install $DEST"
    mkdir -p "$HOME/Applications"
    rm -rf "$DEST"
    ditto "$OUT" "$DEST"
    "$DEST/Contents/MacOS/ContainerMount" fskit install
fi
