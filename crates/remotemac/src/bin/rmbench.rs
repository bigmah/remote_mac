//! rmbench: headless end-to-end benchmark of the streaming pipeline.
//! (Port of `Packages/RemoteMacKit/Sources/rmbench/main.swift`: the same options, and the same
//! report, line for line.)
//!
//! Renders a synthetic scrolling "desktop", pushes it through the real encoder, encrypted
//! transport (in-memory link with optional loss, or real UDP on loopback) and decoder, and
//! reports capture→decoded latency. Needs no screen-recording permission.
//!
//! ```text
//! cargo run --release -p remotemac --bin rmbench -- --width 2560 --height 1440 --fps 60 --seconds 10 --loss 0.02 --udp
//!
//! rmbench [--width N] [--height N] [--fps N] [--seconds S] [--bitrate MBPS] [--h264] [--444]
//!         [--loss 0…1] [--delay MS] [--jitter MS] [--udp] [--mode scroll|…] [--no-decode]
//! ```
//!
//! Run it for at least 10 seconds: an encoder that slows down a few seconds into a session (see
//! the real-time note in `remotemac-macos`'s `codec.rs`) looks fine in a shorter run.
//! `--no-decode` leaves the decoder out, which is what the host's encoder sees when the viewer
//! is another Mac (the two share hardware here). `--mode` anything but `scroll` shows a page
//! that stays where it is, with a caret that blinks.

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("rmbench measures the macOS encoder and decoder: it runs on macOS only");
    std::process::exit(1);
}

#[cfg(target_os = "macos")]
fn main() {
    macos::main();
}

#[cfg(target_os = "macos")]
mod macos {
    use std::collections::HashMap;
    use std::io;
    use std::net::{Ipv4Addr, SocketAddr};
    use std::process::exit;
    use std::ptr::{self, NonNull};
    use std::str::FromStr;
    use std::sync::{Arc, Mutex, OnceLock};
    use std::thread::sleep;
    use std::time::Duration;

    use objc2_core_foundation::{
        CFAttributedString, CFBoolean, CFDictionary, CFRetained, CFString, CFType, CGPoint, CGRect, CGSize,
    };
    use objc2_core_graphics::{
        CGBitmapContextCreate, CGColor, CGColorSpace, CGContext, CGImageAlphaInfo, CGImageByteOrderInfo,
        kCGColorSpaceSRGB,
    };
    use objc2_core_text::{CTFont, CTLine, kCTFontAttributeName, kCTForegroundColorAttributeName};
    use objc2_core_video::{
        CVAttachmentMode, CVPixelBuffer, CVPixelBufferCreate, kCVImageBufferColorPrimaries_ITU_R_709_2,
        kCVImageBufferColorPrimariesKey, kCVImageBufferTransferFunction_ITU_R_709_2,
        kCVImageBufferTransferFunctionKey, kCVImageBufferYCbCrMatrix_ITU_R_709_2, kCVImageBufferYCbCrMatrixKey,
        kCVPixelBufferCGBitmapContextCompatibilityKey, kCVPixelBufferIOSurfacePropertiesKey,
        kCVPixelFormatType_444YpCbCr8BiPlanarVideoRange,
    };
    use objc2_video_toolbox::VTPixelTransferSession;
    use remotemac::core::link::{Datagram, DatagramLink};
    use remotemac::core::{Clock, LoopbackImpairment, LoopbackLink, MediaEvent, PeerRole, SessionKeys, VideoCodec};
    use remotemac::macos::codec::{
        DecodedFrame, EncodedFrame, EncoderSettings, VideoDecoder, VideoEncoder, VideoFrameInfo,
    };
    use remotemac::macos::util::{PIXEL_FORMAT_420V, PIXEL_FORMAT_BGRA};
    use remotemac::macos::PixelBuffer;
    use remotemac::net::{MediaTransport, UdpLink};

