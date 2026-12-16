//! The LAN8710A PHY of the ESP32-POE-ISO: power sequencing, and link polling paced by a timer.
//!
//! Two things the generic esp-hal driver does not do for this board:
//!
//! - The PHY's nRST is only pulled up, so it leaves reset as soon as GPIO12 powers it, and it must
//!   already have its 50 MHz reference clock by then or it never answers on MDIO. `init` runs
//!   inside `Ethernet::new` after the EMAC has started the clock, so the PHY is powered there.
//! - `GenericPhy::poll_link` wakes its caller at once, which would make the embassy-net runner
//!   read MDIO in a busy loop. Here the PHY is read at most every [`LINK_POLL_PERIOD`], and the
//!   runner is woken by a timer for the next read.

use core::cell::Cell;
use core::future::Future;
use core::pin::pin;
use core::task::Context;

use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_time::{Duration, Instant, Timer};
use esp_hal::delay::Delay;
use esp_hal::ethernet::mac::{self, LinkState};
use esp_hal::ethernet::phy::generic::GenericPhy;
use esp_hal::ethernet::phy::{MdioBus, Phy, PhyError};
use esp_hal::gpio::Output;
use irdra_core::net::{Duplex, LinkStatus, Speed, link_change};
use log::{info, warn};

use crate::counters::LINK_DROPS;
use crate::watchdog::{self, Task};

/// How often the link is read from the PHY: a cable unplug is noticed within this time.
pub const LINK_POLL_PERIOD: Duration = Duration::from_millis(250);

/// How late the network stack may be for its next reading before it is taken for stuck.
const POLL_ALLOWANCE: Duration = Duration::from_secs(5);

/// The link as last read from the PHY, for `/status`.
static LINK: Mutex<CriticalSectionRawMutex, Cell<LinkStatus>> = Mutex::new(Cell::new(LinkStatus::Down));

/// The link as last read from the PHY.
pub fn link_status() -> LinkStatus {
    LINK.lock(Cell::get)
}

/// The board's PHY, powered through `power` (GPIO12).
pub struct BoardPhy {
    inner: GenericPhy,
    power: Output<'static>,
    last: LinkState,
    next_poll: Instant,
}

impl BoardPhy {
    /// `power` must start low: the PHY is powered only by `init`.
    pub fn new(power: Output<'static>) -> Self {
        let down = LinkState { up: false, speed: mac::Speed::_100M, duplex: mac::Duplex::Full };
        Self { inner: GenericPhy::new_auto(), power, last: down, next_poll: Instant::MIN }
    }

    /// Records a reading of the PHY, logging the link when it changes.
    fn observe(&mut self, state: LinkState) {
        self.last = state;
        let current = to_domain(state);
        match LINK.lock(|link| link_change(link.replace(current), current)) {
            Some(LinkStatus::Down) => {
                LINK_DROPS.add_one();
                warn!("link down");
            }
            Some(up) => info!("link {up}"),
            None => {}
        }
    }
}

impl Phy for BoardPhy {
    fn init<M: MdioBus>(&mut self, mdio: &mut M) -> Result<(), PhyError> {
        let delay = Delay::new();
        self.power.set_low();
        delay.delay_millis(20);
        self.power.set_high();
        delay.delay_millis(50);
        self.inner.init(mdio).inspect(|()| info!("PHY ready at MDIO address {}", self.inner.address()))
    }

    fn poll_link<M: MdioBus>(&mut self, mdio: &mut M, cx: Option<&mut Context<'_>>) -> LinkState {
        let now = Instant::now();
        watchdog::check_in(Task::Network, POLL_ALLOWANCE);
        if now >= self.next_poll {
            self.next_poll = now + LINK_POLL_PERIOD;
            // No context: the generic driver would wake the caller immediately.
            let state = self.inner.poll_link(mdio, None);
            self.observe(state);
        }
        if let Some(cx) = cx {
            // Registers a wake-up for the next reading; the timer itself is not kept.
            let _ = pin!(Timer::at(self.next_poll)).poll(cx);
        }
        self.last
    }

    fn address(&self) -> u8 {
        self.inner.address()
    }
}

fn to_domain(state: LinkState) -> LinkStatus {
    if !state.up {
        return LinkStatus::Down;
    }
    let speed = match state.speed {
        mac::Speed::_10M => Speed::Mbps10,
        _ => Speed::Mbps100,
    };
    let duplex = match state.duplex {
        mac::Duplex::Half => Duplex::Half,
        _ => Duplex::Full,
    };
    LinkStatus::Up { speed, duplex }
}
