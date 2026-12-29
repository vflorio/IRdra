//! The transmitter: RMT channel 0 driving SIG, and the outputs that route SIG to a channel: the
//! mux on the full board, the GPIO matrix on the mini.
//!
//! One frame is one RMT transmission: the frame's marks and spaces are copied into the channel's
//! memory whole (4 blocks, 256 entries, room for the longest frame), the RMT plays them with the
//! carrier generated in hardware, and the silence after the frame is waited out on an embassy
//! timer. SIG idles low, so the outputs are only switched while no LED can light.
//!
//! Only the arbiter task has it, and tells it which key to send: see [`crate::ir::arbiter`].

use core::cell::RefCell;

use embassy_sync::blocking_mutex::Mutex as BlockingMutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_time::{Duration, Instant, Timer};
use esp_hal::Async;
use esp_hal::gpio::Level;
use esp_hal::rmt::{self, ConfigError, PulseCode, Tx, TxChannelConfig, TxChannelCreator};
use irdra_core::Channel;
use irdra_core::ir::capture::{Press, Transmissions};
use irdra_core::ir::signal::{DUTY_DEFAULT_PERCENT, FRAME_MAX, Frame, FrameError, Signal, carrier_cycles};

use crate::ir::Outputs;
use crate::sys::counters;
use crate::sys::watchdog::{self, Task};

/// RMT entries of the longest frame: one per mark and space pair.
pub const PULSES_MAX: usize = FRAME_MAX / 2;

/// RMT memory blocks of the TX channel: 4 × 64 entries hold [`PULSES_MAX`].
const MEMORY_BLOCKS: u8 = 4;

/// The RMT tick, in which every duration of a frame is given.
const TICK_HZ: u32 = 1_000_000;

/// Carrier the channel starts with, until the first key sets its own.
const CARRIER_START_HZ: u32 = 38_000;

/// How late the end of a frame may be before the arbiter is taken for stuck.
const FRAME_ALLOWANCE: Duration = Duration::from_secs(2);

/// Why a key could not be transmitted. Each is a bug, not a bad request: requests are validated
/// before they reach the transmitter.
#[derive(Debug)]
pub enum TxError {
    /// The encoder could not build the key's frames.
    Frame(FrameError),
    /// A duration does not fit an RMT entry.
    Duration,
    Config(ConfigError),
    Rmt(rmt::Error),
}

/// What the transmitter works on, about 3 KiB: in a static, so that it is never in the arbiter's
/// future or on the stack.
pub struct TxMemory {
    /// The signal of the key being sent.
    signal: Signal,
    /// The frame being sent, as RMT entries.
    pulses: [PulseCode; PULSES_MAX],
}

impl TxMemory {
    /// Nothing to send yet, for the static. A constant rather than a function, so that it is never
    /// built on the stack.
    pub const EMPTY: Self = Self { signal: Signal::EMPTY, pulses: [PulseCode::end_marker(); PULSES_MAX] };
}

/// The RMT channel of the transmitter, once configured.
pub type RmtChannel = rmt::Channel<'static, Async, Tx>;

pub struct Transmitter {
    rmt: RmtChannel,
    outputs: Outputs,
    /// The RMT source clock, in which the carrier is counted.
    source_hz: u32,
    divider: u8,
    /// Carrier high and low cycles the channel is configured with.
    carrier: (u16, u16),
    mem: &'static mut TxMemory,
}

// SAFETY: esp-hal's async channels are not `Send` because their interrupt handler stays on the core
// that configured them. The executor of the arbiter runs in an interrupt of that same core, the only
// one in use.
unsafe impl Send for Transmitter {}

/// A key transmitted.
pub struct Sent {
    /// The start of its first mark.
    pub start: Instant,
    /// The end of its last mark.
    pub end: Instant,
    /// The silence its protocol wants after it, which the transmitter does not wait for.
    pub gap_us: u32,
}

impl Transmitter {
    /// Configures `creator`, an RMT channel with the three after it free (their memory blocks are
    /// taken). `wire` gives it its pin, unless `outputs` does; `source_hz` is the RMT clock,
    /// `Rmt::frequency`.
    pub fn new(
        creator: impl TxChannelCreator<'static, Async>,
        wire: impl FnOnce(RmtChannel) -> RmtChannel,
        mut outputs: Outputs,
        source_hz: u32,
        mem: &'static mut TxMemory,
    ) -> Result<Self, ConfigError> {
        let divider = u8::try_from(source_hz / TICK_HZ).map_err(|_| ConfigError::UnreachableTargetFrequency)?;
        let carrier = carrier_cycles(source_hz, CARRIER_START_HZ, DUTY_DEFAULT_PERCENT);
        let rmt = wire(creator.configure_tx(&config(divider, carrier))?);
        // Only now that the channel is configured is its output low.
        outputs.select(Channel::FIRST);
        Ok(Self { rmt, outputs, source_hz, divider, carrier, mem })
    }

