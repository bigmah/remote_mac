#!/bin/zsh
# One-time setup of the Mac that builds RemoteMac releases (the one with your Apple Developer
# account). Safe to run again: it skips whatever is already done.
#
#   scripts/setup-macbook.sh
#
# It checks Xcode, installs xcodegen and gh, finds your team and Developer ID certificate, writes
# Config/Local.xcconfig, stores notarization credentials in the keychain, and offers to build and
# publish the first release. After that, each release is just:  scripts/release.sh --publish
set -euo pipefail
cd "$(dirname "$0")/.."

profile="${RM_NOTARY_PROFILE:-remotemac-notary}"
say() { print -- "\n==> $*"; }
ok() { print -- "    ✓ $*"; }
die() { print -u2 -- "error: $*"; exit 1; }
ask() { # ask VAR "question" [default]
    local answer
    read -r "answer?    $2${3:+ [$3]}: "
    typeset -g "$1=${answer:-${3:-}}"
}
pause() { read -r "?    $1 Press Return when done. "; }

# --- Tools ------------------------------------------------------------------------------------
say "Checking tools"
xcodebuild -version >/dev/null 2>&1 || die "Install Xcode from the App Store, then run: sudo xcode-select -s /Applications/Xcode.app"
if ! xcodebuild -checkFirstLaunchStatus >/dev/null 2>&1; then
    print "    Xcode needs to finish setting up (asks for your password)."
    sudo xcodebuild -license accept && sudo xcodebuild -runFirstLaunch
fi
ok "Xcode $(xcodebuild -version | head -1 | awk '{ print $2 }')"
export PATH="$PATH:/opt/homebrew/bin:/usr/local/bin"
for tool in xcodegen gh; do
    if ! command -v $tool >/dev/null; then
        command -v brew >/dev/null || die "Install Homebrew (https://brew.sh) and run this again."
        print "    Installing $tool"
        brew install $tool
    fi
    ok "$tool"
done

# --- GitHub -----------------------------------------------------------------------------------
say "GitHub"
origin="$(git remote get-url origin 2>/dev/null)" || die "This folder has no git origin; clone the repository with git."
gh_repo="$(print -r -- "$origin" | sed -E 's#^(git@[^:]+:|https://github\.com/)##; s#\.git$##')"
gh auth status >/dev/null 2>&1 || gh auth login
until [[ "$(gh api "repos/$gh_repo" --jq .permissions.push 2>/dev/null)" == true ]]; do
    print "    gh is signed in as $(gh api user --jq .login), which cannot publish releases to $gh_repo."
    print "    Sign in to GitHub as an account that owns it (e.g. bigmah)."
    gh auth login
done
login="$(gh api user --jq .login)"
ok "gh signed in as $login; releases go to github.com/$gh_repo"

# --- Team and certificate ---------------------------------------------------------------------
say "Apple Developer team"
team=""
[[ -f Config/Local.xcconfig ]] && team="$(awk -F' *= *' '$1 == "RM_TEAM" { print $2 }' Config/Local.xcconfig | tail -1)"
devid_teams() { security find-identity -v -p codesigning | sed -nE 's/.*"Developer ID Application: .*\(([A-Z0-9]{10})\)"$/\1/p' | sort -u; }
if [[ -z "$team" ]]; then
    found=("${(@f)$(devid_teams)}")
    (( ${#found} == 1 )) && [[ -n "${found[1]}" ]] && team="${found[1]}"
fi
while [[ ! "$team" =~ '^[A-Z0-9]{10}$' ]]; do
    print "    Your Team ID is on https://developer.apple.com/account under Membership details."
    ask team "Team ID"
    team="${team:u}"
done
ok "team $team"

if devid_teams | grep -qx "$team"; then
    ok "Developer ID Application certificate"
else
    print "    No Developer ID Application certificate for $team in your keychain. To create one:"
    print "      Xcode › Settings › Accounts › (your team) › Manage Certificates › + › Developer ID Application"
    print "    (Only the account holder or an admin can. If Xcode already manages one in the cloud,"
    print "    you can skip this and the release will still sign.)"
    open -a Xcode
    pause "Create the certificate, or skip."
    devid_teams | grep -qx "$team" && ok "Developer ID Application certificate" || print "    Continuing without a local certificate."
fi

# --- Local.xcconfig ---------------------------------------------------------------------------
say "Bundle identifier"
bundle=""
[[ -f Config/Local.xcconfig ]] && bundle="$(awk -F' *= *' '$1 == "RM_BUNDLE_ID" { print $2 }' Config/Local.xcconfig | tail -1)"
if [[ -z "$bundle" || "$bundle" == com.remotemac.app ]]; then
    ask bundle "Bundle ID for your build" "com.${${login:l}//[^a-z0-9-]/-}.remotemac"
fi
[[ "$bundle" =~ '^[A-Za-z0-9.-]+$' && "$bundle" != com.remotemac.app ]] || die "Not a usable bundle ID: $bundle"
print -- "RM_TEAM = $team\nRM_BUNDLE_ID = $bundle" >Config/Local.xcconfig
ok "Config/Local.xcconfig: $bundle"

# --- Notarization -----------------------------------------------------------------------------
say "Notarization credentials"
if xcrun notarytool history --keychain-profile "$profile" >/dev/null 2>&1; then
    ok "keychain profile '$profile'"
else
    print "    Apple needs an app-specific password for notarization. Opening account.apple.com:"
    print "    Sign-In and Security › App-Specific Passwords › +, name it RemoteMac, copy the password."
    open "https://account.apple.com/account/manage"
    ask apple_id "Apple ID email for your developer account"
    print "    Paste the app-specific password when asked."
    xcrun notarytool store-credentials "$profile" --apple-id "$apple_id" --team-id "$team"
    xcrun notarytool history --keychain-profile "$profile" >/dev/null || die "Those credentials did not work; run this again."
    ok "keychain profile '$profile'"
fi

# --- First release ----------------------------------------------------------------------------
say "Setup done"
ask go "Build, notarize and publish a release now? (y/n)" y
if [[ "$go" == [yY]* ]]; then
    scripts/release.sh --publish
else
    print "    Later, run:  scripts/release.sh --publish"
fi
print -- "\nOn each Mac you want to control (and to update it later):"
print -- "    curl -fsSL https://raw.githubusercontent.com/$gh_repo/main/install.sh | bash"
