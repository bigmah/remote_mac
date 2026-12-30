//! Where RemoteMac says what it is doing. By default nowhere; with `REMOTEMAC_LOG` set, on
//! standard error; and an app may ask for the lines itself with [`set_sink`], or have them kept
//! in a file ([`keep_in`]), which is what a viewer can ask its host for.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};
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
    SINK.get().is_some() || mirrors_to_stderr() || kept().is_some()
}

pub fn write(level: Level, message: &str) {
    if let Some(sink) = SINK.get() {
        sink(level, message);
    }
    if level != Level::Debug
        && let Some(file) = kept()
    {
        file.lock().unwrap_or_else(PoisonError::into_inner).write(level, message, SystemTime::now());
    }
    if mirrors_to_stderr() {
        eprintln!("[{}] {message}", level.name());
    }
}

/// The most a kept file grows to. Then it becomes the one before (`.old`), and a new one is begun:
/// the two are all there ever is.
const MOST_KEPT: u64 = 256 * 1024;

static KEPT: OnceLock<Mutex<Kept>> = OnceLock::new();

fn kept() -> Option<&'static Mutex<Kept>> {
    KEPT.get()
}

/// Have what is said (all but the debugging) kept in the file at `path`, with when it was said, a
/// line each. It is the user's alone to read, and never more than a little: see [`tail`]. The
/// first caller wins, as with [`set_sink`].
pub fn keep_in(path: &Path) -> io::Result<()> {
    let file = Kept::open(path, MOST_KEPT)?;
    let _ = KEPT.set(Mutex::new(file));
    Ok(())
}

/// The last lines that were kept, whole ones, up to `most` bytes of them. `None` if none are kept.
pub fn tail(most: usize) -> Option<String> {
    kept().map(|file| file.lock().unwrap_or_else(PoisonError::into_inner).tail(most))
}

struct Kept {
    path: PathBuf,
    file: File,
    size: u64,
    most: u64,
}

impl Kept {
    fn open(path: &Path, most: u64) -> io::Result<Kept> {
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let file = options.open(path)?;
        let size = file.metadata()?.len();
        Ok(Kept { path: path.to_path_buf(), file, size, most })
    }

    fn old(&self) -> PathBuf {
        let mut name = self.path.clone().into_os_string();
        name.push(".old");
        name.into()
    }

    /// (Nothing is said of a line that can't be written: there is nowhere to say it.)
    fn write(&mut self, level: Level, message: &str, at: SystemTime) {
        if self.size >= self.most
            && std::fs::rename(&self.path, self.old()).is_ok()
            && let Ok(fresh) = Kept::open(&self.path, self.most)
        {
            *self = fresh;
        }
        let line = format!("{} {} {}\n", stamp(at), level.name(), message.replace(['\n', '\r'], " "));
        if self.file.write_all(line.as_bytes()).is_ok() {
            self.size += line.len() as u64;
        }
    }

    fn tail(&self, most: usize) -> String {
        let mut text = end_of(&self.old(), most);
        text.extend(end_of(&self.path, most));
        let from = text.len().saturating_sub(most);
        // From the start of a line: the one cut into is left out.
        let from = match from {
            0 => 0,
            from if text[from - 1] == b'\n' => from,
            from => text[from..].iter().position(|&byte| byte == b'\n').map_or(text.len(), |end| from + end + 1),
        };
        String::from_utf8_lossy(&text[from..]).into_owned()
    }
}

/// The last bytes of a file, one more than `most` of them if it has them. Nothing if it can't be read.
fn end_of(path: &Path, most: usize) -> Vec<u8> {
    let read = || -> io::Result<Vec<u8>> {
        let mut file = File::open(path)?;
        let size = file.metadata()?.len();
        file.seek(SeekFrom::Start(size.saturating_sub(most as u64 + 1)))?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Ok(bytes)
    };
    read().unwrap_or_default()
}

/// A time as `2026-12-24 18:03:07Z`.
fn stamp(at: SystemTime) -> String {
    let seconds = at.duration_since(UNIX_EPOCH).map_or(0, |since| since.as_secs());
    let (days, second) = ((seconds / 86_400) as i64, seconds % 86_400);
    // The civil date of a count of days, years beginning in March so that a leap day is the last.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era = (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted + 2) / 5 + 1;
    let month = if shifted < 10 { shifted + 3 } else { shifted - 9 };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}Z", second / 3600, second / 60 % 60, second % 60)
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn times_are_written_as_dates() {
        for (seconds, text) in [
            (0, "1970-01-01 00:00:00Z"),
            (951_782_399, "2000-02-28 23:59:59Z"),
            (951_782_400, "2000-02-29 00:00:00Z"),
            (1_798_761_599, "2026-12-31 23:59:59Z"),
            (1_798_761_600, "2027-01-01 00:00:00Z"),
        ] {
            assert_eq!(stamp(UNIX_EPOCH + Duration::from_secs(seconds)), text);
        }
    }

    #[test]
    fn a_kept_file_stays_small_and_its_end_is_whole_lines() {
        let path = std::env::temp_dir().join(format!("remotemac-log-{}", std::process::id()));
        let mut kept = Kept::open(&path, 200).unwrap();
        assert_eq!(kept.tail(1000), "");
        for number in 0..40 {
            kept.write(Level::Info, &format!("line {number}\nof one"), UNIX_EPOCH);
        }
        let line = "1970-01-01 00:00:00Z info line 39 of one\n";
        assert_eq!(kept.tail(line.len()), line);
        // Room for a little less than two: only the whole one.
        assert_eq!(kept.tail(line.len() * 2 - 1), line);
        // The end runs on from the file before into this one, and is all there is.
        let all = kept.tail(10_000);
        assert!(all.lines().count() > 5 && all.lines().all(|line| line.starts_with("1970-01-01 00:00:00Z info line ")), "{all}");
        assert!(all.len() < 200 * 2 + 2 * line.len());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        // Opened again, it goes on where it was.
        let again = Kept::open(&path, 200).unwrap();
        assert_eq!(again.tail(line.len()), line);
        std::fs::remove_file(again.old()).unwrap();
        std::fs::remove_file(&path).unwrap();
    }
}