    /// Selects `ch`, for the console. SIG is low between keys.
    pub fn select(&mut self, ch: Channel) {
        self.outputs.select(ch);
    }

    /// Where the signal of the next key goes, before [`Self::send`].
    pub fn signal(&mut self) -> &mut Signal {
        &mut self.mem.signal
    }

    /// Sends the key in [`Self::signal`] on `lane`: its intro, then the repeats that fill
    /// `hold_ms`. Returns at the end of the last mark.
    pub async fn send(&mut self, lane: Channel, hold_ms: u32) -> Result<Sent, TxError> {
        let Self { rmt, outputs, source_hz, divider, carrier, mem } = self;
        let TxMemory { signal, pulses } = &mut **mem;
        outputs.select(lane);
        let wanted = signal.carrier_cycles(*source_hz);
        if wanted != *carrier {
            rmt.apply_config(&config(*divider, wanted)).map_err(TxError::Config)?;
            *carrier = wanted;
        }

        let repeats = signal.repeats_for(hold_ms.saturating_mul(1000));
        let mut frame = signal.intro();
        let first = play(rmt, pulses, frame, Instant::MIN).await?;
        counters::frame_sent(lane);
        let mut start = first;
        transmitted(|sent| sent.add(first.as_micros(), marks_end(start, frame).as_micros()));
        if let Some(repeat) = signal.repeat() {
            for _ in 0..repeats {
                start = play(rmt, pulses, repeat, start + length(frame)).await?;
                counters::frame_sent(lane);
                frame = repeat;
                transmitted(|sent| sent.extend(marks_end(start, frame).as_micros()));
            }
        }
        Ok(Sent { start: first, end: marks_end(start, frame), gap_us: frame.gap_us() })
    }
}

/// The last keys transmitted, for the learner's `duringTx`.
static TRANSMISSIONS: BlockingMutex<CriticalSectionRawMutex, RefCell<Transmissions>> =
    BlockingMutex::new(RefCell::new(Transmissions::new()));

/// Whether the board was transmitting during `press`.
pub fn overlaps(press: &Press) -> bool {
    TRANSMISSIONS.lock(|sent| sent.borrow().overlap(press))
}

fn transmitted(record: impl FnOnce(&mut Transmissions)) {
    TRANSMISSIONS.lock(|sent| record(&mut sent.borrow_mut()));
}

fn marks_end(start: Instant, frame: &Frame) -> Instant {
    start + Duration::from_micros(frame.marks_and_spaces_us().into())
}

fn length(frame: &Frame) -> Duration {
    Duration::from_micros(frame.length_us().into())
}

/// Plays one frame, not before `at`; returns when it started.
async fn play(
    rmt: &mut rmt::Channel<'static, Async, Tx>,
    pulses: &mut [PulseCode; PULSES_MAX],
    frame: &Frame,
    at: Instant,
) -> Result<Instant, TxError> {
    let mut n = 0;
    for ((mark, space), entry) in frame.pulse_pairs().zip(pulses.iter_mut()) {
        *entry = PulseCode::try_new(Level::High, mark, Level::Low, space).ok_or(TxError::Duration)?;
        n += 1;
    }
    let wait = at.saturating_duration_since(Instant::now());
    watchdog::check_in(Task::Arbiter, wait + length(frame) + FRAME_ALLOWANCE);
    Timer::at(at).await;
    let start = Instant::now();
    rmt.transmit(&pulses[..n]).await.map_err(TxError::Rmt)?;
    Ok(start)
}

/// 1 µs ticks, SIG low when idle, the carrier on the marks.
fn config(divider: u8, (high, low): (u16, u16)) -> TxChannelConfig {
    TxChannelConfig::default()
        .with_clk_divider(divider)
        .with_idle_output(true)
        .with_idle_output_level(Level::Low)
        .with_carrier_modulation(true)
        .with_carrier_level(Level::High)
        .with_carrier_high(high)
        .with_carrier_low(low)
        .with_memsize(MEMORY_BLOCKS)
}
