//! The hardware encoder and decoder, through a round trip.
//! (Port of `VideoCodecTests` in `Packages/RemoteMacKit/Tests/RemoteMacKitTests/MediaTests.swift`.)
#![cfg(target_os = "macos")]

use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use objc2_core_foundation::{CFDictionary, CFRetained, CFString, CFType};
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferCreate, CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRowOfPlane,
    CVPixelBufferGetHeightOfPlane, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags,
    CVPixelBufferUnlockBaseAddress, kCVPixelBufferIOSurfacePropertiesKey,
    kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, kCVPixelFormatType_444YpCbCr8BiPlanarFullRange,
    kCVPixelFormatType_444YpCbCr8BiPlanarVideoRange, kCVPixelFormatType_444YpCbCr10BiPlanarFullRange,
    kCVPixelFormatType_444YpCbCr10BiPlanarVideoRange,
};
use remotemac_core::VideoCodec;
use remotemac_macos::codec::{DecodedFrame, EncodedFrame, EncoderSettings, VideoDecoder, VideoEncoder, VideoFrameInfo};
use remotemac_macos::{PixelBuffer, Worker};

/// A 4:2:0 picture of diagonal bands, different for each `seed`.
fn make_buffer(w: usize, h: usize, seed: usize) -> PixelBuffer {
    let no_properties = CFDictionary::<CFString, CFType>::empty();
    // SAFETY: a constant that CoreVideo exports.
    let key = unsafe { kCVPixelBufferIOSurfacePropertiesKey };
    let attributes = CFDictionary::<CFString, CFType>::from_slices(&[key], &[&no_properties]);
    let mut out: *mut CVPixelBuffer = ptr::null_mut();
    // SAFETY: the attributes are a dictionary of a CFString key to a dictionary; `out` is a
    // valid place for the buffer.
    let status = unsafe {
        CVPixelBufferCreate(
            None,
            w,
            h,
            kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
            Some(attributes.as_opaque()),
            NonNull::from(&mut out),
        )
    };
    assert_eq!(status, 0, "CVPixelBufferCreate");
    // SAFETY: the buffer that was put in `out` is ours to release (the create rule).
    let buffer = unsafe { CFRetained::from_raw(NonNull::new(out).expect("a pixel buffer")) };
    // SAFETY: a live pixel buffer.
    unsafe { CVPixelBufferLockBaseAddress(&buffer, CVPixelBufferLockFlags(0)) };
    for plane in 0..2 {
        let base = CVPixelBufferGetBaseAddressOfPlane(&buffer, plane).cast::<u8>();
        let bytes_per_row = CVPixelBufferGetBytesPerRowOfPlane(&buffer, plane);
        let rows = CVPixelBufferGetHeightOfPlane(&buffer, plane);
        // SAFETY: while the buffer is locked the plane is `rows` rows of `bytes_per_row`
        // bytes at `base`, and nothing else reads or writes them.
        let bytes = unsafe { std::slice::from_raw_parts_mut(base, rows * bytes_per_row) };
        for y in 0..rows {
            for x in 0..bytes_per_row {
                bytes[y * bytes_per_row + x] = if plane == 0 { ((x / 16 + y / 16 + seed) * 40) as u8 } else { 128 };
            }
        }
    }
    // SAFETY: a live pixel buffer that was locked above with the same flags.
    unsafe { CVPixelBufferUnlockBaseAddress(&buffer, CVPixelBufferLockFlags(0)) };
    PixelBuffer::new(buffer)
}

/// Take from `rx` until there are `count`, or `timeout` has gone by.
fn collect<T>(rx: &mpsc::Receiver<T>, count: usize, timeout: Duration) -> Vec<T> {
    let deadline = Instant::now() + timeout;
    let mut all = Vec::new();
    while all.len() < count {
        let Some(left) = deadline.checked_duration_since(Instant::now()) else { break };
        match rx.recv_timeout(left) {
            Ok(item) => all.push(item),
            Err(_) => break,
        }
    }
    all
}

