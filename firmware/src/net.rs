//! The board's network driver as embassy-net sees it: esp-hal's for Ethernet or esp-radio's for
//! Wi-Fi, with received frames handed over a few at a time (see [`RX_BATCH`]), the outgoing checksums
//! computed by smoltcp, and the stack shown to the watchdog as alive.
//!
//! The checksums matter for Ethernet; over Wi-Fi smoltcp computes and verifies them all anyway.
//! esp-hal hands every checksum to the EMAC (`Checksum::None`: smoltcp neither computes nor
//! verifies them) and asks the EMAC to insert them on transmit. The EMAC can only do that for a
//! frame that fits whole in its TX FIFO: for a longer one it skips the insertion, the frame leaves
//! with a wrong TCP checksum, the client drops it, and every retransmission meets the same fate.
//! On the board, frames of about 500 bytes and more never arrived.
//!
//! With `Checksum::Tx`, smoltcp writes correct checksums into every frame: the EMAC recomputes
//! the same values when the frame fits, and leaves them when it does not. Received frames are
//! still verified by the EMAC alone.
//!
//! Its submodules: the PHY or the Wi-Fi radio, the mDNS responder, and the settings in flash.

pub mod mdns;
#[cfg(not(feature = "wifi"))]
pub mod phy;
pub mod settings;
#[cfg(feature = "wifi")]
pub mod wifi;

use core::future::Future;
use core::pin::pin;
use core::task::Context;

use embassy_net::StaticConfigV4;
use embassy_net_driver::{Capabilities, Checksum, Driver, HardwareAddress, LinkState};
use embassy_time::{Duration, Timer};
use irdra_core::net::Ipv4Config;

use crate::sys::watchdog::{self, Task};

/// The link of the board's network interface: Ethernet's, or Wi-Fi's.
#[cfg(not(feature = "wifi"))]
pub use phy::link_status;
#[cfg(feature = "wifi")]
pub use wifi::link_status;

/// Frames the stack takes before the other tasks run.
///
/// embassy-net handles every frame there is before anything else runs. When many clients reconnect
/// at once, their FINs and their next SYNs would all go through before a single HTTP worker could
/// close its socket and listen again, and the SYNs be refused. On the board, with 20 clients
/// reconnecting back to back, 4 % were refused without a limit; with 2, none.
const RX_BATCH: usize = 2;

/// The stack looks at the link each time it runs: at least this often, even on a silent network.
const CHECK_IN_PERIOD: Duration = Duration::from_secs(1);
/// How late it may be before it is taken for stuck.
const CHECK_IN_ALLOWANCE: Duration = Duration::from_secs(5);

/// A network driver, adapted to the board's needs: see the module.
pub struct BoardDriver<D> {
    driver: D,
    /// Frames received since the other tasks last ran.
    batch: usize,
}

impl<D> BoardDriver<D> {
    pub fn new(driver: D) -> Self {
        Self { driver, batch: 0 }
    }
}

impl<D: Driver> Driver for BoardDriver<D> {
    type RxToken<'a>
        = D::RxToken<'a>
    where
        Self: 'a;
    type TxToken<'a>
        = D::TxToken<'a>
    where
        Self: 'a;

    fn receive(&mut self, cx: &mut Context) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        if self.batch == RX_BATCH {
            // Enough for now: the stack goes on to transmit, and comes back after the others.
            self.batch = 0;
            cx.waker().wake_by_ref();
            return None;
        }
        let received = self.driver.receive(cx);
        self.batch = if received.is_some() { self.batch + 1 } else { 0 };
        received
    }

    fn transmit(&mut self, cx: &mut Context) -> Option<Self::TxToken<'_>> {
        self.driver.transmit(cx)
    }

    fn link_state(&mut self, cx: &mut Context) -> LinkState {
        watchdog::check_in(Task::Network, CHECK_IN_ALLOWANCE);
        // Registers a wake-up for the next one; the timer itself is not kept.
        let _ = pin!(Timer::after(CHECK_IN_PERIOD)).poll(cx);
        self.driver.link_state(cx)
    }

    fn capabilities(&self) -> Capabilities {
        let mut caps = self.driver.capabilities();
        let soft_tx = |checksum| match checksum {
            Checksum::None | Checksum::Tx => Checksum::Tx,
            Checksum::Rx | Checksum::Both => Checksum::Both,
        };
        caps.checksum.ipv4 = soft_tx(caps.checksum.ipv4);
        caps.checksum.tcp = soft_tx(caps.checksum.tcp);
        caps.checksum.udp = soft_tx(caps.checksum.udp);
        caps.checksum.icmpv4 = soft_tx(caps.checksum.icmpv4);
        caps
    }

    fn hardware_address(&self) -> HardwareAddress {
        self.driver.hardware_address()
    }
}

/// The board's IPv4 configuration, as the stack holds it, in the terms of `irdra_core`.
pub fn ipv4_config(cfg: &StaticConfigV4) -> Ipv4Config {
    Ipv4Config { address: cfg.address.address(), prefix_len: cfg.address.prefix_len(), gateway: cfg.gateway }
}
