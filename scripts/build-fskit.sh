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

MODULE_ID=io.github.daphnediane.container-mount.fskit
PROFILE_DIRS="$HOME/Library/Developer/Xcode/UserData/Provisioning Profiles
$HOME/Library/MobileDevice/Provisioning Profiles"

[ -n "$ADHOC" ] && [ -n "$PROVISIONING" ] && die "--adhoc and --profile conflict"

PROFILE_PLIST=$(mktemp)
trap 'rm -f "$PROFILE_PLIST"' EXIT
claim() { plutil -extract "$1" raw -o - "$PROFILE_PLIST" 2>/dev/null; }

# Load a profile and check its claims: signed, unexpired, for this
# module, granting fsmodule, and issued for a certificate whose
# identity is in the keychain. Sets TEAM, APP_ID, CERT, and KIND
# (developer-id or development); says why on failure.
inspect() {
    security cms -D -i "$1" > "$PROFILE_PLIST" 2>/dev/null \
        || { WHY="not a signed provisioning profile"; return 1; }
    TEAM=$(claim Entitlements.com\\.apple\\.developer\\.team-identifier) || TEAM=
    APP_ID=$(claim Entitlements.com\\.apple\\.application-identifier) || APP_ID=
    [ -n "$TEAM" ] && [ "$APP_ID" = "$TEAM.$MODULE_ID" ] \
        || { WHY="for ${APP_ID:-no App ID}, not TEAM.$MODULE_ID"; return 1; }
    [ "$(claim Entitlements.com\\.apple\\.developer\\.fskit\\.fsmodule)" = true ] \
        || { WHY="doesn't grant com.apple.developer.fskit.fsmodule"; return 1; }
    [ "$(claim ExpirationDate)" \> "$(date -u +%Y-%m-%dT%H:%M:%SZ)" ] \
        || { WHY="expired"; return 1; }
    KIND=development
    [ "$(claim ProvisionsAllDevices)" = true ] && KIND=developer-id
    CERT=
    count=$(claim DeveloperCertificates) || count=0
    i=0
    while [ "$i" -lt "$count" ]; do
        sha=$(claim "DeveloperCertificates.$i" | base64 -d \
            | openssl x509 -inform der -noout -fingerprint -sha1 | sed 's/.*=//; s/://g')
        if printf '%s\n' "$IDENTITIES" | grep -q "$sha"; then CERT=$sha; break; fi
        i=$((i + 1))
    done
    [ -n "$CERT" ] || { WHY="none of its certificates has an identity in the keychain"; return 1; }
}