    /// One of a framework's constants. They are `extern` statics, which Rust will not read
    /// outside `unsafe`.
    macro_rules! constant {
        ($name:ident) => {{
            // SAFETY: an immutable constant that the framework exports and sets up before any
            // code of ours runs.
            unsafe { $name }
        }};
    }

    struct Options {
        width: usize,
        height: usize,
        fps: usize,
        seconds: f64,
        loss: f64,
        delay: f64,
        jitter: f64,
        udp: bool,
        chroma444: bool,
        bitrate: i64,
        codec: VideoCodec,
        mode: String,
        decode: bool,
    }

    fn parse_options() -> Options {
        let mut o = Options {
            width: 2560,
            height: 1440,
            fps: 60,
            seconds: 5.0,
            loss: 0.0,
            delay: 0.0,
            jitter: 0.0,
            udp: false,
            chroma444: false,
            bitrate: 30_000_000,
            codec: VideoCodec::Hevc,
            mode: "scroll".to_string(),
            decode: true,
        };
        /// The option's value, if there is one and it is a number.
        fn number<T: FromStr>(value: Option<String>) -> Option<T> {
            value?.parse().ok()
        }
        let mut it = std::env::args_os().skip(1).map(|argument| argument.to_string_lossy().into_owned());
        while let Some(a) = it.next() {
            match a.as_str() {
                "--width" => o.width = number(it.next()).unwrap_or(o.width),
                "--height" => o.height = number(it.next()).unwrap_or(o.height),
                "--fps" => o.fps = number(it.next()).unwrap_or(o.fps),
                "--seconds" => o.seconds = number(it.next()).unwrap_or(o.seconds),
                "--loss" => o.loss = number(it.next()).unwrap_or(o.loss),
                "--delay" => o.delay = number(it.next()).unwrap_or(0.0) / 1000.0,
                "--jitter" => o.jitter = number(it.next()).unwrap_or(0.0) / 1000.0,
                "--bitrate" => o.bitrate = number::<i64>(it.next()).unwrap_or(30).saturating_mul(1_000_000),
                "--udp" => o.udp = true,
                "--444" => o.chroma444 = true,
                "--h264" => o.codec = VideoCodec::H264,
                "--mode" => o.mode = it.next().unwrap_or(o.mode),
                "--no-decode" => o.decode = false,
                _ => {
                    println!("unknown option {a}");
                    exit(2);
                }
            }
        }
        o
    }

    /// Say what went wrong and give up.
    fn fail(why: impl std::fmt::Display) -> ! {
        eprintln!("rmbench: {why}");
        exit(1);
    }

    /// A new pixel buffer backed by an IOSurface, as the encoder wants its frames.
    /// `for_drawing`: one that a CoreGraphics bitmap context can draw into.
    fn pixel_buffer(width: usize, height: usize, format: u32, for_drawing: bool) -> PixelBuffer {
        let no_properties = CFDictionary::<CFString, CFType>::empty();
        let mut keys: Vec<&CFString> = vec![constant!(kCVPixelBufferIOSurfacePropertiesKey)];
        let mut values: Vec<&CFType> = vec![&no_properties];
        if for_drawing {
            keys.push(constant!(kCVPixelBufferCGBitmapContextCompatibilityKey));
            values.push(CFBoolean::new(true));
        }
        let attributes = CFDictionary::<CFString, CFType>::from_slices(&keys, &values);
        let mut out: *mut CVPixelBuffer = ptr::null_mut();
        // SAFETY: the attributes are a dictionary of CFString keys to values of the kinds those
        // keys take (a dictionary, a boolean); `out` is a valid place for the buffer.
        let status = unsafe {
            CVPixelBufferCreate(None, width, height, format, Some(attributes.as_opaque()), NonNull::from(&mut out))
        };
        match NonNull::new(out) {
            // SAFETY: the buffer that was put in `out` is ours to release (the create rule).
            Some(buffer) if status == 0 => PixelBuffer::new(unsafe { CFRetained::from_raw(buffer) }),
            _ => fail(format!("could not make a {width}x{height} pixel buffer (status {status})")),
        }
    }