/// An encoder and a decoder joined up the way a session joins them: what the encoder makes
/// goes to the decoder on a thread of its own, in order.
struct Pipeline {
    encoder: VideoEncoder,
    encoded: Arc<Mutex<Vec<EncodedFrame>>>,
    decoded: mpsc::Receiver<DecodedFrame>,
    decoder_failures: Arc<AtomicUsize>,
    encoder_drops: Arc<AtomicUsize>,
}

impl Pipeline {
    fn new(settings: EncoderSettings) -> Self {
        let (decoded_tx, decoded) = mpsc::channel();
        let decoded_tx = Mutex::new(decoded_tx);
        let decoder_failures = Arc::new(AtomicUsize::new(0));
        let encoder_drops = Arc::new(AtomicUsize::new(0));
        let failures = decoder_failures.clone();
        let decoder = Arc::new(VideoDecoder::new(
            None,
            move |frame| {
                let _ = decoded_tx.lock().unwrap().send(frame);
            },
            move || {
                failures.fetch_add(1, Ordering::SeqCst);
            },
        ));
        let encoded = Arc::new(Mutex::new(Vec::new()));
        let decode_queue = Worker::new("t.decode");
        let sink = encoded.clone();
        let drops = encoder_drops.clone();
        let encoder = VideoEncoder::new(
            settings,
            move |frame: EncodedFrame| {
                sink.lock().unwrap().push(frame.clone());
                let decoder = decoder.clone();
                decode_queue.run(move || decoder.decode(&frame.payload));
            },
            move || {
                drops.fetch_add(1, Ordering::SeqCst);
            },
        )
        .expect("an encoder");
        Self { encoder, encoded, decoded, decoder_failures, encoder_drops }
    }
}

struct RoundTrip {
    frames: Vec<DecodedFrame>,
    encoded: Vec<EncodedFrame>,
    encoder444: bool,
}

fn round_trip(codec: VideoCodec, chroma444: bool) -> RoundTrip {
    let (width, height) = (1280, 720);
    let pipeline = Pipeline::new(EncoderSettings { width, height, fps: 60, bitrate: 8_000_000, codec, chroma444 });
    for i in 0..30usize {
        if i == 20 {
            pipeline.encoder.request_keyframe();
        }
        assert!(pipeline.encoder.encode(&make_buffer(width, height, i), 1_000_000 + i as u64 * 16_667, false));
        thread::sleep(Duration::from_millis(4));
    }
    let frames = collect(&pipeline.decoded, 30, Duration::from_secs(10));
    assert_eq!(frames.len(), 30, "decoded");
    assert_eq!(pipeline.decoder_failures.load(Ordering::SeqCst), 0, "decoder failure");
    let encoded = pipeline.encoded.lock().unwrap().clone();
    RoundTrip { frames, encoded, encoder444: pipeline.encoder.chroma444() }
}

fn keyframe_positions(encoded: &[EncodedFrame]) -> Vec<usize> {
    encoded.iter().enumerate().filter(|(_, frame)| frame.keyframe).map(|(index, _)| index).collect()
}

#[test]
fn hevc_round_trip_keeps_order_timestamps_and_size() {
    let r = round_trip(VideoCodec::Hevc, false);
    let times: Vec<u64> = r.frames.iter().map(|frame| frame.capture_time_micros).collect();
    assert_eq!(times, (0..30u64).map(|i| 1_000_000 + i * 16_667).collect::<Vec<_>>());
    assert_eq!(r.frames[0].pixel_buffer.width(), 1280);
    assert_eq!(r.frames[0].pixel_buffer.height(), 720);
    // Exactly the first frame and the requested one are keyframes: no periodic IDRs.
    assert_eq!(keyframe_positions(&r.encoded), [0, 20]);
    // What the decoder says of each frame is what the encoder said.
    let decoded_keyframes: Vec<bool> = r.frames.iter().map(|frame| frame.keyframe).collect();
    assert_eq!(decoded_keyframes, r.encoded.iter().map(|frame| frame.keyframe).collect::<Vec<_>>());
    assert!(r.frames.iter().all(|frame| frame.decode_millis > 0.0 && frame.decode_millis < 5_000.0));
    assert!(r.encoded.iter().all(|frame| frame.encode_millis > 0.0 && frame.encode_millis < 5_000.0));
}

