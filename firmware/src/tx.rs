//! The transmitter: RMT channel 0 driving SIG (GPIO4), and the mux that routes SIG to a channel.
//!
//! One frame is one RMT transmission: the frame's marks and spaces are copied into the channel's
//! memory whole (4 blocks, 256 entries, room for the longest frame), the RMT plays them with the
//! carrier generated in hardware, and the silence after the frame is waited out on an embassy
//! timer. SIG idles low, so the mux is only switched while no LED can light.
//!
//! Until the scheduler of phase 6, a job is sent by whoever holds the transmitter's lock: the
//! console waits for it, the HTTP workers answer `503` when it is taken.

use core::cell::Cell;

use embassy_sync::blocking_mutex::Mutex as BlockingMutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::mutex::Mutex;
use embassy_time::{Duration, Instant, Timer};
use esp_hal::Async;
use esp_hal::gpio::Level;
use esp_hal::gpio::interconnect::PeripheralOutput;
use esp_hal::rmt::{self, ConfigError, PulseCode, Tx, TxChannelConfig, TxChannelCreator};
use irdra_core::key::{Key, RawPool, Source};
use irdra_core::sched::{Keys, LANES, Outcome};
use irdra_core::send::{Id, SendError, SendJob, parse_send};
use irdra_core::signal::{DUTY_DEFAULT_PERCENT, FRAME_MAX, Frame, FrameError, Signal, carrier_cycles};
use irdra_core::{Channel, Code, Toggle};

use crate::Mux;

/// RMT entries of the longest frame: one per mark and space pair.
pub const PULSES_MAX: usize = FRAME_MAX / 2;

/// RMT memory blocks of the TX channel: 4 × 64 entries hold [`PULSES_MAX`].
const MEMORY_BLOCKS: u8 = 4;

/// The RMT tick, in which every duration of a frame is given.
const TICK_HZ: u32 = 1_000_000;

/// Carrier the channel starts with, until the first key sets its own.
const CARRIER_START_HZ: u32 = 38_000;

pub type RawPoolLock = Mutex<CriticalSectionRawMutex, RawPool>;
pub type TxLock = Mutex<CriticalSectionRawMutex, Transmitter>;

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

/// What the transmitter works on, about 3.5 KiB: in a static, so that it is never in the futures
/// or on the stack of the tasks that send.
pub struct TxMemory {
    /// The job being sent, its keys taken out one by one.
    job: Option<SendJob>,
    /// The signal of the key being sent.
    signal: Option<Signal>,
    /// The frame being sent, as RMT entries.
    pulses: [PulseCode; PULSES_MAX],
}

impl TxMemory {
    pub const fn new() -> Self {
        Self { job: None, signal: None, pulses: [PulseCode::end_marker(); PULSES_MAX] }
    }
}

impl Default for TxMemory {
    fn default() -> Self {
        Self::new()
    }
}

pub struct Transmitter {
    rmt: rmt::Channel<'static, Async, Tx>,
    mux: Mux<'static>,
    /// The RMT source clock, in which the carrier is counted.
    source_hz: u32,
    divider: u8,
    /// Carrier high and low cycles the channel is configured with.
    carrier: (u16, u16),
    mem: &'static mut TxMemory,
    /// The toggle of the next key, per channel (RC5, RC6).
    toggles: [Toggle; LANES],
    /// The end of the last frame's gap: no frame starts before it.
    free_at: Instant,
}

impl Transmitter {
    /// Configures `creator`, an RMT channel with the three after it free (their memory blocks are
    /// taken), on `pin`. `source_hz` is the RMT clock, `Rmt::frequency`.
    pub fn new(
        creator: impl TxChannelCreator<'static, Async>,
        pin: impl PeripheralOutput<'static>,
        mux: Mux<'static>,
        source_hz: u32,
        mem: &'static mut TxMemory,
    ) -> Result<Self, ConfigError> {
        let divider = u8::try_from(source_hz / TICK_HZ).map_err(|_| ConfigError::UnreachableTargetFrequency)?;
        let carrier = carrier_cycles(source_hz, CARRIER_START_HZ, DUTY_DEFAULT_PERCENT);
        let rmt = creator.configure_tx(&config(divider, carrier))?.with_pin(pin);
        let toggles = [Toggle::default(); LANES];
        Ok(Self { rmt, mux, source_hz, divider, carrier, mem, toggles, free_at: Instant::MIN })
    }

    /// Selects `ch` on the mux, for the console. SIG is low whenever the lock is free.
    pub fn select(&mut self, ch: Channel) {
        self.mux.select(ch);
    }

    pub fn selected(&self) -> Channel {
        self.mux.current()
    }

    /// Parses a send request straight into the transmitter's job, its raw frames into `pool`;
    /// returns the request's `id`. [`Self::run_job`] must follow, under the same lock, to send the
    /// job and give its frames back.
    ///
    /// The job (about 450 bytes) never sits in the futures or the frames of the tasks that send.
    pub fn accept(&mut self, body: &[u8], pool: &mut RawPool) -> Result<Option<Id>, SendError> {
        let job = self.mem.job.insert(parse_send(body, pool)?);
        Ok(job.id.clone())
    }

