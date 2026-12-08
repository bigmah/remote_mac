# RemoteMac

Screen sharing between two Macs that also carries your camera and microphone.

Run it on the Mac you want to control (the *host*, e.g. a Mac mini) and on the Mac you sit at (the
*viewer*, e.g. a MacBook). You get the host's screen and sound with full keyboard and mouse control, and
apps on the host — Zoom, FaceTime, a browser — can use the viewer's camera and microphone through two
virtual devices: **RemoteMac Camera** and **RemoteMac Microphone**.

One app does both jobs; each Mac picks its role in the window.

## Install

On each Mac (run it again to update):

    curl -fsSL https://raw.githubusercontent.com/bigmah/remote_mac/main/install.sh | bash

Downloads the latest Developer ID signed, notarized build from this repository's releases, installs it in
`/Applications` with the microphone driver, turns on sharing and open at login, and installs the camera
extension. No Xcode or developer account needed. macOS still asks once per Mac for you to approve the
camera extension and grant Screen Recording, Accessibility and Camera.

To build from source instead, end the line with `bash -s -- local` or `bash -s -- team` (needs Xcode).

## Publish releases (the Mac with the developer account)

    scripts/setup-macbook.sh       # once: tools, team, certificate, notarization credentials
    scripts/release.sh --publish   # each release: build, sign, notarize, upload

## Build

Needs Xcode and [xcodegen](https://github.com/yonaskolb/XcodeGen) (`brew install xcodegen`).

    scripts/build.sh          # ad-hoc signed → build/RemoteMac.app
    scripts/build.sh team     # signed by the team in Config/Base.xcconfig

| | `local` (default) | `team` |
|---|---|---|
| Screen, sound, keyboard, mouse, clipboard | yes | yes |
| RemoteMac Microphone | yes | yes |
| RemoteMac Camera | no | yes |
| macOS permissions survive a rebuild | no (asked again) | yes |

The camera is a system extension, and macOS only loads those from an app signed by a developer team.
`team` uses Xcode's automatic provisioning: the first build creates App IDs and a provisioning profile for
`com.remotemac.app` in that Apple Developer account. A development-signed app only runs on Macs
registered in the account, so either build on the host itself or register it first. To use another team or
bundle identifier, set `RM_TEAM` and `RM_BUNDLE_ID` in `Config/Local.xcconfig` (ignored by git).

## Set up the host (the Mac being controlled)

1. Copy `RemoteMac.app` to `/Applications` and open it. (The camera extension can only be installed from there.)
2. **Share This Mac** → turn on *Allow this Mac to be controlled*.
3. Grant **Screen Recording** and **Accessibility** when asked (the window shows what is missing).
4. *RemoteMac Microphone* → **Install…** (asks for an administrator password; it copies an audio driver to
   `/Library/Audio/Plug-Ins/HAL` and restarts the audio system).
5. *RemoteMac Camera* → **Install…**, then approve it in System Settings › General › Login Items &
   Extensions › Camera Extensions. (`team` builds only.)
6. Note the **access key**. Turn on *Open RemoteMac at login* if the Mac should always be reachable.

The host must be logged in: macOS does not let an app capture the login window. While sharing is on the
Mac is kept from idle-sleeping; its display may still sleep and is woken when a viewer connects.

## Connect from the viewer

Open RemoteMac → **Connect**. Hosts on the same network are listed; otherwise type a hostname or IP
(a Tailscale address works). Enter the access key once — it is saved in the Keychain.

In a call on the host, choose *RemoteMac Camera* and *RemoteMac Microphone* in the app's settings and leave
the speaker on the default output. With camera and microphone set to **Automatic** (the default), the
viewer's camera and microphone switch on only while an app on the host is actually using them.

Toolbar and menu options: camera / microphone on, off or automatic and which camera; picture quality
(Fastest 1080p · Balanced 1440p · Sharpest, pixel for pixel); 30 / 60 / 120 fps; 4:4:4 colour for crisper
coloured text; smooth motion; view only; statistics overlay; whether ⌘Tab, ⌘Space and friends go to the
host (needs Accessibility on the viewer).

## How it stays smooth

* ScreenCaptureKit delivers frames only when the screen changes, already scaled on the GPU to the size of
  the viewer's window.
* Hardware HEVC with no frame reordering; a new keyframe only when the viewer asks for one.
* Video and audio travel over UDP with selective retransmission, pacing and a bitrate that follows the
  network. Input, cursor shape and clipboard use a separate TCP channel. Everything is encrypted
  (AES-GCM, keys derived from the access key).
* The pointer is drawn by the viewer, so it moves with no network delay.
* *Smooth motion* shows each frame at its capture time plus a small constant measured from the network's
  actual jitter, so motion keeps the host's exact cadence. Isolated updates — a keystroke echo — skip it.
* Sound uses 5 ms packets and a small adaptive buffer. Echo cancellation runs on the viewer while its
  microphone is live.

Measured on one MacBook Pro streaming to itself at 2558×1654: 60.0 fps with 16.7 ms between frames
(120 fps: 8.4 ms), 11–15 ms from capture to screen. Over Wi-Fi expect that plus the network's latency.

## Tests

    cd Packages/RemoteMacKit && swift test     # protocol, transport, jitter buffer, playout (51 tests)
    scripts/selftest.sh 10                     # real capture → encode → UDP → decode → display, in one process
    scripts/test-driver.sh                     # loads the audio driver in a harness (ASan/UBSan) and exercises it

`selftest.sh` needs Screen Recording permission for whatever launches it (your terminal). Extra checks via
environment: `REMOTEMAC_FPS=120`, `REMOTEMAC_QUALITY=fast|balanced|sharp`, `REMOTEMAC_444=1`,
`REMOTEMAC_SMOOTH=0`, `REMOTEMAC_TEST_INPUT=1` (moves the pointer briefly and taps F19; needs
Accessibility), `REMOTEMAC_TEST_MIC=1` (sends the microphone through the uplink), `REMOTEMAC_LOG=1`.

`swift run -c release rmbench --width 2560 --height 1440 --fps 60 --seconds 5 --loss 0.02 --udp` (in
`Packages/RemoteMacKit`) benchmarks the pipeline headlessly with synthetic content and packet loss.

## Command line

    RemoteMac --host [--port=47823] [--key=XXXXX-XXXXX-XXXXX-XXXXX]    share this Mac for this run
    RemoteMac --connect=mini.local[:port] [--key=…] [--view-only]      open a viewer straight away

The host listens on TCP and UDP port 47823 and advertises `_remotemac._tcp` over Bonjour.

## Layout

    App/Sources/Host         capture, encode loop, input injection, virtual camera and microphone feeders
    App/Sources/Viewer       session, display view and input capture, camera / microphone / playback
    App/Sources/UI           windows, menu bar item, self-test
    CameraExtension/         the RemoteMac Camera (CoreMediaIO system extension)
    AudioDriver/             the RemoteMac Microphone (CoreAudio server plug-in, C)
    Packages/RemoteMacKit    wire format, crypto, transport, codec wrappers, jitter buffers + tests
    scripts/                 build, self-test, driver test, icon

## Limits

* One viewer at a time (a new one replaces the current one), one display (the host's main display).
* The access key is the only credential: anyone who has it can see and control the host. Use
  **New Key…** to revoke it.
* Trackpad pinch and rotate gestures are not forwarded (scrolling, including momentum, is).
* The clipboard syncs plain text only.
* macOS periodically asks the host to re-confirm Screen Recording access for apps that capture the screen.
