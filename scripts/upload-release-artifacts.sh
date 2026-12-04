#!/bin/sh
# Upload the signed release artifacts (scripts/build-pkg-signed.sh
# output under scratch/pkg/) over the GitHub draft release for a tag,
# replacing the unsigned build CI attached. Usage:
#
#   scripts/upload-release-artifacts.sh vX.Y.Z
#
# The server bundle isn't touched: it has no signed variant, so CI's
# copy stays. Signed uploads also require the pkg to carry
# ContainerMount.app, Developer ID signed.
set -eu
cd "$(dirname "$0")/.."

tag=${1:?"usage: $0 vX.Y.Z"}
version=${tag#v}

# Signed uploads add assets to a draft; a published release's assets
# must never be swapped — people may hold their bytes already.
gh release view "$tag" --json isDraft --jq .isDraft | grep -qx true || {
    echo "$tag is not a draft release — refusing to modify it" >&2
    exit 1
}
pkg="scratch/pkg/container-mount-$version.pkg"
tarball="scratch/pkg/container-mount-aarch64-apple-darwin-v$version.tar.gz"
sig="$tarball.sig"
asc="$tarball.asc"

[ -f "$pkg" ] || { echo "missing $pkg — run scripts/build-pkg-signed.sh first" >&2; exit 1; }
[ -f "$tarball" ] || { echo "missing $tarball — run scripts/build-pkg-signed.sh first" >&2; exit 1; }
[ -f "$sig" ] || { echo "missing $sig — run scripts/build-pkg-signed.sh first" >&2; exit 1; }
pkgutil --check-signature "$pkg" | grep -q "Developer ID Installer" || {
    echo "$pkg is not Developer-ID signed — refusing to upload it as the signed asset" >&2
    exit 1
}
# A release ships ContainerMount.app (macOS 27+), signed for
# distribution: a --no-fskit or development-profile test build is not
# the release.
xar -tf "$pkg" | grep -qx 'container-mount-app.pkg/Payload' || {
    echo "$pkg carries no ContainerMount.app component (a --no-fskit build?) — refusing to upload it" >&2
    exit 1
}
app=scratch/pkg/app-root/ContainerMount.app
codesign -dvv "$app" 2>&1 | grep -q "^Authority=Developer ID Application" || {
    echo "$app (the pkg's app) is not Developer ID signed — refusing to upload it" >&2
    exit 1
}
xcrun stapler validate -q "$pkg" || {
    echo "$pkg has no stapled notarization ticket (a --no-notarize build?) — refusing to upload it" >&2
    exit 1
}
codesign --verify --detached="$sig" "$tarball" || {
    echo "$sig does not verify against $tarball — refusing to upload it" >&2
    exit 1
}
if [ -f "$asc" ]; then
    gpg --batch --verify "$asc" "$tarball" || {
        echo "$asc does not verify against $tarball — refusing to upload it" >&2
        exit 1
    }
fi

files="$pkg $tarball $sig"
[ -f "$asc" ] && files="$files $asc"
gh release upload "$tag" --clobber $files
# The CI-built unsigned artifacts have no place on a signed release.
gh release delete-asset "$tag" "container-mount-$version-unsigned.pkg" -y 2>/dev/null || true
gh release delete-asset "$tag" "container-mount-aarch64-apple-darwin-v$version-unsigned.tar.gz" -y 2>/dev/null || true