if [ -z "$ADHOC" ]; then
    IDENTITIES=$(security find-identity -v -p codesigning)
    if [ -n "$PROVISIONING" ]; then
        [ -f "$PROVISIONING" ] || die "no such profile: $PROVISIONING"
        inspect "$PROVISIONING" || die "$PROVISIONING: $WHY"
    else
        # Newest first; the first Developer ID one wins, else the first
        # development one.
        BEST=
        for KIND_WANTED in developer-id development; do
            [ -n "$BEST" ] && break
            printf '%s\n' "$PROFILE_DIRS" | while IFS= read -r dir; do
                [ -d "$dir" ] && ls -t "$dir"/*.provisionprofile "$dir"/*.mobileprovision 2>/dev/null
            done > "$PROFILE_PLIST.list" || true
            while IFS= read -r candidate; do
                if inspect "$candidate" && [ "$KIND" = "$KIND_WANTED" ]; then
                    BEST=$candidate
                    break
                fi
            done < "$PROFILE_PLIST.list"
        done
        rm -f "$PROFILE_PLIST.list"
        [ -n "$BEST" ] || die "no usable provisioning profile for $MODULE_ID in Xcode's \
profile folder — create a Developer ID one (DEV.md \"The FSKit app\") and put it \
there, or pass --profile PATH (--adhoc builds can't mount)"
        PROVISIONING=$BEST
        inspect "$PROVISIONING"
    fi
    [ -n "$IDENTITY" ] || IDENTITY=$CERT
    echo "profile: $PROVISIONING ($KIND, team $TEAM)"
fi
[ -n "$IDENTITY" ] || IDENTITY=-

VERSION=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)
# CFBundleVersion must be numeric: pluginkit treats `0.2.0-dev` as no
# version, so any other bundle with our id would outrank it.
BUNDLE_VERSION=${VERSION%%[-+]*}
CARGO_PROFILE=
[ "$PROFILE" = release ] && CARGO_PROFILE=--release

step "cargo build ($PROFILE, --features fskit)"
# The plugin binary runs on 26; the FSKit module adopts the macOS 27
# FSVolumeHandler API, so it is built — and declared — for 27 only.
MACOSX_DEPLOYMENT_TARGET=26.0 cargo build $CARGO_PROFILE --features fskit \
    --bin container-mount
MACOSX_DEPLOYMENT_TARGET=27.0 cargo build $CARGO_PROFILE --features fskit \
    --bin container-mount-fskit

step "guest servers"
scripts/build-servers.sh

OUT=target/fskit/ContainerMount.app
C="$OUT/Contents"
X="$C/Extensions/ContainerMount.appex/Contents"
step "assemble $OUT"
rm -rf "$OUT"
mkdir -p "$C/MacOS" "$X/MacOS"
for PLIST in App:"$C" Module:"$X"; do
    sed -e "s/@VERSION@/$VERSION/g" -e "s/@BUNDLE_VERSION@/$BUNDLE_VERSION/g" \
        "packaging/fskit/${PLIST%%:*}-Info.plist" > "${PLIST#*:}/Info.plist"
done
install -m 0755 "target/$PROFILE/container-mount" "$C/MacOS/ContainerMount"
install -m 0755 "target/$PROFILE/container-mount-fskit" "$X/MacOS/container-mount-fskit"
for TARGET in aarch64-unknown-linux-musl x86_64-unknown-linux-musl; do
    mkdir -p "$C/Resources/container-mount/$TARGET"
    install -m 0755 "target/$TARGET/release/container-mount" \
        "$C/Resources/container-mount/$TARGET/container-mount"
done

# Inside out: the module (with its sandbox), then the app, whose main
# executable takes the bundle id as its identifier — the one the module
# pins for the agent (src/fskit/agent.rs).
step "codesign ($IDENTITY)"
if [ -n "$PROVISIONING" ]; then
    # The profile only authorizes entitlements that name its App ID and
    # team, so those join the checked-in set.
    ENTITLEMENTS=target/fskit/Module.entitlements
    cp packaging/fskit/Module.entitlements "$ENTITLEMENTS"
    /usr/libexec/PlistBuddy \
        -c "Add :com.apple.application-identifier string $APP_ID" \
        -c "Add :com.apple.developer.team-identifier string $TEAM" \
        "$ENTITLEMENTS"
    cp "$PROVISIONING" "$X/embedded.provisionprofile"
else
    ENTITLEMENTS=packaging/fskit/Module-adhoc.entitlements
    echo "no --profile: the module builds and signs, but can't be enabled or mounted" >&2
fi
if [ "$IDENTITY" = - ]; then
    set --
else
    set -- --options runtime --timestamp
fi
codesign --force --sign "$IDENTITY" "$@" \
    --identifier io.github.daphnediane.container-mount.fskit \
    --entitlements "$ENTITLEMENTS" "$C/Extensions/ContainerMount.appex"
# `container mount attach` with no DIR calls FSClient.mountSingleVolume,
# which needs fskit.mount. The entitlement is restricted — an ad-hoc
# signed binary carrying it is killed at launch, so only a profile
# build applies it; ad-hoc `attach` just reports the missing right.
APP_ENTS=/dev/null
[ -n "$PROVISIONING" ] && APP_ENTS=packaging/fskit/App.entitlements
codesign --force --sign "$IDENTITY" "$@" \
    --entitlements "$APP_ENTS" "$C/MacOS/ContainerMount"
codesign --force --sign "$IDENTITY" "$@" "$OUT"
codesign --verify --deep --strict "$OUT"
echo "built $OUT ($VERSION)"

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
