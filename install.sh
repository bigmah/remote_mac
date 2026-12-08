#!/bin/bash
# Install RemoteMac and set this Mac up to be controlled. Run it again to update.
#
#   curl -fsSL https://raw.githubusercontent.com/bigmah/remote_mac/main/install.sh | bash
#
# By default it downloads the latest signed and notarized build from this repository's GitHub
# releases (made with scripts/release.sh), so this Mac needs no Xcode and no developer account.
# It then installs the microphone driver (asks for your password), turns on sharing and open at
# login, and installs the camera extension. You approve the camera and grant the permissions
# macOS asks for.
#
# To build from source instead (needs Xcode):
#   ... | bash -s -- local     ad-hoc signed, no virtual camera
#   ... | bash -s -- team      signed by a developer team (see the README)
#
# Environment:
#   REMOTEMAC_RELEASES      GitHub owner/repo to download from (default: bigmah/remote_mac)
#   REMOTEMAC_REPO          git URL to build from              (default: this repository)
#   REMOTEMAC_DEST          folder to put the app in           (default: /Applications)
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
    local mode="${1:-release}"
    local releases="${REMOTEMAC_RELEASES:-bigmah/remote_mac}"
    local repo="${REMOTEMAC_REPO:-https://github.com/$releases.git}"
    local dest="${REMOTEMAC_DEST:-/Applications}"
    local target="$dest/RemoteMac.app"
    local binary="$target/Contents/MacOS/RemoteMac"

    case "$mode" in
        release | local | team) ;;
        *) die "unknown mode '$mode' (use 'release', 'local' or 'team')" ;;
    esac

    # --- What this Mac needs -------------------------------------------------------------
    [ "$(uname -s)" = Darwin ] || die "RemoteMac only runs on macOS."
    local os
    os="$(sw_vers -productVersion)"
    [ "${os%%.*}" -ge 14 ] || die "RemoteMac needs macOS 14 or later (this Mac has $os)."

    # Homebrew's folders are missing from PATH in non-interactive shells such as 'ssh host cmd'.
    export PATH="$PATH:/opt/homebrew/bin:/usr/local/bin"

    mkdir -p "$dest" 2>/dev/null || true
    if [ ! -d "$dest" ] || [ ! -w "$dest" ]; then
        die "Cannot write to $dest. Run this as an administrator, or set REMOTEMAC_DEST to another folder."
    fi

    WORK="$(mktemp -d "${TMPDIR:-/tmp}/remotemac-install.XXXXXX")"
    local app
    if [ "$mode" = release ]; then
        app="$(download_release "$releases")"
    else
        app="$(build_from_source "$mode" "$repo")"
    fi

    install_app "$app" "$target" "$binary"
    if [ "$mode" = release ]; then
        install_mic_driver "$target"
        setup_host "$target"
    else
        open_app "$target" "$mode"
    fi
}

# Downloads and checks the latest release; prints the path of the app.
download_release() {
    local releases="$1"
    local url="https://github.com/$releases/releases/latest/download/RemoteMac.zip"
    say "Downloading the latest RemoteMac from github.com/$releases" >&2
    curl -fsSL "$url" -o "$WORK/RemoteMac.zip" ||
        die "Could not download $url. Has a release been published with scripts/release.sh --publish?"
    mkdir "$WORK/release"
    ditto -x -k "$WORK/RemoteMac.zip" "$WORK/release" || die "The download is not a valid zip."
    local app="$WORK/release/RemoteMac.app"
    [ -d "$app" ] || die "The download has no RemoteMac.app."
    codesign --verify --deep --strict "$app" 2>/dev/null || die "The downloaded app's signature is broken."
    spctl --assess --type execute "$app" 2>/dev/null || die "The downloaded app is not notarized; macOS would refuse to open it."
    printf '%s\n' "$app"
}

