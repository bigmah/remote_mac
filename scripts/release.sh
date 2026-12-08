#!/bin/zsh
# Build a Developer ID signed, notarized RemoteMac.app that runs on any Mac, virtual camera included,
# with no device registration. Run it on the Mac that has your Apple Developer account.
#
#   scripts/release.sh                  archive → Developer ID sign → notarize → staple
#   scripts/release.sh --publish        ...then upload it as the latest GitHub release, which is what
#                                       install.sh downloads on the other Macs
#   scripts/release.sh --no-notarize    stop after signing (for a quick check)
#
# Output: build/release/RemoteMac.app and build/release/RemoteMac.zip.
#
# One-time setup: run scripts/setup-macbook.sh, which does all of this for you:
#   1. Config/Local.xcconfig with your team and a bundle ID of your own:
#        RM_TEAM = YOURTEAMID
#        RM_BUNDLE_ID = com.yourname.remotemac
#   2. Xcode › Settings › Accounts: signed in to that team. A "Developer ID Application" certificate
#      is created on first export if you are the Account Holder or an Admin; otherwise create one at
#      developer.apple.com and install it.
#   3. Notary credentials in the keychain (app-specific password from account.apple.com):
#        xcrun notarytool store-credentials remotemac-notary \
#            --apple-id you@example.com --team-id YOURTEAMID --password xxxx-xxxx-xxxx-xxxx
#      Use another profile name with RM_NOTARY_PROFILE=name.
#   4. For --publish: gh (GitHub CLI) signed in, and origin pointing at your GitHub repository.
set -euo pipefail
cd "$(dirname "$0")/.."

notarize=1
publish=0
for arg in "$@"; do
    case "$arg" in
        --no-notarize) notarize=0 ;;
        --publish) publish=1 ;;
        *) echo "usage: scripts/release.sh [--publish] [--no-notarize]" >&2; exit 2 ;;
    esac
done
(( publish && !notarize )) && { echo "--publish needs notarization" >&2; exit 2; }
profile="${RM_NOTARY_PROFILE:-remotemac-notary}"

say() { print -- "==> $*"; }
die() { print -u2 -- "error: $*"; exit 1; }