#[test]
fn h264_round_trip() {
    let r = round_trip(VideoCodec::H264, false);
    assert_eq!(r.frames.len(), 30);
    assert_eq!(keyframe_positions(&r.encoded), [0, 20]);
}

#[test]
fn chroma444_decodes_to_full_chroma_when_supported() {
    let r = round_trip(VideoCodec::Hevc, true);
    assert_eq!(r.frames.len(), 30);
    if !r.encoder444 {
        eprintln!("skipped: the hardware encoder on this Mac does not offer 4:4:4");
        return;
    }
    assert!(r.encoded.iter().all(|frame| VideoFrameInfo::parse(&frame.payload).is_some_and(|info| info.chroma444)));
    let format = r.frames[0].pixel_buffer.pixel_format();
    let full = [
        kCVPixelFormatType_444YpCbCr8BiPlanarVideoRange,
        kCVPixelFormatType_444YpCbCr8BiPlanarFullRange,
        kCVPixelFormatType_444YpCbCr10BiPlanarVideoRange,
        kCVPixelFormatType_444YpCbCr10BiPlanarFullRange,
    ];
    // The hardware decoder may hand back its compressed surface formats ('&8f4', '&8v4', '&xv4'…),
    // whose last character is the chroma layout: 0 = 4:2:0, 2 = 4:2:2, 4 = 4:4:4.
    let compressed444 = (format >> 24) as u8 == b'&' && (format & 0xFF) as u8 == b'4';
    assert!(full.contains(&format) || compressed444, "decoded format {format:#x} is chroma-subsampled");
}

#[test]
fn still_frames_are_marked_all_the_way_through_and_repeated_timestamps_are_accepted() {
    let pipeline = Pipeline::new(EncoderSettings::new(640, 360, 60, 2_000_000));
    // What the host does: a captured frame, the same frame again because the encoder was busy (same
    // capture time, which the encoder must not reject as going backwards), then re-encodes of the
    // picture while nothing moves.
    let picture = make_buffer(640, 360, 3);
    let times: [u64; 8] = [7_000_000, 7_000_000, 7_100_000, 7_130_000, 7_160_000, 7_190_000, 7_220_000, 7_250_000];
    for (i, time) in times.iter().enumerate() {
        assert!(pipeline.encoder.encode(&picture, *time, i >= 2));
        thread::sleep(Duration::from_millis(8));
    }
    let decoded = collect(&pipeline.decoded, 8, Duration::from_secs(10));
    assert_eq!(decoded.len(), 8, "decoded");
    assert_eq!(pipeline.decoder_failures.load(Ordering::SeqCst), 0, "decoder failure");
    assert_eq!(pipeline.encoder_drops.load(Ordering::SeqCst), 0, "encoder dropped a frame");
    let encoded = pipeline.encoded.lock().unwrap().clone();
    let expected: Vec<bool> = (0..times.len()).map(|i| i >= 2).collect();
    assert_eq!(encoded.iter().map(|frame| frame.still).collect::<Vec<_>>(), expected);
    assert_eq!(encoded.iter().map(|frame| VideoFrameInfo::is_still(&frame.payload)).collect::<Vec<_>>(), expected);
    assert_eq!(decoded.iter().map(|frame| frame.still).collect::<Vec<_>>(), expected);
    assert_eq!(
        decoded.iter().map(|frame| frame.capture_time_micros).collect::<Vec<_>>(),
        times,
        "the header carries the true capture time"
    );
    assert_eq!(encoded.iter().filter(|frame| frame.keyframe).count(), 1);
    assert!(!VideoFrameInfo::is_still(&[]));
}