    /// A page of coloured monospace text, scrolled by `scroll` pixels: similar statistics to real UI.
    fn render_desktop(width: usize, height: usize, scroll: usize, caret: bool) -> PixelBuffer {
        let buffer = pixel_buffer(width, height, PIXEL_FORMAT_BGRA, true);
        buffer.fill(|pixels, bytes_per_row| {
            let Some(space) = CGColorSpace::with_name(Some(constant!(kCGColorSpaceSRGB))) else {
                fail("no sRGB colour space");
            };
            // SAFETY: `pixels` is the buffer's `height` rows of `bytes_per_row` bytes, 8 bits a
            // component in BGRA order with room for `width` pixels a row, and it outlives the
            // context, which is gone before this closure returns.
            let context = unsafe {
                CGBitmapContextCreate(
                    pixels.as_mut_ptr().cast(),
                    width,
                    height,
                    8,
                    bytes_per_row,
                    Some(&space),
                    CGImageAlphaInfo::PremultipliedFirst.0 | CGImageByteOrderInfo::Order32Little.0,
                )
            };
            let Some(context) = context else { fail("could not make a bitmap context to draw the page in") };
            let rect = |x: usize, y: usize, width: usize, height: usize| {
                CGRect::new(CGPoint::new(x as f64, y as f64), CGSize::new(width as f64, height as f64))
            };
            // Generic RGB, not sRGB: what Swift's `CGColor(red:green:blue:alpha:)` makes.
            let rgb = |red: f64, green: f64, blue: f64| CGColor::new_generic_rgb(red, green, blue, 1.0);
            CGContext::set_fill_color_with_color(Some(&context), Some(&rgb(1.0, 1.0, 1.0)));
            CGContext::fill_rect(Some(&context), rect(0, 0, width, height));
            // SAFETY: no matrix is given (null), which is allowed.
            let font = unsafe { CTFont::with_name(&CFString::from_static_str("Menlo"), 26.0, ptr::null()) };
            let colors = [rgb(0.1, 0.1, 0.1), rgb(0.8, 0.1, 0.1), rgb(0.1, 0.3, 0.9), rgb(0.1, 0.6, 0.2)];
            let mut line = 0usize;
            let mut y = height as i64 + (scroll % 34) as i64;
            while y > -40 {
                let n = line + scroll / 34;
                let text = CFString::from_str(&format!(
                    "func example{n}(_ value: Int) -> String {{ return \"The quick brown fox jumps over the lazy dog \\(value)\" }} // comment {line}"
                ));
                let attributes = CFDictionary::<CFString, CFType>::from_slices(
                    &[constant!(kCTFontAttributeName), constant!(kCTForegroundColorAttributeName)],
                    &[&font, &colors[n % colors.len()]],
                );
                // SAFETY: a live string, and attributes of the kinds their keys take (a CTFont,
                // a CGColor).
                let attributed = unsafe { CFAttributedString::new(None, Some(&text), Some(attributes.as_opaque())) };
                let Some(attributed) = attributed else { fail("could not make a line of text") };
                CGContext::set_text_position(Some(&context), 40.0, y as f64);
                // SAFETY: a live attributed string, and a live context to draw its line in.
                unsafe { CTLine::with_attributed_string(&attributed).draw(&context) };
                y -= 34;
                line += 1;
            }
            if caret {
                CGContext::set_fill_color_with_color(Some(&context), Some(&colors[0]));
                CGContext::fill_rect(Some(&context), rect(600, height / 2, 3, 30));
            }
        });
        buffer
    }

