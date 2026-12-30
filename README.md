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
* The viewer puts frames on the screen by appointment. Once per refresh the window server composes the
  screen from whatever it has been handed by then; frames handed over as they come off the network fall
  on either side of that moment at random, so two land in one refresh (the first is never seen) and none
  in the next (the frame before is shown twice). That is what stutter at "120 fps" is. Instead a
  real-time thread wakes 1.5 ms before every refresh of the display the window is on and hands over
  exactly one frame: the one whose turn it is.
* Whose turn it is, is *Smooth motion*: each frame is due at its capture time plus a constant, so motion
  keeps the host's cadence whatever the network did to the spacing. The constant is the least that has
  every frame arrive in time for its refresh. It is measured, not assumed: it grows by a refresh when
  frames start missing theirs, shrinks when there is a whole refresh to spare, and is nudged so that
  frames fall due half way between two refreshes rather than on top of one. A frame that misses its
  refresh anyway (a stall) is skipped if a newer one is due — a stall is never played back in slow
  motion. Isolated updates — a keystroke echo — and the passes that sharpen a still picture are not held
  at all. With the option off, each refresh shows the newest frame that has arrived.
* Sound uses 5 ms packets and a small adaptive buffer. Echo cancellation runs on the viewer while its
  microphone is live.

Measured on one MacBook Pro (M4 Pro, 120 Hz display) streaming to itself, from the screen being
captured to the picture being lit on the glass:

| Picture | On the glass | Between frames (p95) | Shown unevenly | Latency (median) |
| --- | --- | --- | --- | --- |
| 2558×1654 | 120.0 fps | 8.3 ms | 1 frame in 10 s | 33 ms |
| 3104×2006 | 120.0 fps | 8.3 ms | none | 33 ms |
| 2558×1654, 60 fps chosen | 60.0 fps | 16.7 ms | none | 33 ms |
| A display made to fit, 2560×1600 | 119.8 fps | 8.3 ms | none | 33 ms |

About 18 ms of that is the display's and cannot be had back: a frame handed over just before one
refresh is composed during the next and lit at the one after. (Earlier versions reported latency up to
the hand-over, which is why they said 12 ms for the first row.) The rest is capture, 7–12 ms of
encoding, 2 ms of decoding, and the wait for the frame's refresh. With host and viewer on one display
the total comes out as a whole number of refreshes: four.

The same, with the network between the two halves made to behave like Wi-Fi (`REMOTEMAC_JITTER` and
friends, below) — 2558×1654 at 120 fps, ten seconds each:

| Network | Smooth motion | On the glass | Shown unevenly | Never shown | Latency |
| --- | --- | --- | --- | --- | --- |
| Packets up to 5 ms late | on | 119.8 fps | 0.2 a second | 0.2 a second | 32 ms |
| | off | 116.6 fps | 4.8 a second | 3.3 a second | 32 ms |
| Up to 8 ms late, 1% lost, a 60 ms stall every 2.5 s | on | 116.3 fps | 1.3 a second | 3.6 a second | 49 ms |
| | off | 105.0 fps | 11.7 a second | 15.1 a second | 32 ms |

In the last case smooth motion has settled on waiting two refreshes longer, which is what it takes for
a lost packet to be sent again in time; the frames never shown are the ones that arrived in a heap after
each stall.

Over Wi-Fi expect that plus the network's latency. The hardware encoder sets the limit: it needs about
5 ms for a 2560×1440 frame and 10 ms for 3456×2234, and tops out near 110 frames a second at that size
(107 at 3840×2160), so a 16-inch MacBook Pro's whole screen, or a 4K monitor's, streams at 60 fps at
native resolution and anything a little smaller at 120. HEVC is the faster of the two codecs here: H.264
manages 62 frames a second at 3840×2160.

The statistics overlay describes what is on the glass, not what was queued for it: frames a second
actually shown, frames received, frames skipped (a newer one was due at the same refresh), hitches
(frames that went up further apart, or closer together, than they were captured — the thing the eye
sees), and the latency from capture to glass. When a frame reaches the glass is worked out from the
refresh it was handed over before, not observed: the layer that gets it there two refreshes sooner than
any other does not report back. A second line is the host's own account, sent once a second: how often
its screen changed, how many of those frames it sent, how many it lost because the encoder was busy, and
how often its own display missed a beat. If the picture is not smooth, the two lines say which end to
look at.

The host's window and the overlay count frames of the screen changing. The passes that sharpen a still
picture (about 33 a second, for a second or so after the screen stops moving) are not counted: they used
to make a nearly idle screen read as "30–40 fps".

## Tests

    cd Packages/RemoteMacKit && swift test     # protocol, transport, jitter buffer, frame pacing (59 tests)
    scripts/selftest.sh 10                     # real capture → encode → UDP → decode → display, in one process
    scripts/test-driver.sh                     # loads the audio driver in a harness (ASan/UBSan) and exercises it

