//! Where RemoteMac says what it is doing. By default nowhere; with `REMOTEMAC_LOG` set, on
//! standard error; and an app may ask for the lines itself with [`set_sink`].

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Debug,
    Info,
    Error,
}

impl Level {
    pub fn name(self) -> &'static str {
        match self {
            Level::Debug => "debug",
            Level::Info => "info",
            Level::Error => "error",
        }
    }
}

type Sink = Box<dyn Fn(Level, &str) + Send + Sync>;

static SINK: OnceLock<Sink> = OnceLock::new();
static MIRROR: OnceLock<AtomicBool> = OnceLock::new();

fn mirror() -> &'static AtomicBool {
    MIRROR.get_or_init(|| AtomicBool::new(std::env::var_os("REMOTEMAC_LOG").is_some()))
}

/// Whether lines are also written to standard error.
pub fn mirrors_to_stderr() -> bool {
    mirror().load(Ordering::Relaxed)
}

pub fn set_mirror_to_stderr(on: bool) {
    mirror().store(on, Ordering::Relaxed);
}

/// Have every line handed to `sink` as well. The first caller wins; later calls change nothing.
pub fn set_sink(sink: impl Fn(Level, &str) + Send + Sync + 'static) {
    let _ = SINK.set(Box::new(sink));
}

/// Whether anybody would read a line of this level: the cost of making one is skipped otherwise.
pub fn enabled(_level: Level) -> bool {
    SINK.get().is_some() || mirrors_to_stderr()
}

pub fn write(level: Level, message: &str) {
    if let Some(sink) = SINK.get() {
        sink(level, message);
    }
    if mirrors_to_stderr() {
        eprintln!("[{}] {message}", level.name());
    }
}

#[macro_export]
macro_rules! info {
    ($($arg:tt)*) => {
        if $crate::log::enabled($crate::log::Level::Info) {
            $crate::log::write($crate::log::Level::Info, &format!($($arg)*));
        }
    };
}

#[macro_export]
macro_rules! error {
    ($($arg:tt)*) => {
        if $crate::log::enabled($crate::log::Level::Error) {
            $crate::log::write($crate::log::Level::Error, &format!($($arg)*));
        }
    };
}

#[macro_export]
macro_rules! debug {
    ($($arg:tt)*) => {
        if $crate::log::enabled($crate::log::Level::Debug) {
            $crate::log::write($crate::log::Level::Debug, &format!($($arg)*));
        }
    };
}