    /// The same picture in another pixel format.
    fn convert(source: &PixelBuffer, format: u32) -> PixelBuffer {
        let out = pixel_buffer(source.width(), source.height(), format, false);
        let mut session: *mut VTPixelTransferSession = ptr::null_mut();
        // SAFETY: `session` is a valid place for the session.
        let status = unsafe { VTPixelTransferSession::create(None, NonNull::from(&mut session)) };
        // SAFETY: a session that was put in `session` is ours to release (the create rule).
        let session = NonNull::new(session).map(|session| unsafe { CFRetained::from_raw(session) });
        let Some(session) = session.filter(|_| status == 0) else {
            fail(format!("could not make a pixel transfer session (status {status})"));
        };
        // SAFETY: two live pixel buffers; nothing else is using either yet.
        let status = unsafe { session.transfer_image(source.as_cv(), out.as_cv()) };
        if status != 0 {
            fail(format!("could not convert the page to the encoder's pixel format (status {status})"));
        }
        // Tagged the way ScreenCaptureKit tags its frames. The encoder is told the stream is
        // BT.709; a frame that says anything else (or nothing) gets converted first, which costs
        // milliseconds the app never pays.
        for (key, value) in [
            (constant!(kCVImageBufferColorPrimariesKey), constant!(kCVImageBufferColorPrimaries_ITU_R_709_2)),
            (constant!(kCVImageBufferTransferFunctionKey), constant!(kCVImageBufferTransferFunction_ITU_R_709_2)),
            (constant!(kCVImageBufferYCbCrMatrixKey), constant!(kCVImageBufferYCbCrMatrix_ITU_R_709_2)),
        ] {
            // SAFETY: a live buffer, and a value of the kind the key takes (a CFString).
            unsafe { out.as_cv().set_attachment(key, value, CVAttachmentMode::ShouldPropagate) };
        }
        out
    }

    fn percentile(values: &[f64], p: f64) -> f64 {
        if values.is_empty() {
            return 0.0;
        }
        let mut s = values.to_vec();
        s.sort_by(f64::total_cmp);
        s[(s.len() - 1).min((s.len() as f64 * p) as usize)]
    }

    /// A number the way Swift writes a `Double` into a string, which is how the original shows
    /// the ones in its "streaming" line: the fewest digits that read back as the same number,
    /// with a decimal point, or an exponent (signed, two digits at least) for the very small
    /// and the very large.
    fn swift_double(value: f64) -> String {
        if value.is_nan() {
            return "nan".to_string();
        }
        if value == 0.0 || value.is_infinite() || (1e-4..=9_007_199_254_740_992.0).contains(&value.abs()) {
            return format!("{value:?}");
        }
        let scientific = format!("{value:e}");
        let (digits, exponent) = scientific.split_once('e').unwrap_or((&scientific, "0"));
        let exponent: i32 = exponent.parse().unwrap_or(0);
        format!("{digits}e{}{:02}", if exponent < 0 { '-' } else { '+' }, exponent.abs())
    }

    /// Real UDP sockets on loopback, joined the way a session's are: the viewer's is connected
    /// to the host's; the host's is read by a task that hands its link what comes from the viewer.
    /// (The original has its viewer send a first datagram, for the listener to make the host's
    /// connection of; a socket needs none.)
    fn udp_links() -> io::Result<(Arc<UdpLink>, Arc<UdpLink>)> {
        let any = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
        let host_socket = Arc::new(remotemac::net::udp::bind(any)?);
        let viewer_socket = remotemac::net::udp::bind(any)?;
        let host_address = host_socket.local_addr()?;
        let viewer_address = viewer_socket.local_addr()?;
        let runtime = remotemac::net::runtime();
        let viewer_link = runtime.block_on(UdpLink::connected(viewer_socket, host_address))?;
        let host_link = UdpLink::to_peer(host_socket.clone(), viewer_address, None);
        let reading = host_link.clone();
        runtime.spawn(async move {
            let mut datagram = vec![0u8; 65536];
            while let Ok((length, peer)) = host_socket.recv_from(&mut datagram).await {
                if peer == viewer_address {
                    reading.deliver(Datagram::copy_from_slice(&datagram[..length]));
                }
            }
        });
        Ok((host_link, viewer_link))
    }

