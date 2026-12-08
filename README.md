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
(Sharpest, pixel for pixel — the default · Balanced 1440p · Fastest 1080p); frame rate (Automatic — the
refresh rate of the viewer's display, up to 120 fps — or 30 / 60 / 120); which display to be shown (see
below); 4:4:4 colour for crisper coloured text; smooth motion; view only; statistics overlay; whether
⌘Tab, ⌘Space and friends go to the host (needs Accessibility on the viewer).

### A host with no monitor

A Mac with nothing plugged in still has a display as far as macOS is concerned: a stand-in of 1920×1080
points, not Retina, refreshing 60 times a second. Streamed as it is, it can never look sharper or move
more smoothly than that, however fast everything else is.

So for such a host RemoteMac makes a display to fit the viewer instead: the size of the viewer's window
in points, Retina if the viewer's screen is, refreshing as fast as the viewer's screen (up to 120 Hz).
The desktop is rendered for the viewer in the first place — pixel for pixel, with nothing scaled — and it
follows the window when that is resized or goes full screen. The display stays for as long as the Mac is
shared, so windows are where they were left at the next connection; it goes when a monitor is plugged in
or sharing is switched off.

*Remote Display* in the viewer's options chooses: **Automatic** (the above: a display made to fit when the
host has no monitor of its own, otherwise the host's), **Made to Fit This Window** (always; monitors
attached to the host mirror it while the viewer is connected and get their own picture back afterwards),
or **The Other Mac's Own**. The statistics overlay and the host's window say which is in use and how often
it refreshes. Both Macs need a version that knows about this; with an older one on either end the host's
own display is shown, as before.

The display is made with the mechanism macOS itself uses for Sidecar and AirPlay displays. That is not
public API: if a future macOS takes it away, or anything about it fails, the host's own display is shown.

## How it stays smooth

* By default the host's screen is sent pixel for pixel — scaled down only when the viewer's window has
  fewer pixels — at the refresh rate of the viewer's display, up to 120 fps. The viewer places the picture
  on whole pixels, so a stream that matches the window is never resampled.
* No stream has more frames a second than the display it is a picture of refreshes. A host without a
  monitor gets a display made to fit the viewer (above), so that this is the viewer's rate and not 60.
* ScreenCaptureKit delivers frames only when the screen changes, already scaled on the GPU to the size of
  the viewer's window.
* Hardware HEVC with no frame reordering; a new keyframe only when the viewer asks for one. The encoder is
  deliberately not run in VideoToolbox's "real time" mode: on Apple silicon that mode stops encoding flat
  out a few seconds into a session and takes twice as long per frame from then on.
* At most two frames are inside the encoder at a time. A frame that has to wait is replaced by a newer one
  instead of queueing, and goes in the moment there is room.
* If the encoder cannot keep up with the frame rate at the picture's size, the host steps down to the next
  rate that divides the display's refresh evenly (120 → 60 → 40 → 30), so frames stay evenly spaced
  instead of being dropped here and there, and tries the full rate again later.
* When the screen stops changing, the host keeps re-encoding the last picture until the encoder has
  nothing left to add: text goes from motion quality to pin sharp within a second. These frames are
  marked, so the viewer shows them at once and does not mistake them for motion.
* Video and audio travel over UDP with selective retransmission, pacing and a bitrate that follows the
  network. It starts at 20 Mbps and climbs within seconds to what the picture can use — about 0.2 bits
  per pixel per frame, e.g. 69 Mbps for 2558×1654 at 120 fps, never more than the viewer's limit of
  120 Mbps — backs off at the first sign of loss or queueing, then waits just below the rate that caused it
  before probing past it again. A still screen uses a small fraction of that.
* Input, cursor shape and clipboard use a separate TCP channel. Everything is encrypted (AES-GCM, keys
  derived from the access key).
* The pointer is drawn by the viewer, so it moves with no network delay.
* *Smooth motion* shows each frame at its capture time plus a small constant measured from the network's
  actual jitter, so motion keeps the host's exact cadence. Isolated updates — a keystroke echo — skip it.