/// Three frames of a stream: a keyframe and two that follow it.
fn three_frames_of(settings: EncoderSettings) -> Vec<EncodedFrame> {
    let (tx, rx) = mpsc::channel();
    let tx = Mutex::new(tx);
    let encoder = VideoEncoder::new(
        settings,
        move |frame| {
            let _ = tx.lock().unwrap().send(frame);
        },
        || {},
    )
    .expect("an encoder");
    for i in 0..3usize {
        encoder.encode(&make_buffer(settings.width, settings.height, i), i as u64, false);
        thread::sleep(Duration::from_millis(10));
    }
    let payloads = collect(&rx, 3, Duration::from_secs(5));
    assert_eq!(payloads.len(), 3, "encoded");
    payloads
}

/// Three frames of a 640×360 HEVC stream.
fn three_frames() -> Vec<EncodedFrame> {
    three_frames_of(EncoderSettings::new(640, 360, 60, 2_000_000))
}

#[test]
fn decoder_reports_failure_for_delta_before_keyframe_and_garbage() {
    let payloads = three_frames();
    let failures = Arc::new(AtomicUsize::new(0));
    let (ok_tx, ok) = mpsc::channel();
    let ok_tx = Mutex::new(ok_tx);
    let counter = failures.clone();
    let decoder = VideoDecoder::new(
        None,
        move |frame| {
            let _ = ok_tx.lock().unwrap().send(frame);
        },
        move || {
            counter.fetch_add(1, Ordering::SeqCst);
        },
    );
    decoder.decode(&payloads[1].payload); // delta with no keyframe seen
    assert_eq!(failures.load(Ordering::SeqCst), 1);
    decoder.decode(&[1, 2, 3]);
    decoder.decode(&[]);
    decoder.decode(&payloads[0].payload[..20]); // keyframe header cut off inside the parameter sets
    assert_eq!(failures.load(Ordering::SeqCst), 4);
    // And it still works once a real keyframe shows up.
    decoder.decode(&payloads[0].payload);
    assert_eq!(collect(&ok, 1, Duration::from_secs(5)).len(), 1, "decoded");
    assert_eq!(failures.load(Ordering::SeqCst), 4);
}

// What follows is not in the Swift tests: it holds the Rust side to what is particular to it.

#[test]
fn encoder_and_decoder_cross_threads() {
    fn crosses_threads<T: Send + Sync>() {}
    crosses_threads::<VideoEncoder>();
    crosses_threads::<VideoDecoder>();
    crosses_threads::<EncodedFrame>();
    crosses_threads::<DecodedFrame>();
}

