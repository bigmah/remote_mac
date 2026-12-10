#!/bin/zsh
# Build the two pieces an app embeds to share its Mac with the remotemac crate: the camera system
# extension and the microphone driver. They carry the embedding app's bundle identifier, so that is
# an input here and not something this repository decides.
#
#   RM_BUNDLE_ID=com.example.app scripts/build-native.sh [local|team] [output folder]
#
#     local   ad-hoc signed (the default). The driver works; macOS will not load a camera extension
#             that no developer team has signed, so this is for checking that everything builds.
#     team    signed by RM_TEAM (from the environment, else Config/Local.xcconfig) with automatic
#             provisioning. Needed for the camera.
#
# Output (default build/native):
#   <RM_BUNDLE_ID>.CameraExtension.systemextension   → <App>.app/Contents/Library/SystemExtensions/
#   RemoteMacAudio.driver                            → <App>.app/Contents/Resources/
#
# The app that embeds them is signed by the same team, with the entitlement
# com.apple.developer.system-extension.install and the application group <team>.<RM_BUNDLE_ID>, and
# has NSSystemExtensionUsageDescription in its Info.plist. An app that re-signs what it embeds (for
# Developer ID, say) must keep the extension's own entitlements: native/CameraExtension/
# CameraExtension.entitlements with $(TeamIdentifierPrefix)$(RM_APP_GROUP) filled in.
#
# RM_BUILD_NUMBER sets the extension's build number (default: the time now). macOS only replaces an
# installed camera extension with a newer one.
#
# RM_BUILD_DIR is a folder to build in, in place of this repository: what the project is made
# from is copied there, and the Xcode project, what it builds on the way and the build's log stay
# there. For an app that builds from a copy of this repository it should leave as it found it,
# such as the one cargo fetched.
set -euo pipefail
cd "$(dirname "$0")/.."

die() { print -u2 -- "error: $*"; exit 1; }

mode="${1:-local}"
out="${2:-build/native}"
[[ "$mode" == local || "$mode" == team ]] || die "usage: RM_BUNDLE_ID=… scripts/build-native.sh [local|team] [output folder]"
bundle="${RM_BUNDLE_ID:-}"
[[ -n "$bundle" ]] || die "set RM_BUNDLE_ID to the bundle identifier of the app that will embed these"
[[ "$bundle" =~ '^[A-Za-z0-9][A-Za-z0-9.-]*$' ]] || die "RM_BUNDLE_ID is not a bundle identifier: $bundle"
command -v xcodegen >/dev/null || die "xcodegen is required: brew install xcodegen"

build_number="${RM_BUILD_NUMBER:-$(date -u +%Y%m%d%H%M)}"
[[ "$out" == /* ]] || out="$PWD/$out"
if [[ -n "${RM_BUILD_DIR:-}" ]]; then
    mkdir -p "$RM_BUILD_DIR/source"
    work="${RM_BUILD_DIR:A}"
    # The Rust crates and what earlier builds left are no part of the project.
    rsync -a --delete --exclude .git --exclude /build --exclude /target --exclude /crates --exclude .build \
        --exclude '*.xcodeproj' ./ "$work/source/"
    cd "$work/source"
    derived="$work/NativeDerivedData"
    log="$work/native-xcodebuild.log"
else
    derived=build/NativeDerivedData
    log=build/native-xcodebuild.log
    mkdir -p build
fi
xcodegen generate --quiet

args=(-project RemoteMac.xcodeproj -scheme Native -configuration Release -derivedDataPath "$derived"
      "RM_SIGNING=$mode" "RM_BUNDLE_ID=$bundle" "CURRENT_PROJECT_VERSION=$build_number")
[[ -n "${RM_TEAM:-}" ]] && args+=("RM_TEAM=$RM_TEAM")
[[ "$mode" == team ]] && args+=(-allowProvisioningUpdates)
if ! xcodebuild "${args[@]}" build >"$log" 2>&1; then
    grep -E "error:|\*\* BUILD" "$log" | tail -n 30 >&2
    die "build failed; full log in $log"
fi

products="$derived/Build/Products/Release"
extension="$products/$bundle.CameraExtension.systemextension"
driver="$products/RemoteMacAudio.driver"
[[ -d "$extension" ]] || die "the build made no camera extension; see $log"
[[ -d "$driver" ]] || die "the build made no microphone driver; see $log"

mkdir -p "$out"
rm -rf "$out/${extension:t}" "$out/${driver:t}"
# Any camera extension left from a build under another identifier would be embedded by mistake.
rm -rf "$out"/*.CameraExtension.systemextension(N)
ditto "$extension" "$out/${extension:t}"
ditto "$driver" "$out/${driver:t}"
print -- "Built $out/${extension:t} and $out/${driver:t} ($mode signing, build $build_number)"