# Builds from source with Xcode; prints the path of the app.
build_from_source() {
    local mode="$1" repo="$2"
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

    if ! command -v xcodegen >/dev/null; then
        command -v brew >/dev/null || die "xcodegen is required. Install Homebrew (https://brew.sh) and run this again."
        say "Installing xcodegen with Homebrew" >&2
        brew install xcodegen </dev/null >&2
    fi

    local src="$WORK/src"
    say "Downloading RemoteMac" >&2
    git clone --quiet --depth 1 "$repo" "$src" </dev/null >&2 || die "Could not download the source from $repo."
    say "Source: $(git -C "$src" log -1 --format='%h %s')" >&2

    if [ -n "${RM_TEAM:-}" ]; then echo "RM_TEAM = $RM_TEAM" >>"$src/Config/Local.xcconfig"; fi
    if [ -n "${RM_BUNDLE_ID:-}" ]; then echo "RM_BUNDLE_ID = $RM_BUNDLE_ID" >>"$src/Config/Local.xcconfig"; fi

    say "Building with $mode signing (this can take a minute)" >&2
    if ! (cd "$src" && scripts/build.sh "$mode") >"$WORK/build.log" 2>&1 </dev/null; then
        tail -n 40 "$WORK/build.log" >&2
        die "The build failed."
    fi
    local app="$src/build/RemoteMac.app"
    [ -d "$app" ] || die "The build produced no app."
    printf '%s\n' "$app"
}

install_app() {
    local app="$1" target="$2" binary="$3"
    UPDATING=""
    if [ -e "$target" ]; then UPDATING=1; fi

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
}

# The microphone driver goes in /Library, which needs an administrator password.
install_mic_driver() {
    local driver="$1/Contents/Resources/RemoteMacAudio.driver"
    local hal=/Library/Audio/Plug-Ins/HAL
    [ -d "$driver" ] || return 0
    if diff -rq "$driver" "$hal/RemoteMacAudio.driver" >/dev/null 2>&1; then
        say "Microphone driver is up to date"
        return 0
    fi
    say "Installing the RemoteMac Microphone driver (enter your Mac password if asked)"
    if sudo -p "Password for %u: " /bin/sh -c "mkdir -p '$hal' && rm -rf '$hal/RemoteMacAudio.driver' && ditto '$driver' '$hal/RemoteMacAudio.driver' && killall coreaudiod" </dev/tty; then
        say "Microphone driver installed"
    else
        say "Skipped the microphone driver; install it later from RemoteMac's window"
    fi
}

setup_host() {
    local target="$1"
    say "Starting RemoteMac: sharing on, open at login, installing the camera"
    open "$target" --args --setup || die "Could not open $target."
    sleep 3
    open "x-apple.systempreferences:com.apple.LoginItems-Settings.extension" 2>/dev/null || true

    echo
    echo "RemoteMac $(defaults read "$target/Contents/Info" CFBundleShortVersionString 2>/dev/null) is installed and sharing this Mac."
    echo "Finish these once on this Mac (macOS does not let a script do them):"
    echo "  1. Camera:      in System Settings (just opened) › Camera Extensions, turn on RemoteMac."
    echo "  2. Permissions: allow Screen Recording, Accessibility and Camera when RemoteMac asks."
    echo "  3. Access key:  shown in RemoteMac's window; you need it to connect from your other Mac."
    echo "Updates (run this again) keep all of the above."
}

open_app() {
    local target="$1" mode="$2"
    if open "$target" 2>/dev/null; then
        say "Opened RemoteMac"
    else
        say "Open $target to start it"
    fi

    echo
    echo "RemoteMac $(defaults read "$target/Contents/Info" CFBundleShortVersionString 2>/dev/null) is installed."
    if [ -n "$UPDATING" ] && [ "$mode" = local ]; then
        echo "This build is ad-hoc signed, so macOS asks for its permissions again after an update."
    fi
    echo "  To control this Mac:     Share This Mac, turn on \"Allow this Mac to be controlled\","
    echo "                           grant the permissions it asks for and note the access key."
    echo "  To control another Mac:  Connect, then pick the host or type its address."
}

main "$@"