/// The layout that the Swift app writes and reads, byte for byte.
#[test]
fn payload_is_laid_out_as_the_swift_app_lays_it_out() {
    for codec in [VideoCodec::Hevc, VideoCodec::H264] {
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        let encoder = VideoEncoder::new(
            EncoderSettings { width: 640, height: 360, fps: 60, bitrate: 2_000_000, codec, chroma444: false },
            move |frame: EncodedFrame| {
                let _ = tx.lock().unwrap().send(frame);
            },
            || {},
        )
        .expect("an encoder");
        let times = [0x0102_0304_0506_0708u64, 0x0102_0304_0506_0709];
        for (i, time) in times.iter().enumerate() {
            assert!(encoder.encode(&make_buffer(640, 360, i), *time, i == 1));
            thread::sleep(Duration::from_millis(10));
        }
        let frames = collect(&rx, 2, Duration::from_secs(5));
        assert_eq!(frames.len(), 2);
        let hevc = codec == VideoCodec::Hevc;
        let codec_flag = if hevc { 2 } else { 0 };

        // The keyframe: header, parameter sets, NAL units.
        let key = &frames[0].payload;
        assert!(frames[0].keyframe);
        assert_eq!(key[0], 1 | codec_flag);
        assert_eq!(key[1..9], [1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(key[9..13], [0x02, 0x80, 0x01, 0x68], "640 and 360, big-endian");
        let count = key[13] as usize;
        assert_eq!(count, if hevc { 3 } else { 2 }, "VPS, SPS and PPS, or SPS and PPS");
        let mut at = 14;
        let mut kinds = Vec::new();
        for _ in 0..count {
            let length = u16::from_be_bytes([key[at], key[at + 1]]) as usize;
            assert!(length > 0);
            kinds.push(if hevc { (key[at + 2] >> 1) & 0x3F } else { key[at + 2] & 0x1F });
            at += 2 + length;
        }
        assert_eq!(kinds, if hevc { vec![32, 33, 34] } else { vec![7, 8] });
        assert!(nal_units_fill(&key[at..]), "4-byte lengths and NAL units to the end of the payload");

        // The frame after it: header, NAL units.
        let delta = &frames[1].payload;
        assert!(!frames[1].keyframe);
        assert_eq!(delta[0], 8 | codec_flag, "still, and not a keyframe");
        assert_eq!(delta[1..9], [1, 2, 3, 4, 5, 6, 7, 9]);
        assert_eq!(delta[9..13], [0x02, 0x80, 0x01, 0x68]);
        assert!(nal_units_fill(&delta[VideoFrameInfo::HEADER_SIZE..]));

        let info = VideoFrameInfo::parse(key).expect("a header");
        assert_eq!(
            info,
            VideoFrameInfo {
                keyframe: true,
                hevc,
                chroma444: false,
                still: false,
                capture_time_micros: times[0],
                width: 640,
                height: 360,
            }
        );
        assert_eq!(VideoFrameInfo::capture_time_micros(delta), Some(times[1]));
    }
}

/// Whether `data` is NAL units, each behind a 4-byte length, and nothing else.
fn nal_units_fill(data: &[u8]) -> bool {
    let mut at = 0;
    let mut units = 0;
    while at + 4 <= data.len() {
        let length = u32::from_be_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]]) as usize;
        if length == 0 {
            return false;
        }
        at += 4 + length;
        units += 1;
    }
    units > 0 && at == data.len()
}

#[test]
fn header_is_read_without_decoding() {
    let header = [0x0F, 0, 0, 0, 0, 0, 0x6A, 0xCF, 0xC0, 0x0C, 0x20, 0x07, 0xD6];
    assert_eq!(
        VideoFrameInfo::parse(&header),
        Some(VideoFrameInfo {
            keyframe: true,
            hevc: true,
            chroma444: true,
            still: true,
            capture_time_micros: 7_000_000,
            width: 3104,
            height: 2006,
        })
    );
    assert_eq!(VideoFrameInfo::parse(&[0x04, 0, 0, 0, 0, 0, 0, 0, 1, 0, 2, 0, 3, 0xFF]).map(|info| info.chroma444), Some(true));
    assert_eq!(VideoFrameInfo::parse(&header[..12]), None);
    assert_eq!(VideoFrameInfo::parse(&[]), None);
    // The capture time needs only the first nine bytes.
    assert_eq!(VideoFrameInfo::capture_time_micros(&header), Some(7_000_000));
    assert_eq!(VideoFrameInfo::capture_time_micros(&header[..9]), Some(7_000_000));
    assert_eq!(VideoFrameInfo::capture_time_micros(&header[..8]), None);
    assert_eq!(VideoFrameInfo::capture_time_micros(&[]), None);
    assert!(VideoFrameInfo::is_still(&[8]));
    assert!(!VideoFrameInfo::is_still(&[7]));
    assert!(!VideoFrameInfo::is_still(&[]));
}