    /// A job of one key, for the console. [`Self::run_job`] must follow.
    pub fn accept_key(&mut self, code: Code, hold_ms: u32) {
        let mut keys = Keys::new();
        // One key always fits.
        let _ = keys.push_back(Key { source: Source::Code(code), hold_ms });
        self.mem.job = Some(SendJob { id: None, keys, key_delay_ms: 0 });
    }

    /// Sends the keys of the accepted job on `lane` in order, `keyDelayMs` apart, releasing each
    /// key's raw frames into `pool` once it has been sent. On an error, the remaining keys are
    /// released unsent.
    pub async fn run_job(&mut self, lane: Channel, pool: &RawPoolLock) -> Result<Outcome, TxError> {
        let submitted = Instant::now();
        let delay = Duration::from_millis(self.mem.job.as_ref().map_or(0, |job| job.key_delay_ms).into());
        let mut first: Option<Instant> = None;
        let mut last_mark_end = submitted;
        while let Some(key) = self.mem.job.as_mut().and_then(|job| job.keys.pop_front()) {
            let sent = self.send_key(lane, &key, pool).await;
            let mut pool = pool.lock().await;
            key.release(&mut pool);
            let (start, end) = match sent {
                Ok(times) => times,
                Err(e) => {
                    self.mem.job.take().into_iter().for_each(|job| job.release(&mut pool));
                    return Err(e);
                }
            };
            first.get_or_insert(start);
            last_mark_end = end;
            if self.mem.job.as_ref().is_some_and(|job| !job.keys.is_empty()) {
                self.free_at += delay;
            }
        }
        self.mem.job = None;
        let first = first.unwrap_or(submitted);
        Ok(Outcome::Sent { wait_us: (first - submitted).as_micros(), duration_us: (last_mark_end - first).as_micros() })
    }

    /// Sends one key, intro and repeats; returns the start of its first frame and the end of its
    /// last mark.
    async fn send_key(&mut self, lane: Channel, key: &Key, pool: &RawPoolLock) -> Result<(Instant, Instant), TxError> {
        let toggle = self.toggles[usize::from(lane.number())];
        load(&mut self.mem.signal, key, toggle, &*pool.lock().await).map_err(TxError::Frame)?;
        self.toggles[usize::from(lane.number())] = toggle.flipped();

        let Self { rmt, mux, source_hz, divider, carrier, mem, free_at, .. } = self;
        let TxMemory { signal, pulses, .. } = &mut **mem;
        let signal = signal.as_ref().ok_or(TxError::Frame(FrameError::NoMark))?;
        // The previous key may still be in its gap: its channel's LED is already dark, but the
        // receiver it was for must see the whole gap before anything else from the board.
        Timer::at(*free_at).await;
        mux.select(lane);
        let wanted = signal.carrier_cycles(*source_hz);
        if wanted != *carrier {
            rmt.apply_config(&config(*divider, wanted)).map_err(TxError::Config)?;
            *carrier = wanted;
        }

        let repeats = signal.repeats_for(key.hold_ms.saturating_mul(1000));
        let first = play(rmt, pulses, signal.intro(), free_at).await?;
        let mut end = marks_end(first, signal.intro());
        transmitted(first, end);
        if let Some(repeat) = signal.repeat() {
            for _ in 0..repeats {
                end = marks_end(play(rmt, pulses, repeat, free_at).await?, repeat);
                transmitted(first, end);
            }
        }
        Ok((first, end))
    }
}

/// The last key transmitted, from the start of its first frame to the end of its last mark
/// played so far, in microseconds since boot: a capture overlapping it may be the board's own.
static TRANSMITTED: BlockingMutex<CriticalSectionRawMutex, Cell<(u64, u64)>> = BlockingMutex::new(Cell::new((0, 0)));

/// The time span of the last key transmitted, for the learner's `duringTx`.
pub fn last_transmission() -> (u64, u64) {
    TRANSMITTED.lock(Cell::get)
}

fn transmitted(from: Instant, until: Instant) {
    TRANSMITTED.lock(|t| t.set((from.as_micros(), until.as_micros())));
}

fn marks_end(start: Instant, frame: &Frame) -> Instant {
    start + Duration::from_micros(frame.marks_and_spaces_us().into())
}

/// Builds the key's signal in the static slot.
#[inline(never)]
fn load(slot: &mut Option<Signal>, key: &Key, toggle: Toggle, pool: &RawPool) -> Result<(), FrameError> {
    *slot = Some(key.signal(toggle, pool)?);
    Ok(())
}

/// Plays one frame once the previous one's gap is over; returns when it started, and moves
/// `free_at` to the end of its own gap.
async fn play(
    rmt: &mut rmt::Channel<'static, Async, Tx>,
    pulses: &mut [PulseCode; PULSES_MAX],
    frame: &Frame,
    free_at: &mut Instant,
) -> Result<Instant, TxError> {
    let mut n = 0;
    for ((mark, space), entry) in frame.pulse_pairs().zip(pulses.iter_mut()) {
        *entry = PulseCode::try_new(Level::High, mark, Level::Low, space).ok_or(TxError::Duration)?;
        n += 1;
    }
    Timer::at(*free_at).await;
    let start = Instant::now();
    rmt.transmit(&pulses[..n]).await.map_err(TxError::Rmt)?;
    *free_at = start + Duration::from_micros(frame.length_us().into());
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
