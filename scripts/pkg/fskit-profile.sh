#!/bin/sh
# Pick and check the provisioning profile that signs ContainerMount.app
# (docs/design/fskit.md "The bundle"), printing eval-able variables:
#
#   FSKIT_PROFILE   the profile's path
#   FSKIT_KIND      developer-id or development
#   FSKIT_TEAM      its team ID (the module/agent pin, #31)
#   FSKIT_APP_ID    TEAM.io.github.daphnediane.container-mount.fskit
#   FSKIT_IDENTITY  SHA-1 of the keychain identity to sign the app with
#
#   fskit-profile.sh [--profile PATH] [--kind developer-id|development|any]
#                    [--identity ID]
#
# A profile must be signed, unexpired, for the module's App ID, grant
# com.apple.developer.fskit.fsmodule, and be issued for a certificate
# whose identity is in the keychain. Without --profile, the newest
# usable one in Xcode's profile folders wins, Developer ID before
# development. --kind narrows what's acceptable (default any).
# --identity (a name or SHA-1, e.g. $CODESIGN_IDENTITY) requires the
# profile to be issued for that identity's certificate, so one signer
# covers the whole release.
set -eu

MODULE_ID=io.github.daphnediane.container-mount.fskit
PROFILE_DIRS="$HOME/Library/Developer/Xcode/UserData/Provisioning Profiles
$HOME/Library/MobileDevice/Provisioning Profiles"

PROVISIONING=
KIND_WANTED=any
WANT_IDENTITY=
while [ $# -gt 0 ]; do
    case "$1" in
        --profile) PROVISIONING="${2:?--profile needs a path}"; shift ;;
        --kind) KIND_WANTED="${2:?--kind needs a value}"; shift ;;
        --identity) WANT_IDENTITY="${2:?--identity needs a value}"; shift ;;
        *) echo "usage: $0 [--profile PATH] [--kind developer-id|development|any] [--identity ID]" >&2; exit 2 ;;
    esac
    shift
done
case "$KIND_WANTED" in
    developer-id | development | any) ;;
    *) echo "$0: --kind must be developer-id, development, or any" >&2; exit 2 ;;
esac

die() { echo "fskit-profile: $*" >&2; exit 1; }

IDENTITIES=$(security find-identity -v -p codesigning)
# The SHA-1 of the keychain identity named (or fingerprinted) $1.
identity_sha() {
    printf '%s\n' "$IDENTITIES" | awk -v id="$1" '
        $2 ~ /^[0-9A-F]{40}$/ {
            name = $0; sub(/^[^"]*"/, "", name); sub(/"[^"]*$/, "", name)
            if ($2 == toupper(id) || name == id) { print $2; exit }
        }'
}
WANT_SHA=
if [ -n "$WANT_IDENTITY" ]; then
    WANT_SHA=$(identity_sha "$WANT_IDENTITY")
    [ -n "$WANT_SHA" ] || die "no codesigning identity \"$WANT_IDENTITY\" in the keychain"
fi

PLIST=$(mktemp)
LIST=$(mktemp)
trap 'rm -f "$PLIST" "$LIST"' EXIT
claim() { plutil -extract "$1" raw -o - "$PLIST" 2>/dev/null; }

# Load a profile and check its claims; sets TEAM, APP_ID, CERT, and
# KIND, or WHY on failure.
inspect() {
    security cms -D -i "$1" > "$PLIST" 2>/dev/null \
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
    [ "$KIND_WANTED" = any ] || [ "$KIND" = "$KIND_WANTED" ] \
        || { WHY="a $KIND profile, not $KIND_WANTED"; return 1; }
    CERT=
    count=$(claim DeveloperCertificates) || count=0
    i=0
    while [ "$i" -lt "$count" ]; do
        sha=$(claim "DeveloperCertificates.$i" | base64 -d \
            | openssl x509 -inform der -noout -fingerprint -sha1 | sed 's/.*=//; s/://g')
        if [ -n "$WANT_SHA" ]; then
            [ "$sha" = "$WANT_SHA" ] && { CERT=$sha; break; }
        elif printf '%s\n' "$IDENTITIES" | grep -q "$sha"; then
            CERT=$sha
            break
        fi
        i=$((i + 1))
    done
    if [ -z "$CERT" ]; then
        if [ -n "$WANT_SHA" ]; then
            WHY="not issued for $WANT_IDENTITY"
        else
            WHY="none of its certificates has an identity in the keychain"
        fi
        return 1
    fi
}

if [ -n "$PROVISIONING" ]; then
    [ -f "$PROVISIONING" ] || die "no such profile: $PROVISIONING"
    inspect "$PROVISIONING" || die "$PROVISIONING: $WHY"
else
    printf '%s\n' "$PROFILE_DIRS" | while IFS= read -r dir; do
        [ -d "$dir" ] && ls -t "$dir"/*.provisionprofile "$dir"/*.mobileprovision 2>/dev/null
    done > "$LIST" || true
    BEST=
    for pass in developer-id development; do
        [ "$KIND_WANTED" = any ] || [ "$KIND_WANTED" = "$pass" ] || continue
        while IFS= read -r candidate; do
            if inspect "$candidate" && [ "$KIND" = "$pass" ]; then
                BEST=$candidate
                break
            fi
        done < "$LIST"
        [ -n "$BEST" ] && break
    done
    [ -n "$BEST" ] || die "no usable ${KIND_WANTED#any} provisioning profile for $MODULE_ID \
in Xcode's profile folder — create one (DEV.md \"The FSKit app\") and put it \
there, or pass its path"
    PROVISIONING=$BEST
    inspect "$PROVISIONING"
fi

# Shell-quote each value so `eval "$(fskit-profile.sh …)"` is safe.
shq() { printf "'%s'" "$(printf '%s' "$1" | sed "s/'/'\\\\''/g")"; }
printf 'FSKIT_PROFILE=%s\nFSKIT_KIND=%s\nFSKIT_TEAM=%s\nFSKIT_APP_ID=%s\nFSKIT_IDENTITY=%s\n' \
    "$(shq "$PROVISIONING")" "$(shq "$KIND")" "$(shq "$TEAM")" \
    "$(shq "$APP_ID")" "$(shq "$CERT")"
