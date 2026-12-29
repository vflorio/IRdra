//! The receivers: the TSOP38238's envelope on GPIO36, recorded by RMT channel 4, and the
//! TSMP98000's carrier pulses on GPIO14, counted by PCNT unit 0.
//!
//! The RMT records one burst at a time, at 1 µs, until 15 ms pass without an edge. The receiver
//! task turns the entries into durations, hands them to the learner through one of a few shared
//! buffers, and re-arms the RMT: it never waits for the learner, so a slow learner costs bursts
//! (logged), never a late re-arm. It runs in an interrupt, so no other task delays it either.

use core::cell::RefCell;

use embassy_sync::blocking_mutex::Mutex as BlockingMutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Channel as Queue;
use embassy_time::Instant;
use esp_hal::Async;
use esp_hal::gpio::Level;
use esp_hal::gpio::interconnect::PeripheralInput;
use esp_hal::pcnt::channel::EdgeMode;
use esp_hal::pcnt::unit::Unit;
use esp_hal::rmt::{self, ConfigError, PulseCode, Rx, RxChannelConfig, RxChannelCreator};
use irdra_core::ir::signal::{Durations, FRAME_MAX};

/// RMT entries of the longest burst: 4 blocks of 64. The ESP32 cannot refill while receiving,
/// so a longer burst is an error, and dropped.
pub const PULSES_MAX: usize = FRAME_MAX / 2;

const MEMORY_BLOCKS: u8 = 4;

/// The RMT tick, in which every duration is recorded.
const TICK_HZ: u32 = 1_000_000;

/// Silence that ends a burst, in ticks. Any gap of 6 ms or more splits frames later, so this only
/// decides how many frames a burst holds.
///
/// It must not be a gap some protocol uses: a frame that starts just as the RMT stops is lost. Only
/// Sony's gaps come near, all multiples of 0.6 ms, 15.0 and 15.6 among them, which the TSOP shortens
/// by up to about 0.2 ms: on the bench, 15.1 and 15.2 ms lose nothing, 15.0 and 15.3 ms most of them.
const IDLE_TICKS: u16 = 15_100;

/// Pulses shorter than this are ignored by the RMT, in source clock cycles: 255 is the maximum,
/// about 3.2 µs at 80 MHz.
const FILTER_CYCLES: u8 = 255;

/// PCNT glitch filter, in APB cycles: 1 µs, well under the TSMP98000's pulses.
const PCNT_FILTER_CYCLES: u16 = 80;

/// Bursts handed over and not yet taken by the learner, at most.
pub const BURST_BUFFERS: usize = 4;

/// The buffers bursts are handed over in. A buffer's index goes from [`FREE`] to the receiver,
/// which fills it, to [`FILLED`], to the learner, which reads it and gives the index back.
pub static BURSTS: [BlockingMutex<CriticalSectionRawMutex, RefCell<Durations>>; BURST_BUFFERS] =
    [const { BlockingMutex::new(RefCell::new(Durations::new())) }; BURST_BUFFERS];
pub static FREE: Queue<CriticalSectionRawMutex, u8, BURST_BUFFERS> = Queue::new();
pub static FILLED: Queue<CriticalSectionRawMutex, Filled, BURST_BUFFERS> = Queue::new();

/// A burst waiting in `BURSTS[index]`.
#[derive(Clone, Copy, Debug)]
pub struct Filled {
    pub index: u8,
    /// When its first mark started.
    pub start_us: u64,
    /// Carrier pulses counted by the TSMP98000 during the burst.
    pub carrier_pulses: u32,
}

/// Gives every burst buffer to the receiver; call once, before the tasks start.
pub fn init_buffers() {
    for index in 0..BURST_BUFFERS {
        // The queue holds all of them.
        let _ = FREE.try_send(index as u8);
    }
}

pub struct Receiver {
    rmt: rmt::Channel<'static, Async, Rx>,
    pcnt: Unit<'static, 0>,
    pulses: &'static mut [PulseCode; PULSES_MAX],
}

// SAFETY: as for `Transmitter`: the receiver's executor runs on the core that configured the channel.
unsafe impl Send for Receiver {}

impl Receiver {
    /// Configures `creator`, an RMT channel with the three after it free, on `envelope` (the
    /// TSOP), and `pcnt` to count rising edges of `carrier` (the TSMP98000).
    pub fn new(
        creator: impl RxChannelCreator<'static, Async>,
        envelope: impl PeripheralInput<'static>,
        pcnt: Unit<'static, 0>,
        carrier: impl PeripheralInput<'static>,
        source_hz: u32,
        pulses: &'static mut [PulseCode; PULSES_MAX],
    ) -> Result<Self, ConfigError> {
        let divider = u8::try_from(source_hz / TICK_HZ).map_err(|_| ConfigError::UnreachableTargetFrequency)?;
        let config = RxChannelConfig::default()
            .with_clk_divider(divider)
            .with_idle_threshold(IDLE_TICKS)
            .with_filter_threshold(FILTER_CYCLES)
            .with_memsize(MEMORY_BLOCKS);
        let rmt = creator.configure_rx(&config)?.with_pin(envelope);

        // Within the filter's range: it cannot fail.
        let _ = pcnt.set_filter(Some(PCNT_FILTER_CYCLES));
        pcnt.channel0.set_edge_signal(carrier);
        pcnt.channel0.set_input_mode(EdgeMode::Hold, EdgeMode::Increment);
        pcnt.clear();
        pcnt.resume();
        Ok(Self { rmt, pcnt, pulses })
    }

    /// Receives bursts forever, handing each to the learner.
    pub async fn run(&mut self) -> ! {
        loop {
            let received = self.rmt.receive(&mut self.pulses[..]).await;
            let end = Instant::now();
            // Counted since the last burst ended: only marks carry a carrier.
            let carrier_pulses = u32::from(self.pcnt.value().cast_unsigned());
            self.pcnt.clear();
            match received {
                Ok(n) => hand_over(&self.pulses[..n], end, carrier_pulses).await,
                Err(e) => log::warn!("receiver: burst dropped: {e:?}"),
            }
        }
    }
}

/// Copies the durations of a burst into a free buffer and queues it for the learner.
async fn hand_over(pulses: &[PulseCode], end: Instant, carrier_pulses: u32) {
    let Ok(index) = FREE.try_receive() else {
        log::warn!("receiver: burst dropped, the learner is behind");
        return;
    };
    let length_us = BURSTS[usize::from(index)].lock(|burst| fill(&mut burst.borrow_mut(), pulses));
    // The RMT ended the burst after IDLE_TICKS without an edge, after the last mark.
    let start_us = end.as_micros().saturating_sub(u64::from(IDLE_TICKS) + u64::from(length_us));
    // There is room: the queue holds every buffer.
    FILLED.send(Filled { index, start_us, carrier_pulses }).await;
}

/// The marks and spaces of a burst, from its first mark (the TSOP's output is low during a
/// mark) to its last; returns their total length.
fn fill(durations: &mut Durations, pulses: &[PulseCode]) -> u32 {
    durations.clear();
    let pieces = pulses
        .iter()
        .flat_map(|p| [(p.level1(), p.length1()), (p.level2(), p.length2())])
        .take_while(|&(_, length)| length > 0)
        .skip_while(|&(level, _)| level == Level::High);
    for (_, length) in pieces {
        if durations.push(length).is_err() {
            break;
        }
    }
    if durations.len().is_multiple_of(2) {
        durations.pop();
    }
    durations.iter().map(|&d| u32::from(d)).sum()
}
