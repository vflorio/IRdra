//! The log: every line goes to the serial console, as `esp-println` prints it, and into the journal
//! (`irdra_core::journal`), which the controller and `GET /logs` read.
//!
//! The journal is in RTC memory, which keeps its content through every reset but a power-on: after a
//! watchdog reset or a panic, the lines that led to it are still there, flagged `earlier`. Lines
//! logged with the target [`SERIAL_ONLY`] stay out of it.

use core::cell::UnsafeCell;
use core::fmt::{self, Write};

use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;
use esp_println::println;
use irdra_core::journal::{Journal, Level, Line, TEXT_MAX};
use log::{LevelFilter, Log, Metadata, Record};

/// The target of the lines that only the serial console gets, such as the replies the controller is
/// sent anyway: `info!(target: SERIAL_ONLY, …)`.
pub const SERIAL_ONLY: &str = "serial";

struct Persistent(UnsafeCell<Journal>);

// SAFETY: the journal is only reached through `with`, in a critical section, on the one core in use.
unsafe impl Sync for Persistent {}

// SAFETY: a `Journal` is integers and arrays of them, without padding: any bits make one, as
// `irdra_core::journal` requires of itself.
unsafe impl esp_hal::Persistable for Persistent {}

/// The journal, about 6 KiB of the 8 of RTC fast memory.
#[esp_hal::ram(unstable(rtc_fast, persistent))]
static JOURNAL: Persistent = Persistent(UnsafeCell::new(Journal::EMPTY));

/// A line was written.
static LOGGED: Signal<CriticalSectionRawMutex, ()> = Signal::new();

static LOGGER: Logger = Logger;

fn with<R>(f: impl FnOnce(&mut Journal) -> R) -> R {
    critical_section::with(|_| {
        // SAFETY: in a critical section, and none of the closures given here logs: this is the only
        // reference to the journal.
        f(unsafe { &mut *JOURNAL.0.get() })
    })
}

/// Keeps the lines a reset left in the journal, and installs the logger; returns how many lines it
/// kept. Call it first thing at boot.
pub fn init() -> usize {
    let kept = with(Journal::recover);
    // SAFETY: at boot, before anything that logs runs.
    unsafe {
        let _ = log::set_logger_racy(&LOGGER);
        log::set_max_level_racy(max_level());
    }
    kept
}

/// The level `ESP_LOG` gives at build time, as `esp-println` reads it; `info` if it is not a plain
/// level.
fn max_level() -> LevelFilter {
    option_env!("ESP_LOG").and_then(|level| level.trim().parse().ok()).unwrap_or(LevelFilter::Info)
}

/// The oldest line of the journal after line `after`, or the oldest of all.
pub fn after(after: Option<u32>) -> Option<Line> {
    with(|journal| journal.after(after))
}

/// Where to start for a controller that has seen the lines up to `after`: see
/// `irdra_core::journal::Journal::resume`.
pub fn resume(after: Option<u32>) -> Option<u32> {
    with(|journal| journal.resume(after))
}

/// The number of the oldest line kept, and that of the next.
pub fn bounds() -> (u32, u32) {
    with(|journal| (journal.first(), journal.next()))
}

/// Waits for a line to be written.
pub async fn logged() {
    LOGGED.wait().await;
}

struct Logger;

impl Log for Logger {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.level() <= log::max_level()
    }

    fn log(&self, record: &Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        print(record);
        if record.target() != SERIAL_ONLY {
            write(record);
        }
    }

    fn flush(&self) {}
}

/// Prints a line as `esp-println`'s logger does.
fn print(record: &Record<'_>) {
    const RESET: &str = "\u{1b}[0m";
    let color = match record.level() {
        log::Level::Error => "\u{1b}[31m",
        log::Level::Warn => "\u{1b}[33m",
        log::Level::Info => "\u{1b}[32m",
        log::Level::Debug => "\u{1b}[34m",
        log::Level::Trace => "\u{1b}[35m",
    };
    println!("{color}{} - {}{RESET}", record.level(), record.args());
}

fn write(record: &Record<'_>) {
    let mut text = Cut::default();
    let _ = write!(text, "{}", record.args());
    let level = match record.level() {
        log::Level::Error => Level::Error,
        log::Level::Warn => Level::Warn,
        log::Level::Info => Level::Info,
        log::Level::Debug => Level::Debug,
        log::Level::Trace => Level::Trace,
    };
    let ms = esp_hal::time::Instant::now().duration_since_epoch().as_millis();
    with(|journal| journal.write(level, ms, &text.0));
    LOGGED.signal(());
}

/// A text kept to a few bytes over [`TEXT_MAX`]: enough for the journal to see that it is longer,
/// and cut it itself.
#[derive(Default)]
struct Cut(heapless::String<{ TEXT_MAX + 4 }>);

impl Write for Cut {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for c in s.chars() {
            if self.0.push(c).is_err() {
                break;
            }
        }
        Ok(())
    }
}