#[test]
fn encoder_can_be_invalidated_while_a_callback_runs_and_more_than_once() {
    let (entered_tx, entered) = mpsc::channel();
    let entered_tx = Mutex::new(entered_tx);
    let release = Arc::new(AtomicBool::new(false));
    let running = Arc::new(AtomicBool::new(false));
    let calls = Arc::new(AtomicUsize::new(0));
    let (hold, in_callback, count, dropped) = (release.clone(), running.clone(), calls.clone(), calls.clone());
    let encoder = Arc::new(
        VideoEncoder::new(
            EncoderSettings::new(640, 360, 60, 2_000_000),
            move |frame: EncodedFrame| {
                if frame.keyframe {
                    count.fetch_add(1, Ordering::SeqCst);
                    return; // the first frame: VideoToolbox keeps `encode` waiting for this one
                }
                in_callback.store(true, Ordering::SeqCst);
                let _ = entered_tx.lock().unwrap().send(());
                // Stay in the callback until the test says to go on (or for five seconds), and
                // then a little longer.
                let until = Instant::now() + Duration::from_secs(5);
                while !hold.load(Ordering::SeqCst) && Instant::now() < until {
                    thread::sleep(Duration::from_millis(1));
                }
                thread::sleep(Duration::from_millis(20));
                in_callback.store(false, Ordering::SeqCst);
                count.fetch_add(1, Ordering::SeqCst);
            },
            move || {
                dropped.fetch_add(1, Ordering::SeqCst);
            },
        )
        .expect("an encoder"),
    );
    // Several frames go in while the second one's callback is still running.
    for i in 0..5usize {
        assert!(encoder.encode(&make_buffer(640, 360, i), 1_000 + i as u64 * 16_667, false));
        thread::sleep(Duration::from_millis(10));
    }
    entered.recv_timeout(Duration::from_secs(5)).expect("the second frame out");
    assert!(running.load(Ordering::SeqCst));

    // Invalidate from two other threads at once while the callback is running.
    let returned = Arc::new(AtomicUsize::new(0));
    let invalidators: Vec<_> = (0..2)
        .map(|_| {
            let (encoder, running, returned, calls) =
                (encoder.clone(), running.clone(), returned.clone(), calls.clone());
            thread::spawn(move || {
                encoder.invalidate();
                returned.fetch_add(1, Ordering::SeqCst);
                // What it came back to: no callback running, and so many frames done with.
                (running.load(Ordering::SeqCst), calls.load(Ordering::SeqCst))
            })
        })
        .collect();
    thread::sleep(Duration::from_millis(150));
    assert_eq!(returned.load(Ordering::SeqCst), 0, "invalidate did not wait for the callback");
    // Nothing goes in from here on, even before the callback has returned.
    assert!(!encoder.encode(&make_buffer(640, 360, 8), 500_000, false));
    release.store(true, Ordering::SeqCst);
    for invalidator in invalidators {
        // Each of the five frames that were taken came out, or was reported as dropped, before
        // either call returned.
        assert_eq!(invalidator.join().expect("invalidate to return"), (false, 5));
    }
    // Again, from here: nothing to do, and nothing waits.
    encoder.invalidate();
    encoder.invalidate();
    assert!(!encoder.encode(&make_buffer(640, 360, 9), 1_000_000, false));
    encoder.set_bitrate(1_000_000);
    encoder.request_keyframe();
    thread::sleep(Duration::from_millis(300));
    assert_eq!(calls.load(Ordering::SeqCst), 5, "a callback after invalidate");
    assert_eq!(encoder.settings().bitrate, 2_000_000, "an invalidated encoder keeps its settings");
}

