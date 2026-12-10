//! What the other modules share: a pixel buffer that can cross threads, the main thread, and a
//! thread that does things one after another.

use std::sync::mpsc;

use dispatch2::DispatchQueue;
use objc2_core_foundation::{CFDictionary, CFRetained, CFString, CFType};
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferCreate, CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow, CVPixelBufferGetHeight, CVPixelBufferGetPixelFormatType,
    CVPixelBufferGetWidth, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress, kCVPixelBufferIOSurfacePropertiesKey,
};

/// `kCVPixelFormatType_32BGRA`.
pub const PIXEL_FORMAT_BGRA: u32 = u32::from_be_bytes(*b"BGRA");
/// `kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange`.
pub const PIXEL_FORMAT_420V: u32 = u32::from_be_bytes(*b"420v");

/// A rectangle in points. Which way up, and relative to what, is for whoever uses it to say.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Rect {
    pub const fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self { x, y, width, height }
    }

    pub fn is_empty(&self) -> bool {
        self.width <= 0.0 || self.height <= 0.0
    }
}

/// A picture: a retained `CVPixelBuffer`, usually backed by an IOSurface, so that handing it on
/// copies nothing.
#[derive(Clone)]
pub struct PixelBuffer(CFRetained<CVPixelBuffer>);

// SAFETY: a CVPixelBuffer is reference counted atomically and may be used from any thread; what
// is done with its contents here (encoding, decoding, display) only ever reads them.
unsafe impl Send for PixelBuffer {}
unsafe impl Sync for PixelBuffer {}

impl PixelBuffer {
    pub fn new(buffer: CFRetained<CVPixelBuffer>) -> Self {
        Self(buffer)
    }

    /// A new picture of this size in 32-bit BGRA, backed by an IOSurface (so that it can be
    /// encoded and shown without being copied). What is in it is for [`fill`](Self::fill) to say.
    pub fn bgra(width: usize, height: usize) -> Option<Self> {
        let surface = CFDictionary::<CFString, CFType>::empty();
        // SAFETY: the key is a CFString constant and the value a CFDictionary, which is what
        // this attribute takes.
        let attributes = CFDictionary::<CFString, CFType>::from_slices(&[unsafe { kCVPixelBufferIOSurfacePropertiesKey }], &[surface.as_ref()]);
        let mut out: *mut CVPixelBuffer = std::ptr::null_mut();
        // SAFETY: the attributes are of the types the keys take, and `out` is a valid place for
        // the result.
        let status = unsafe { CVPixelBufferCreate(None, width, height, PIXEL_FORMAT_BGRA, Some(attributes.as_opaque()), std::ptr::NonNull::from(&mut out)) };
        let buffer = std::ptr::NonNull::new(out)?;
        if status != 0 {
            return None;
        }
        // SAFETY: created just now, with a retain count of one that is ours.
        Some(Self(unsafe { CFRetained::from_raw(buffer) }))
    }

    /// Write a BGRA picture's pixels: `draw` is given the bytes (rows of `bytes_per_row`, which
    /// may be more than four times the width) and `bytes_per_row`. Only for a buffer that
    /// nothing else is using yet.
    pub fn fill(&self, draw: impl FnOnce(&mut [u8], usize)) {
        // SAFETY: the buffer is locked for writing for as long as the slice is used, and the
        // slice covers exactly the rows the buffer says it has.
        unsafe {
            if CVPixelBufferLockBaseAddress(&self.0, CVPixelBufferLockFlags(0)) != 0 {
                return;
            }
            let base = CVPixelBufferGetBaseAddress(&self.0).cast::<u8>();
            let bytes_per_row = CVPixelBufferGetBytesPerRow(&self.0);
            if !base.is_null() {
                draw(std::slice::from_raw_parts_mut(base, bytes_per_row * self.height()), bytes_per_row);
            }
            CVPixelBufferUnlockBaseAddress(&self.0, CVPixelBufferLockFlags(0));
        }
    }

    /// Retain a buffer that someone else owns (a callback's argument).
    pub fn retain(buffer: &CVPixelBuffer) -> Self {
        // SAFETY: `buffer` is a valid, live CVPixelBuffer.
        Self(unsafe { CFRetained::retain(std::ptr::NonNull::from(buffer)) })
    }

    pub fn width(&self) -> usize {
        CVPixelBufferGetWidth(&self.0)
    }

    pub fn height(&self) -> usize {
        CVPixelBufferGetHeight(&self.0)
    }

    /// The FourCC of its pixel format (`kCVPixelFormatType_…`).
    pub fn pixel_format(&self) -> u32 {
        CVPixelBufferGetPixelFormatType(&self.0)
    }

    pub fn as_cv(&self) -> &CVPixelBuffer {
        &self.0
    }

    pub fn into_inner(self) -> CFRetained<CVPixelBuffer> {
        self.0
    }
}

impl std::fmt::Debug for PixelBuffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "PixelBuffer({}x{})", self.width(), self.height())
    }
}

pub fn is_main_thread() -> bool {
    // SAFETY: no arguments, no failure.
    unsafe { libc::pthread_main_np() != 0 }
}

/// Run `work` on the main thread, some time soon. (The process must be running a main run loop
/// or dispatch main queue: an app does.)
pub fn on_main(work: impl FnOnce() + Send + 'static) {
    DispatchQueue::main().exec_async(work);
}

/// Run `work` on the main thread and wait for what it returns. At once, if this is the main thread.
pub fn on_main_sync<R: Send + 'static>(work: impl FnOnce() -> R + Send + 'static) -> R {
    if is_main_thread() {
        return work();
    }
    let (tx, rx) = mpsc::sync_channel(1);
    DispatchQueue::main().exec_async(move || {
        let _ = tx.send(work());
    });
    rx.recv().expect("the main thread to run what it was given")
}

type Job = Box<dyn FnOnce() + Send>;

/// A thread that does what it is given, one thing after another, in the order given: what a
/// serial dispatch queue is for.
pub struct Worker {
    tx: mpsc::Sender<Job>,
}

impl Worker {
    pub fn new(name: &str) -> Self {
        let (tx, rx) = mpsc::channel::<Job>();
        std::thread::Builder::new()
            .name(name.to_string())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    job();
                }
            })
            .expect("a worker thread");
        Self { tx }
    }

    /// Do `work` after everything given before it. Returns at once.
    pub fn run(&self, work: impl FnOnce() + Send + 'static) {
        let _ = self.tx.send(Box::new(work));
    }

    /// Do `work` after everything given before it, and wait for what it returns.
    /// (Not from the worker's own thread: it would wait for itself.)
    pub fn run_sync<R: Send + 'static>(&self, work: impl FnOnce() -> R + Send + 'static) -> R {
        let (tx, rx) = mpsc::sync_channel(1);
        self.run(move || {
            let _ = tx.send(work());
        });
        rx.recv().expect("the worker to run what it was given")
    }
}