    /// What the callbacks count and time, for the report.
    #[derive(Default)]
    struct Measured {
        total_latency: Vec<f64>,
        encode_ms: Vec<f64>,
        decode_ms: Vec<f64>,
        network_ms: Vec<f64>,
        decoded: usize,
        decode_failures: usize,
        keyframe_requests: usize,
        bytes: usize,
        keyframes: usize,
        /// Capture time → when the encoder handed the frame over.
        sent_at: HashMap<u64, u64>,
    }

    fn millis(from_micros: u64, to_micros: u64) -> f64 {
        to_micros.saturating_sub(from_micros) as f64 / 1000.0
    }

    pub fn main() {
        let options = parse_options();
        let key = "BENCH-BENCH-BENCH-BENCH";
        let keys = (
            SessionKeys::derive(key, &[0; 16], &[0; 16], PeerRole::Host),
            SessionKeys::derive(key, &[0; 16], &[0; 16], PeerRole::Client),
        );

        let host_link: Arc<dyn DatagramLink>;
        let viewer_link: Arc<dyn DatagramLink>;
        let mut loopback: Option<Arc<LoopbackLink>> = None;
        if options.udp {
            let (h, v) = udp_links().unwrap_or_else(|error| fail(format!("no UDP sockets on loopback: {error}")));
            host_link = h;
            viewer_link = v;
            if options.loss > 0.0 {
                println!("note: --loss is only simulated on the in-memory link (omit --udp)");
            }
        } else {
            let (a, b) = LoopbackLink::pair(LoopbackImpairment {
                loss_rate: options.loss,
                delay: options.delay,
                jitter: options.jitter,
                allow_reordering: false,
            });
            loopback = Some(a.clone());
            host_link = a;
            viewer_link = b;
        }

        // The transports are started once the encoder and the decoder are there, as in the
        // original, and each of those is given what it calls when it is made: so what they
        // call finds the transports here.
        let host: Arc<OnceLock<MediaTransport>> = Arc::new(OnceLock::new());
        let viewer: Arc<OnceLock<MediaTransport>> = Arc::new(OnceLock::new());
        // Never held across a call into the encoder or the decoder: their callbacks take it.
        let measured = Arc::new(Mutex::new(Measured::default()));

        let encoder = VideoEncoder::new(
            EncoderSettings {
                width: options.width,
                height: options.height,
                fps: options.fps,
                bitrate: options.bitrate,
                codec: options.codec,
                chroma444: options.chroma444,
            },
            {
                let (measured, host) = (measured.clone(), host.clone());
                move |frame: EncodedFrame| {
                    {
                        let mut m = measured.lock().unwrap();
                        m.encode_ms.push(frame.encode_millis);
                        m.bytes += frame.payload.len();
                        if frame.keyframe {
                            m.keyframes += 1;
                        }
                        m.sent_at.insert(frame.capture_time_micros, Clock::now_micros());
                    }
                    if let Some(host) = host.get() {
                        host.send_video_frame(frame.payload, frame.keyframe);
                    }
                }
            },
            || {},
        );
        let encoder = Arc::new(encoder.unwrap_or_else(|error| fail(error)));
        let decoder = Arc::new(VideoDecoder::new(
            None,
            {
                let measured = measured.clone();
                move |frame: DecodedFrame| {
                    let now = Clock::now_micros();
                    let mut m = measured.lock().unwrap();
                    m.decoded += 1;
                    m.total_latency.push(millis(frame.capture_time_micros, now));
                    m.decode_ms.push(frame.decode_millis);
                }
            },
            {
                let (measured, viewer, encoder) = (measured.clone(), viewer.clone(), encoder.clone());
                move || {
                    measured.lock().unwrap().decode_failures += 1;
                    if let Some(viewer) = viewer.get() {
                        viewer.resync_incoming_video();
                    }
                    encoder.request_keyframe();
                }
            },
        ));

        let _ = host.set(MediaTransport::start(host_link, &keys.0, |_| {}));
        let _ = viewer.set(MediaTransport::start(viewer_link, &keys.1, {
            let (measured, encoder, decode) = (measured.clone(), encoder.clone(), options.decode);
            move |event| match event {
                MediaEvent::VideoFrame(frame) => {
                    let now = Clock::now_micros();
                    if let Some(capture) = VideoFrameInfo::capture_time_micros(&frame.data) {
                        let mut m = measured.lock().unwrap();
                        if let Some(sent) = m.sent_at.remove(&capture) {
                            m.network_ms.push(millis(sent, now));
                        }
                        if !decode {
                            m.decoded += 1;
                            m.total_latency.push(millis(capture, now));
                        }
                    }
                    if decode {
                        decoder.decode(&frame.data);
                    }
                }
                MediaEvent::NeedKeyframe => {
                    measured.lock().unwrap().keyframe_requests += 1;
                    encoder.request_keyframe();
                }
                MediaEvent::Audio { .. } | MediaEvent::SessionPacket { .. } => {}
            }
        }));
        let (Some(host), Some(viewer)) = (host.get(), viewer.get()) else { fail("the transports did not start") };

        let source_format =
            if encoder.chroma444() { kCVPixelFormatType_444YpCbCr8BiPlanarVideoRange } else { PIXEL_FORMAT_420V };
        println!("rendering source frames…");
        let source_frames: Vec<PixelBuffer> = (0..24)
            .map(|i| {
                let scroll = if options.mode == "scroll" { i * 23 } else { 0 };
                convert(&render_desktop(options.width, options.height, scroll, i % 2 == 0), source_format)
            })
            .collect();

        let total = (options.seconds * options.fps as f64) as usize;
        println!(
            "streaming {}x{} @{} for {}s  codec={} 4:4:4={} link={} loss={}% delay={}ms jitter={}ms",
            options.width,
            options.height,
            options.fps,
            swift_double(options.seconds),
            match options.codec {
                VideoCodec::Hevc => "hevc",
                VideoCodec::H264 => "h264",
            },
            encoder.chroma444(),
            if options.udp { "udp-loopback" } else { "memory" },
            swift_double(options.loss * 100.0),
            swift_double(options.delay * 1000.0),
            swift_double(options.jitter * 1000.0),
        );
        let interval = 1.0 / options.fps as f64;
        let start = Clock::now();
        let mut submitted = 0;
        for i in 0..total {
            let due = start + i as f64 * interval;
            let wait = due - Clock::now();
            if wait > 0.0 {
                sleep(Duration::from_micros((wait * 1e6) as u64));
            }
            if encoder.encode(&source_frames[i % source_frames.len()], Clock::now_micros(), false) {
                submitted += 1;
            }
        }
        sleep(Duration::from_micros(400_000));
        let elapsed = Clock::now() - start - 0.4;

        let decoded = {
            let m = measured.lock().unwrap();
            let skip = (m.total_latency.len() / 10).min(30); // ignore encoder warm-up
            let lat = &m.total_latency[skip..];
            println!(
                "frames: submitted={} decoded={} ({:.1} fps)  keyframes={}  keyframe requests={}  decode failures={}",
                submitted,
                m.decoded,
                m.decoded as f64 / elapsed,
                m.keyframes,
                m.keyframe_requests,
                m.decode_failures,
            );
            println!("bitrate: {:.1} Mbps", m.bytes as f64 * 8.0 / elapsed / 1e6);
            println!(
                "capture→{} latency ms: p50={:.1} p95={:.1} p99={:.1} max={:.1}",
                if options.decode { "decoded" } else { "received" },
                percentile(lat, 0.5),
                percentile(lat, 0.95),
                percentile(lat, 0.99),
                lat.iter().copied().reduce(f64::max).unwrap_or(0.0),
            );
            println!(
                "  encode ms: p50={:.1} p95={:.1}   network ms: p50={:.1} p95={:.1}   decode ms: p50={:.1} p95={:.1}",
                percentile(&m.encode_ms, 0.5),
                percentile(&m.encode_ms, 0.95),
                percentile(&m.network_ms, 0.5),
                percentile(&m.network_ms, 0.95),
                percentile(&m.decode_ms, 0.5),
                percentile(&m.decode_ms, 0.95),
            );
            // The encoder must be as quick late in a session as at its start.
            let count = m.encode_ms.len();
            let quarter = (count / 4).max(1);
            let tail = &m.encode_ms[count.saturating_sub(quarter)..];
            let first = (count / 10).min(30);
            let head = &m.encode_ms[first..(first + quarter).min(count)];
            println!(
                "  encode ms, first quarter vs last: p50 {:.1} → {:.1}",
                percentile(head, 0.5),
                percentile(tail, 0.5),
            );
            m.decoded
        };
        let (hs, vs) = (host.stats(), viewer.stats());
        println!(
            "transport: sent {} KiB, retransmitted packets={}, receiver nacked={} dups={} skipped frames={} rtt={:.2}ms",
            hs.bytes_sent / 1024,
            hs.retransmitted_packets,
            vs.receive.packets_nacked,
            vs.receive.duplicate_packets,
            vs.receive.frames_skipped,
            viewer.rtt() * 1000.0,
        );
        if let Some(loopback) = loopback {
            println!("link: {} datagrams host→viewer, {} dropped", loopback.sent(), loopback.dropped());
        }
        exit(if decoded > 0 { 0 } else { 1 });
    }

