#!/bin/sh
# Assemble and sign ContainerMount.app from already-built pieces — no
# source checkout or cargo needed, so both scripts/build-fskit.sh and
# the release bundling step (pkg/bundle.sh) use it
# (docs/design/fskit.md "The bundle").
#
#   fskit-app.sh --out APP --version VER --agent BIN --module BIN
#                --servers DIR --templates DIR
#                [--profile PATH --identity ID --app-id ID --team TEAM]
#
# --agent       the container-mount binary (becomes MacOS/ContainerMount)
# --module      the container-mount-fskit binary (the appex executable)
# --servers     a dir of <triple>/container-mount guest servers
# --templates   packaging/fskit (Info.plist templates, entitlements)
# --profile …   sign for real: embed the profile in the module, add its
#               App ID + team entitlements, and sign everything with
#               ID (hardened runtime, timestamped). The four go together
#               — pkg/fskit-profile.sh prints them. Without them the
#               bundle is ad-hoc signed: it builds, but can't be
#               enabled or mount.
set -eu

step() { printf '\n==> %s\n' "$*"; }
die() { echo "fskit-app: $*" >&2; exit 1; }

OUT= VERSION= AGENT= MODULE= SERVERS= TEMPLATES=
PROFILE= IDENTITY= APP_ID= TEAM=
while [ $# -gt 0 ]; do
    case "$1" in
        --out) OUT=$2 ;;
        --version) VERSION=$2 ;;
        --agent) AGENT=$2 ;;
        --module) MODULE=$2 ;;
        --servers) SERVERS=$2 ;;
        --templates) TEMPLATES=$2 ;;
        --profile) PROFILE=$2 ;;
        --identity) IDENTITY=$2 ;;
        --app-id) APP_ID=$2 ;;
        --team) TEAM=$2 ;;
        *) die "unknown argument $1" ;;
    esac
    shift 2
done
for v in OUT VERSION AGENT MODULE SERVERS TEMPLATES; do
    eval "[ -n \"\${$v}\" ]" || die "--$(echo "$v" | tr 'A-Z' 'a-z') is required"
done
if [ -n "$PROFILE$IDENTITY$APP_ID$TEAM" ]; then
    [ -n "$PROFILE" ] && [ -n "$IDENTITY" ] && [ -n "$APP_ID" ] && [ -n "$TEAM" ] \
        || die "--profile, --identity, --app-id, and --team go together"
fi
case "$OUT" in
    *.app) ;;
    *) die "--out must name a .app bundle (got $OUT)" ;;
esac

# CFBundleVersion must be numeric: pluginkit treats `0.2.0-dev` as no
# version, so any other bundle with our id would outrank it.
BUNDLE_VERSION=${VERSION%%[-+]*}

C="$OUT/Contents"
X="$C/Extensions/ContainerMount.appex/Contents"
step "assemble $OUT"
rm -rf "$OUT"
mkdir -p "$C/MacOS" "$X/MacOS"
for PLIST in App:"$C" Module:"$X"; do
    sed -e "s/@VERSION@/$VERSION/g" -e "s/@BUNDLE_VERSION@/$BUNDLE_VERSION/g" \
        "$TEMPLATES/${PLIST%%:*}-Info.plist" > "${PLIST#*:}/Info.plist"
done
install -m 0755 "$AGENT" "$C/MacOS/ContainerMount"
install -m 0755 "$MODULE" "$X/MacOS/container-mount-fskit"
found=
for dir in "$SERVERS"/*/; do
    triple=$(basename "$dir")
    [ -f "$dir/container-mount" ] || continue
    mkdir -p "$C/Resources/container-mount/$triple"
    install -m 0755 "$dir/container-mount" "$C/Resources/container-mount/$triple/container-mount"
    found=1
done
[ -n "$found" ] || die "no <triple>/container-mount servers under $SERVERS"

# Inside out: the module (with its sandbox), then the app, whose main
# executable takes the bundle id as its identifier — the one the module
# pins for the agent (src/fskit/agent.rs).
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
if [ -n "$PROFILE" ]; then
    step "codesign ($IDENTITY, team $TEAM)"
    # The profile only authorizes entitlements that name its App ID and
    # team, so those join the checked-in set.
    ENTITLEMENTS=$WORK/Module.entitlements
    cp "$TEMPLATES/Module.entitlements" "$ENTITLEMENTS"
    /usr/libexec/PlistBuddy \
        -c "Add :com.apple.application-identifier string $APP_ID" \
        -c "Add :com.apple.developer.team-identifier string $TEAM" \
        "$ENTITLEMENTS"
    cp "$PROFILE" "$X/embedded.provisionprofile"
    # `container mount attach` with no DIR calls
    # FSClient.mountSingleVolume, which needs fskit.mount. The
    # entitlement is restricted — an ad-hoc signed binary carrying it is
    # killed at launch, so only a profile build applies it.
    APP_ENTS=$TEMPLATES/App.entitlements
else
    step "codesign (ad-hoc)"
    echo "no profile: the module builds and signs, but can't be enabled or mounted" >&2
    IDENTITY=-
    ENTITLEMENTS=$TEMPLATES/Module-adhoc.entitlements
    APP_ENTS=
fi
# sign PATH [codesign args…] — hardened runtime and a secure timestamp
# (both required for notarization) whenever a real identity signs.
sign() {
    target=$1
    shift
    [ "$IDENTITY" = - ] || set -- --options runtime --timestamp "$@"
    codesign --force --sign "$IDENTITY" "$@" "$target"
}
sign "$C/Extensions/ContainerMount.appex" \
    --identifier io.github.daphnediane.container-mount.fskit \
    --entitlements "$ENTITLEMENTS"
# codesign rejects an empty entitlements file, so ad-hoc passes none.
if [ -n "$APP_ENTS" ]; then
    sign "$C/MacOS/ContainerMount" --identifier io.github.daphnediane.container-mount \
        --entitlements "$APP_ENTS"
else
    sign "$C/MacOS/ContainerMount" --identifier io.github.daphnediane.container-mount
fi
sign "$OUT"
codesign --verify --deep --strict "$OUT"

# The pins the module and agent enforce on each other (#31) must hold
# for the signatures just made — fail the build, not the first mount.
if [ -n "$PROFILE" ]; then
    pin="anchor apple generic and certificate leaf[subject.OU] = \"$TEAM\""
    codesign --verify --strict \
        -R="identifier \"io.github.daphnediane.container-mount.fskit\" and $pin" \
        "$C/Extensions/ContainerMount.appex"
    codesign --verify --strict \
        -R="identifier \"io.github.daphnediane.container-mount\" and $pin" "$OUT"
    # And the binaries must have been built to enforce it.
    pins=$("$C/MacOS/ContainerMount" fskit requirements)
    printf '%s\n' "$pins" | grep -qF "certificate leaf[subject.OU] = \"$TEAM\"" \
        || die "the agent wasn't built with CONTAINER_MOUNT_TEAM_ID=$TEAM (it pins: $pins)"
fi
echo "built $OUT ($VERSION)"