* Sound uses 5 ms packets and a small adaptive buffer. Echo cancellation runs on the viewer while its
  microphone is live.

Measured on one MacBook Pro (M4 Pro, 120 Hz display) streaming to itself, capture to screen:

| Picture | Frame rate | Between frames (p95) | Latency (median) |
| --- | --- | --- | --- |
| 2558×1654 | 119.9 fps | 8.3 ms | 12 ms |
| 3104×2006 | 117.8 fps | 8.3 ms | 15 ms |
| 3202×2070 | 119.9 fps | 8.3 ms | 16 ms |
| 2558×1654, 60 fps chosen | 60.1 fps | 16.7 ms | 10 ms |

The same Mac streaming a display made to fit the viewer's window (nothing else on it but a moving test
pattern): 2560×1600 at 120.0 fps with 8 ms median latency, 3400×1960 at 120 fps with 10–15 ms.

Over Wi-Fi expect that plus the network's latency. The hardware encoder sets the limit: it needs about
5 ms for a 2560×1440 frame and 10 ms for 3456×2234, and tops out near 110 frames a second at that size
(107 at 3840×2160), so a 16-inch MacBook Pro's whole screen, or a 4K monitor's, streams at 60 fps at
native resolution and anything a little smaller at 120. HEVC is the faster of the two codecs here: H.264
manages 62 frames a second at 3840×2160.

The host's window and the statistics overlay count frames of the screen changing. The passes that
sharpen a still picture (about 33 a second, for a second or so after the screen stops moving) are not
counted: they used to make a nearly idle screen read as "30–40 fps".

## Tests

    cd Packages/RemoteMacKit && swift test     # protocol, transport, jitter buffer, playout (56 tests)
    scripts/selftest.sh 10                     # real capture → encode → UDP → decode → display, in one process
    scripts/test-driver.sh                     # loads the audio driver in a harness (ASan/UBSan) and exercises it

`selftest.sh` needs Screen Recording permission for whatever launches it (your terminal). Extra checks via
environment: `REMOTEMAC_FPS=60`, `REMOTEMAC_QUALITY=fast|balanced|sharp`, `REMOTEMAC_444=1`,
`REMOTEMAC_WINDOW=1700x1060` (viewer window size in points; `full` for the whole screen),
`REMOTEMAC_SMOOTH=0`, `REMOTEMAC_TEST_INPUT=1` (moves the pointer briefly and taps F19; needs
Accessibility), `REMOTEMAC_TEST_MIC=1` (sends the microphone through the uplink), `REMOTEMAC_LOG=1`,
`REMOTEMAC_DISPLAY=matched|own` (stream a display made to fit the test window, or this Mac's own),
`REMOTEMAC_SWITCH_DISPLAY=matched|own` (change that half way), `REMOTEMAC_RESIZE=1700x980` (resize the
window half way). In the self-test a display made to fit sits beside this Mac's screens, which are left
alone, rather than taking the desktop over as it does on a host.

`swift run -c release rmbench --width 2560 --height 1440 --fps 60 --seconds 10 --loss 0.02 --udp` (in
`Packages/RemoteMacKit`) benchmarks the pipeline headlessly with synthetic content and packet loss, and
reports encode, network and decode time separately. Run it for ten seconds or more: it also compares
encode time early and late in the run, which is how an encoder that slows down mid-session shows up.
`--no-decode` leaves the decoder out, as on a host whose viewer is another Mac.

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

* One viewer at a time (a new one replaces the current one), one display: the host's main display, or
  one made to fit the viewer.
* Taking the desktop over on a host that does have monitors (*Made to Fit This Window*) has only been
  exercised with stand-in displays, not with real monitors mirroring.
* The access key is the only credential: anyone who has it can see and control the host. Use
  **New Key…** to revoke it.
* Trackpad pinch and rotate gestures are not forwarded (scrolling, including momentum, is).
* The clipboard syncs plain text only.
* macOS periodically asks the host to re-confirm Screen Recording access for apps that capture the screen.