    #[cfg(test)]
    mod tests {
        use super::{percentile, swift_double};

        /// What `print("\(value)")` writes for each of these in Swift 6.
        #[test]
        fn doubles_are_written_as_swift_writes_them() {
            let written: [(f64, &str); 32] = [
                (0.0, "0.0"),
                (-0.0, "-0.0"),
                (5.0, "5.0"),
                (7.5, "7.5"),
                (0.02 * 100.0, "2.0"),
                (0.07 * 100.0, "7.000000000000001"),
                (5.0 / 1000.0 * 1000.0, "5.0"),
                (0.3 / 1000.0 * 1000.0, "0.3"),
                (0.1 + 0.2, "0.30000000000000004"),
                (33.3, "33.3"),
                (0.001, "0.001"),
                (0.0001, "0.0001"),
                (0.00012345, "0.00012345"),
                (0.00001, "1e-05"),
                (0.0000999, "9.99e-05"),
                (1e-7 * 100.0, "9.999999999999999e-06"),
                (1.5e-9, "1.5e-09"),
                (1e-100, "1e-100"),
                (-2.5e-8, "-2.5e-08"),
                (1e15, "1000000000000000.0"),
                (9007199254740992.0, "9007199254740992.0"),
                (9007199254740994.0, "9.007199254740994e+15"),
                (1e16, "1e+16"),
                (36028797018963968.0, "3.602879701896397e+16"),
                (1.5e17, "1.5e+17"),
                (123456789012345680.0, "1.2345678901234568e+17"),
                (1.2345e25, "1.2345e+25"),
                (1e100, "1e+100"),
                (-1e17, "-1e+17"),
                (f64::NAN, "nan"),
                (f64::INFINITY, "inf"),
                (f64::NEG_INFINITY, "-inf"),
            ];
            for (value, text) in written {
                assert_eq!(swift_double(value), text);
            }
        }

        #[test]
        fn percentiles() {
            assert_eq!(percentile(&[], 0.5), 0.0);
            assert_eq!(percentile(&[3.0], 0.99), 3.0);
            let values: Vec<f64> = (1..=100).rev().map(f64::from).collect();
            assert_eq!(percentile(&values, 0.5), 51.0);
            assert_eq!(percentile(&values, 0.95), 96.0);
            assert_eq!(percentile(&values, 0.99), 100.0);
            assert_eq!(percentile(&values, 1.0), 100.0);
        }
    }
}