#[test]
fn encoder_can_be_invalidated_from_inside_its_own_callback() {
    let slot: Arc<Mutex<Option<Arc<VideoEncoder>>>> = Arc::new(Mutex::new(None));
    let calls = Arc::new(AtomicUsize::new(0));
    let (done_tx, done) = mpsc::channel();
    let done_tx = Mutex::new(done_tx);
    let (holder, count) = (slot.clone(), calls.clone());
    let encoder = Arc::new(
        VideoEncoder::new(
            EncoderSettings::new(640, 360, 60, 2_000_000),
            move |frame: EncodedFrame| {
                count.fetch_add(1, Ordering::SeqCst);
                if frame.keyframe {
                    return;
                }
                let encoder = holder.lock().unwrap().clone();
                if let Some(encoder) = encoder {
                    encoder.invalidate();
                    encoder.invalidate();
                }
                let _ = done_tx.lock().unwrap().send(());
            },
            || {},
        )
        .expect("an encoder"),
    );
    *slot.lock().unwrap() = Some(encoder.clone());
    for i in 0..5usize {
        encoder.encode(&make_buffer(640, 360, i), 1_000 + i as u64 * 16_667, false);
        thread::sleep(Duration::from_millis(10));
    }
    done.recv_timeout(Duration::from_secs(5)).expect("invalidate to return when called from inside the callback");
    assert!(!encoder.encode(&make_buffer(640, 360, 9), 1_000_000, false));
    // From outside as well, once it has been done from inside.
    encoder.invalidate();
    thread::sleep(Duration::from_millis(300));
    assert_eq!(calls.load(Ordering::SeqCst), 2, "the callback that invalidated was the last");
    *slot.lock().unwrap() = None;
}

#[test]
fn encoder_can_be_dropped_from_inside_its_own_callback() {
    let slot: Arc<Mutex<Option<Arc<VideoEncoder>>>> = Arc::new(Mutex::new(None));
    let (done_tx, done) = mpsc::channel();
    let done_tx = Mutex::new(done_tx);
    let holder = slot.clone();
    let encoder = Arc::new(
        VideoEncoder::new(
            EncoderSettings::new(640, 360, 60, 2_000_000),
            move |frame: EncodedFrame| {
                if frame.keyframe {
                    return;
                }
                // Take the encoder, wait to be the only one that has it, and let go of it here.
                let Some(encoder) = holder.lock().unwrap().take() else { return };
                let until = Instant::now() + Duration::from_secs(5);
                while Arc::strong_count(&encoder) > 1 && Instant::now() < until {
                    thread::sleep(Duration::from_millis(1));
                }
                let last = Arc::strong_count(&encoder) == 1;
                drop(encoder);
                let _ = done_tx.lock().unwrap().send(last);
            },
            || {},
        )
        .expect("an encoder"),
    );
    *slot.lock().unwrap() = Some(encoder.clone());
    for i in 0..3usize {
        encoder.encode(&make_buffer(640, 360, i), 1_000 + i as u64 * 16_667, false);
        thread::sleep(Duration::from_millis(10));
    }
    drop(encoder);
    let last = done.recv_timeout(Duration::from_secs(5)).expect("the encoder to be dropped inside the callback");
    assert!(last, "the callback had the last reference");
}

#[test]
fn decoder_can_be_invalidated_from_inside_its_own_callback() {
    let payloads = three_frames();
    let slot: Arc<Mutex<Option<Arc<VideoDecoder>>>> = Arc::new(Mutex::new(None));
    let (done_tx, done) = mpsc::channel();
    let done_tx = Mutex::new(done_tx);
    let holder = slot.clone();
    let decoder = Arc::new(VideoDecoder::new(
        None,
        move |frame: DecodedFrame| {
            let decoder = holder.lock().unwrap().clone();
            if let Some(decoder) = decoder {
                decoder.invalidate();
                decoder.invalidate();
            }
            let _ = done_tx.lock().unwrap().send(frame.capture_time_micros);
        },
        || {},
    ));
    *slot.lock().unwrap() = Some(decoder.clone());
    decoder.decode(&payloads[0].payload);
    assert_eq!(
        done.recv_timeout(Duration::from_secs(5)).expect("invalidate to return when called from inside the callback"),
        0
    );
    // A keyframe starts it again, as after any invalidate.
    decoder.decode(&payloads[0].payload);
    assert_eq!(done.recv_timeout(Duration::from_secs(5)).expect("a frame after a new keyframe"), 0);
    *slot.lock().unwrap() = None;
    // The last reference may be the one a callback has: let it finish before the test does.
    thread::sleep(Duration::from_millis(100));
}