command -v xcodegen >/dev/null || die "xcodegen is required: brew install xcodegen"
if (( publish )); then
    command -v gh >/dev/null || die "--publish needs the GitHub CLI: brew install gh"
    gh_repo="$(git remote get-url origin | sed -E 's#^(git@[^:]+:|https://github\.com/)##; s#\.git$##')"
    [[ "$gh_repo" == */* ]] || die "origin is not a GitHub repository."
    [[ "$(gh api "repos/$gh_repo" --jq .permissions.push 2>/dev/null)" == true ]] ||
        die "gh is signed in as $(gh api user --jq .login 2>/dev/null || echo nobody), which cannot publish to $gh_repo. Run: gh auth login (or gh auth switch)"
fi
[[ -f Config/Local.xcconfig ]] || die "Create Config/Local.xcconfig with RM_TEAM and RM_BUNDLE_ID (see the top of this script)."

xcodegen generate --quiet

settings="$(xcodebuild -project RemoteMac.xcodeproj -target RemoteMac -configuration Release RM_SIGNING=team -showBuildSettings 2>/dev/null)"
# awk reads its input to the end in these pipelines rather than exiting at the first match: an early exit
# closes the pipe on the writer, and under pipefail that failure ends the script without a word.
team="$(print -r -- "$settings" | awk '$1 == "DEVELOPMENT_TEAM" && !found { print $3; found = 1 }')"
bundle="$(print -r -- "$settings" | awk '$1 == "PRODUCT_BUNDLE_IDENTIFIER" && !found { print $3; found = 1 }')"
[[ -n "$team" ]] || die "No RM_TEAM set in Config/Local.xcconfig."
[[ "$bundle" != com.remotemac.app ]] || die "Set RM_BUNDLE_ID to an identifier of your own in Config/Local.xcconfig."
# A new build number every release: macOS only replaces an installed camera extension with a newer one.
build_number="$(date -u +%Y%m%d%H%M)"
say "Team $team, bundle $bundle, build $build_number"

out=build/release
archive="$out/RemoteMac.xcarchive"
app="$out/RemoteMac.app"
log="$out/xcodebuild.log"
rm -rf "$out"
mkdir -p "$out"

say "Archiving (this takes a minute)"
if ! xcodebuild -project RemoteMac.xcodeproj -scheme RemoteMac -configuration Release \
        -derivedDataPath build/DerivedData -archivePath "$archive" \
        RM_SIGNING=team CURRENT_PROJECT_VERSION="$build_number" -allowProvisioningUpdates -allowProvisioningDeviceRegistration archive >"$log" 2>&1; then
    grep -E "error:|\*\* ARCHIVE" "$log" | tail -n 30 >&2
    die "Archive failed; full log in $log"
fi

say "Exporting with Developer ID signing"
cat >"$out/ExportOptions.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>method</key><string>developer-id</string>
    <key>signingStyle</key><string>automatic</string>
    <key>teamID</key><string>$team</string>
</dict>
</plist>
EOF
if ! xcodebuild -exportArchive -archivePath "$archive" -exportPath "$out" \
        -exportOptionsPlist "$out/ExportOptions.plist" -allowProvisioningUpdates >>"$log" 2>&1; then
    grep -E "error:|\*\* EXPORT" "$log" | tail -n 30 >&2
    die "Export failed; full log in $log"
fi
[[ -d "$app" ]] || die "Export produced no app; see $log"

say "Checking signatures"
codesign --verify --deep --strict "$app" || die "Signature check failed."
ext="$app/Contents/Library/SystemExtensions/$bundle.CameraExtension.systemextension"
[[ -d "$ext" ]] || die "The camera extension is missing from the app."
for item in "$app" "$ext" "$app/Contents/Resources/RemoteMacAudio.driver"; do
    authority="$(codesign -dvv "$item" 2>&1 | awk -F= '/^Authority=/ && !found { print $2; found = 1 }')"
    [[ "$authority" == "Developer ID Application:"* ]] || die "${item:t} is signed by '$authority', not Developer ID."
    print -- "    ${item:t}: $authority"
done

if (( notarize )); then
    say "Notarizing (usually a few minutes)"
    upload="$out/RemoteMac-upload.zip"
    ditto -c -k --keepParent "$app" "$upload"
    result="$(xcrun notarytool submit "$upload" --keychain-profile "$profile" --wait --output-format json)" \
        || die "notarytool failed. Did you run 'xcrun notarytool store-credentials $profile ...'? (see the top of this script)"
    rm -f "$upload"
    # Not "status": zsh reserves that name (it is $?), and assigning to it ends the script.
    notary_status="$(print -r -- "$result" | plutil -extract status raw -o - - 2>/dev/null || true)"
    id="$(print -r -- "$result" | plutil -extract id raw -o - - 2>/dev/null || true)"
    if [[ "$notary_status" != Accepted ]]; then
        [[ -n "$id" ]] && xcrun notarytool log "$id" --keychain-profile "$profile" >&2 || true
        die "Notarization status: ${notary_status:-unknown}"
    fi
    say "Stapling"
    xcrun stapler staple "$app"
    spctl --assess --type execute -vv "$app" 2>&1 | sed 's/^/    /'
fi

ditto -c -k --keepParent "$app" "$out/RemoteMac.zip"
say "Done: $app and $out/RemoteMac.zip"

if (( publish )); then
    tag="build-$build_number"
    say "Publishing $tag to github.com/$gh_repo"
    gh release create "$tag" "$out/RemoteMac.zip" --repo "$gh_repo" --latest \
        --title "RemoteMac build $build_number" \
        --notes "Developer ID signed and notarized. Install or update on a Mac with:

    curl -fsSL https://raw.githubusercontent.com/$gh_repo/main/install.sh | bash"
    say "Published. On each Mac: curl -fsSL https://raw.githubusercontent.com/$gh_repo/main/install.sh | bash"
fi
(( notarize )) || print -- "    Not notarized: other Macs will refuse to open it until you run without --no-notarize."