`selftest.sh` needs Screen Recording permission for whatever launches it (your terminal). Extra checks via
environment: `REMOTEMAC_FPS=60`, `REMOTEMAC_QUALITY=fast|balanced|sharp`, `REMOTEMAC_444=1`,
`REMOTEMAC_WINDOW=1700x1060` (viewer window size in points; `full` for the whole screen),
`REMOTEMAC_SMOOTH=0`, `REMOTEMAC_TEST_INPUT=1` (moves the pointer briefly and taps F19; needs
Accessibility), `REMOTEMAC_TEST_MIC=1` (sends the microphone through the uplink), `REMOTEMAC_LOG=1`,
`REMOTEMAC_DISPLAY=matched|own` (stream a display made to fit the test window, or this Mac's own),
`REMOTEMAC_SWITCH_DISPLAY=matched|own` (change that half way), `REMOTEMAC_RESIZE=1700x980` (resize the
window half way), `REMOTEMAC_JITTER=5` (hold each arriving packet up by a random time of up to so many
milliseconds), `REMOTEMAC_LOSS=1` (lose that percentage of them), `REMOTEMAC_STALL=60` (let nothing
through for so many milliseconds every 2.5 s) — one Mac's network to itself is perfect, and a perfect
network hides exactly the problems worth testing for. In the self-test a display made to fit sits beside this Mac's screens, which are left
alone, rather than taking the desktop over as it does on a host. `REMOTEMAC_SELFTEST_HOST=host[:port]`
with `REMOTEMAC_SELFTEST_KEY` has the self-test's viewer watch a host that is already running, such
as `rmhost` below, instead of starting its own: the same measurements, of another host.

`swift run -c release rmbench --width 2560 --height 1440 --fps 60 --seconds 10 --loss 0.02 --udp` (in
`Packages/RemoteMacKit`) benchmarks the pipeline headlessly with synthetic content and packet loss, and
reports encode, network and decode time separately. Run it for ten seconds or more: it also compares
encode time early and late in the run, which is how an encoder that slows down mid-session shows up.
`--no-decode` leaves the decoder out, as on a host whose viewer is another Mac.

## In Rust, for another app to use

The same host and viewer are in `crates/`, written in Rust on `objc2`, for an app that wants them
inside it instead of beside it: [tamale](https://github.com/bigmah/tamale)'s desktop app is the one
they were written for. They speak this app's protocol, so either side of a session can be either.

    cargo test --workspace                     # the package's tests ported, and the macOS pieces' own
    cargo run --release --bin rmhost -- --key XXXXX-XXXXX-XXXXX-XXXXX          share this Mac
    cargo run --release --bin rmhost -- --test-pattern 1280x800 --no-input …   or a moving pattern, for tests
    cargo run --release --example rmgrid -- mini.local=KEY studio.local=KEY    several Macs in one window
    cargo run --release --example rmgrid -- mini.local=KEY mini.local#1=KEY    a Mac's desktop and a screen beside it
    cargo run --release --bin rmbench -- --fps 60 --seconds 10 --loss 0.02 --udp   the benchmark below, in Rust

`rmhost --help` and the top of `crates/remotemac/examples/rmgrid.rs` list the rest. To see a viewer's
camera and microphone follow what an app on the host opens, with no camera, microphone, extension or
driver in it: `rmhost --stand-in-devices` says it has both and is told `camera on`, `mic off` and so
on, on its input, as an app opening them would tell it, and `rmgrid --stand-in-devices` sends a drawn
picture and a tone for its own. Likewise `--clipboard-name NAME`, on either, has a pasteboard of that
name stand in for the Mac's clipboard, which is left as it is. `rmhost --stats` counts what a viewer
sends to be typed and clicked, by kind, whether or not it acts on it (`--no-input`), and `rmgrid
--no-sound` keeps a Mac that's opened up from being heard, for one that shows this very Mac. With the real ones installed, `cargo run -p remotemac-macos --example
devices_probe` says when an app opens or closes them, which is what a host goes by. An app takes the
`remotemac` crate: `Host` shares the Mac it runs on, and `Viewer` draws any number of Macs over a
window it is given, each where the app says (`place`), as a small slow tile or opened up with the
keyboard and the pointer, sending this Mac's camera and microphone when the other wants them. A tile
asks its host for a few frames a second with no sound (`VideoRequest`'s `fps`, `systemAudio` and
`idle`), which this app's host honours too. What needs no Mac (`remotemac-core`, `remotemac-net`)
is tested on Linux as well, on each push (`.github/workflows/ci.yml`).

The Rust side is ahead of this app in five places, which the app's own host and viewer don't have yet:

* **More screens than one.** A Mac shared by the Rust host shows its desktop and up to three screens
  beside it, each a display it makes when a viewer asks for it, to the right of the last, as if a
  monitor had been plugged in: one for a browser, say, and one for everything else. A screen is a
  session of its own (`Viewer::connect_screen`, `VideoRequest`'s `screen`; `rmgrid HOST#1=KEY`), so
  each is a tile and each can be opened up, and what is typed and clicked goes to the one that is.
  Opened up, a screen is made to fit the viewer's window like the desktop of a Mac with no monitor. It
  stays, with the windows on it, for as long as the Mac is shared and has no monitor of its own; on a
  Mac that has one it goes shortly after its viewer does. A host says how many it shows
  (`Welcome`'s `extraScreens`): this app's host says none, and a viewer that asks one for a screen it
  hasn't is told so. The Mac still has one camera and one microphone for a viewer's to be: they are
  those of the viewer that has one of its screens opened up, and failing that of its desktop's.
* **Displays that are put right.** Whatever is made, changed or removed for a viewer, one session at a
  time, ends with a look at how the displays really are: the desktop a viewer is shown is the main
  display, and the screens beside it are beside it. What isn't so is put right, and looked at again
  whenever a display changes; a desktop that won't be the main display is made again once, and failing
  that the viewer is shown the Mac's own and told why. A viewer can also ask (`Viewer::ask`,
  `ScreensAsk`; `rmgrid --remove 1@5`, `--reset@5`, `--log@5`) for a screen to be taken away, for all of
  them to be started over, and for the host's log, which `log::keep_in` keeps (`rmhost --log FILE`). A
  host says in its `Welcome` that it takes these; this app's says it doesn't. On a Mac with no monitor,
  `cargo run -p remotemac-macos --example display_recovery` makes real displays and gets them into the
  states they have gone wrong in.
* **Sound is held for no longer than the link needs.** Each end holds a little sound so that packets
  arriving unevenly don't break it up, and what is held is delay. How much is now what the link has
  needed in the last ten seconds or so: the deepest the buffer was drawn down and came back from, plus
  a little. What a stall leaves behind is played off within seconds (pauses are skipped, speech is
  played up to 3% fast) where it used to stay for minutes, a stall that is one of a kind changes
  nothing, and a sender that stops is not a stall. `cargo test -p remotemac-core --test latency --
  --ignored --nocapture` prints what is held on links of several kinds.
* **The clipboard.** What was copied before a Mac's screen was opened up goes to it when it is; text
  that is copied a second time, after something else, is sent again; and a paste typed straight after
  a copy waits, on the host, for the text it is to paste.
* **The pointer.** When a tile is opened up the host says at once what the pointer looks like, where
  it used to say only when the shape next changed, and until a viewer knows it shows an arrow: there
  is always a pointer over the picture.

The camera extension and the microphone driver stay as they are, in Swift and C, since macOS loads
them itself. `RM_BUNDLE_ID=com.example.app scripts/build-native.sh [local|team] [output folder]` builds
the two for an app with that bundle identifier to embed; the top of the script says where they go
and how the app is to be signed.

## Command line

    RemoteMac --host [--port=47823] [--key=XXXXX-XXXXX-XXXXX-XXXXX]    share this Mac for this run
    RemoteMac --connect=mini.local[:port] [--key=…] [--view-only]      open a viewer straight away

The host listens on TCP and UDP port 47823 and advertises `_remotemac._tcp` over Bonjour.

## Layout

    App/Sources/Host         capture, encode loop, input injection, virtual camera and microphone feeders
    App/Sources/Viewer       session, display view and input capture, camera / microphone / playback
    App/Sources/UI           windows, menu bar item, self-test
    native/CameraExtension/  the RemoteMac Camera (CoreMediaIO system extension)
    native/AudioDriver/      the RemoteMac Microphone (CoreAudio server plug-in, C)
    Packages/RemoteMacKit    wire format, crypto, transport, codec wrappers, jitter buffers + tests
    scripts/                 build, self-test, driver test, icon
    crates/remotemac-core    the same wire format, crypto, transport and pacing in Rust (any platform)
    crates/remotemac-net     its sockets: control connection, UDP, discovery
    crates/remotemac-macos   capture, codec, input, displays, audio, camera, drawing and views (objc2)
    crates/remotemac         what an app uses: Host, Viewer, their settings and events; rmhost, rmbench, rmgrid

## Limits

* One viewer at a time (a new one replaces the current one), one display: the host's main display, or
  one made to fit the viewer. (The Rust host: one viewer at a time for each of its screens, above.)
* Screens beside the desktop have been exercised with test pictures in place of displays, not yet with
  displays made on a real Mac.
* Taking the desktop over on a host that does have monitors (*Made to Fit This Window*) has only been
  exercised with stand-in displays, not with real monitors mirroring.
* The access key is the only credential: anyone who has it can see and control the host. Use
  **New Key…** to revoke it.
* Trackpad pinch and rotate gestures are not forwarded (scrolling, including momentum, is).
* The clipboard syncs plain text only.
* macOS periodically asks the host to re-confirm Screen Recording access for apps that capture the screen.
