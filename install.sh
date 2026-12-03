#!/bin/bash
# Install RemoteMac: download the source, build it and put RemoteMac.app in /Applications.
# Run it again to update.
#
#   curl -fsSL https://raw.githubusercontent.com/bigmah/remote_mac/main/install.sh | bash
#   curl -fsSL https://raw.githubusercontent.com/bigmah/remote_mac/main/install.sh | bash -s -- team
#
# "team" signs the app with a developer team, which the virtual camera needs (see the README).
#
# Environment:
#   REMOTEMAC_REPO          git URL to build from        (default: this repository)
#   REMOTEMAC_DEST          folder to put the app in     (default: /Applications)
#   RM_TEAM, RM_BUNDLE_ID   for "team": your Apple developer team ID and bundle identifier
set -euo pipefail

WORK=""
cleanup() { if [ -n "$WORK" ]; then rm -rf "$WORK"; fi; }
trap cleanup EXIT

say() { printf '==> %s\n' "$*"; }
die() { printf 'error: %s\n' "$*" >&2; exit 1; }

# Everything lives in a function so that bash has read the whole script before running any of
# it: nothing below can swallow the rest of the script from the pipe, and a download that was
# cut short does nothing.
main() {
    local mode="${1:-local}"
    local repo="${REMOTEMAC_REPO:-https://github.com/bigmah/remote_mac.git}"
    local dest="${REMOTEMAC_DEST:-/Applications}"
    local target="$dest/RemoteMac.app"
    local binary="$target/Contents/MacOS/RemoteMac"

    case "$mode" in
        local | team) ;;
        *) die "unknown signing mode '$mode' (use 'local' or 'team')" ;;
    esac

    # --- What this Mac needs -------------------------------------------------------------
    [ "$(uname -s)" = Darwin ] || die "RemoteMac only runs on macOS."
    local os
    os="$(sw_vers -productVersion)"
    [ "${os%%.*}" -ge 14 ] || die "RemoteMac needs macOS 14 or later (this Mac has $os)."

    # Homebrew's folders are missing from PATH in non-interactive shells such as 'ssh host cmd'.
    export PATH="$PATH:/opt/homebrew/bin:/usr/local/bin"

    local problem
    if ! problem="$(xcodebuild -version 2>&1)"; then
        printf '%s\n' "$problem" >&2
        die "Xcode is required; the Command Line Tools alone cannot build the app.
       Install Xcode from the App Store, then run:  sudo xcode-select -s /Applications/Xcode.app"
    fi
    if ! xcodebuild -checkFirstLaunchStatus >/dev/null 2>&1; then
        die "Xcode has not finished setting up. Run:
       sudo xcodebuild -license accept && sudo xcodebuild -runFirstLaunch"
    fi

    mkdir -p "$dest" 2>/dev/null || true
    if [ ! -d "$dest" ] || [ ! -w "$dest" ]; then
        die "Cannot write to $dest. Run this as an administrator, or set REMOTEMAC_DEST to another folder."
    fi

    if ! command -v xcodegen >/dev/null; then
        command -v brew >/dev/null || die "xcodegen is required. Install Homebrew (https://brew.sh) and run this again."
        say "Installing xcodegen with Homebrew"
        brew install xcodegen </dev/null
    fi

    # --- Download and build ---------------------------------------------------------------
    WORK="$(mktemp -d "${TMPDIR:-/tmp}/remotemac-install.XXXXXX")"
    local src="$WORK/src"

    say "Downloading RemoteMac"
    git clone --quiet --depth 1 "$repo" "$src" </dev/null || die "Could not download the source from $repo."
    say "Source: $(git -C "$src" log -1 --format='%h %s')"

    if [ -n "${RM_TEAM:-}" ]; then echo "RM_TEAM = $RM_TEAM" >>"$src/Config/Local.xcconfig"; fi
    if [ -n "${RM_BUNDLE_ID:-}" ]; then echo "RM_BUNDLE_ID = $RM_BUNDLE_ID" >>"$src/Config/Local.xcconfig"; fi

    say "Building with $mode signing (this can take a minute)"
    if ! (cd "$src" && scripts/build.sh "$mode") >"$WORK/build.log" 2>&1 </dev/null; then
        tail -n 40 "$WORK/build.log" >&2
        die "The build failed."
    fi
    local app="$src/build/RemoteMac.app"
    [ -d "$app" ] || die "The build produced no app."

    # --- Install --------------------------------------------------------------------------
    local updating=""
    if [ -e "$target" ]; then updating=1; fi

    if pgrep -f "$binary" >/dev/null; then
        say "Quitting the running RemoteMac"
        pkill -f "$binary" || true
        local waited=0
        while pgrep -f "$binary" >/dev/null; do
            [ "$waited" -lt 50 ] || die "RemoteMac is still running. Quit it and run this again."
            sleep 0.1
            waited=$((waited + 1))
        done
    fi

    say "Installing $target"
    rm -rf "$target.new"
    ditto "$app" "$target.new"
    rm -rf "$target"
    mv "$target.new" "$target"

    if open "$target" 2>/dev/null; then
        say "Opened RemoteMac"
    else
        say "Open $target to start it"
    fi

    echo
    echo "RemoteMac $(defaults read "$target/Contents/Info" CFBundleShortVersionString 2>/dev/null) is installed."
    if [ -n "$updating" ] && [ "$mode" = local ]; then
        echo "This build is ad-hoc signed, so macOS asks for its permissions again after an update."
    fi
    echo "  To control this Mac:     Share This Mac, turn on \"Allow this Mac to be controlled\","
    echo "                           grant the permissions it asks for and note the access key."
    echo "  To control another Mac:  Connect, then pick the host or type its address."
}

main "$@"