#[test]
fn decoder_follows_a_change_of_size_and_codec() {
    let small = three_frames();
    let large = three_frames_of(EncoderSettings {
        width: 1280,
        height: 720,
        fps: 60,
        bitrate: 4_000_000,
        codec: VideoCodec::H264,
        chroma444: false,
    });
    let failures = Arc::new(AtomicUsize::new(0));
    let (tx, rx) = mpsc::channel();
    let tx = Mutex::new(tx);
    let counter = failures.clone();
    let decoder = VideoDecoder::new(
        None,
        move |frame: DecodedFrame| {
            let _ = tx.lock().unwrap().send(frame);
        },
        move || {
            counter.fetch_add(1, Ordering::SeqCst);
        },
    );
    for frame in small.iter().chain(&large).chain(&small) {
        decoder.decode(&frame.payload);
    }
    let decoded = collect(&rx, 9, Duration::from_secs(5));
    let sizes: Vec<(usize, usize)> =
        decoded.iter().map(|frame| (frame.pixel_buffer.width(), frame.pixel_buffer.height())).collect();
    let (s, l) = ((640, 360), (1280, 720));
    assert_eq!(sizes, [s, s, s, l, l, l, s, s, s], "every frame, in order, at its stream's size");
    assert_eq!(failures.load(Ordering::SeqCst), 0);
}

#[test]
fn decoder_starts_again_from_a_keyframe_after_invalidate() {
    let payloads = three_frames();
    let failures = Arc::new(AtomicUsize::new(0));
    let (tx, rx) = mpsc::channel();
    let tx = Mutex::new(tx);
    let counter = failures.clone();
    let decoder = Arc::new(VideoDecoder::new(
        Some(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange),
        move |frame: DecodedFrame| {
            let _ = tx.lock().unwrap().send(frame);
        },
        move || {
            counter.fetch_add(1, Ordering::SeqCst);
        },
    ));
    decoder.invalidate(); // nothing to let go of yet
    decoder.decode(&payloads[0].payload);
    decoder.decode(&payloads[1].payload);
    let first = collect(&rx, 2, Duration::from_secs(5));
    assert_eq!(first.len(), 2);
    // The format that was asked for, and the picture's size.
    assert_eq!(first[0].pixel_buffer.pixel_format(), kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange);
    assert_eq!((first[0].pixel_buffer.width(), first[0].pixel_buffer.height()), (640, 360));
    assert_eq!(first.iter().map(|frame| frame.keyframe).collect::<Vec<_>>(), [true, false]);

    // From another thread, and twice.
    let other = decoder.clone();
    thread::spawn(move || {
        other.invalidate();
        other.invalidate();
    })
    .join()
    .expect("invalidate to return");
    // The frame after the ones it had cannot be decoded any more…
    decoder.decode(&payloads[2].payload);
    assert_eq!(failures.load(Ordering::SeqCst), 1);
    // …but a keyframe starts it again.
    decoder.decode(&payloads[0].payload);
    decoder.decode(&payloads[1].payload);
    decoder.decode(&payloads[2].payload);
    let again = collect(&rx, 3, Duration::from_secs(5));
    assert_eq!(again.iter().map(|frame| frame.capture_time_micros).collect::<Vec<_>>(), [0, 1, 2]);
    assert_eq!(failures.load(Ordering::SeqCst), 1);
}
