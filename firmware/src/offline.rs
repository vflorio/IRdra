//! The network of the mini until it has Wi-Fi: a driver whose link never comes up.
//!
//! It keeps the network stack, the HTTP server and all that depends on them the same on both
//! boards; the Wi-Fi driver takes its place.

use core::task::Context;

use embassy_net_driver::{Capabilities, Driver, HardwareAddress, LinkState, RxToken, TxToken};
use irdra_core::net::LinkStatus;

/// The link, for `/status`.
pub fn link_status() -> LinkStatus {
    LinkStatus::Down
}

pub struct Offline {
    mac: [u8; 6],
}

impl Offline {
    pub fn new(mac: [u8; 6]) -> Self {
        Self { mac }
    }
}

/// The token of a frame that never comes.
pub enum Never {}

impl RxToken for Never {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, _: F) -> R {
        match self {}
    }
}

impl TxToken for Never {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, _: usize, _: F) -> R {
        match self {}
    }
}

impl Driver for Offline {
    type RxToken<'a> = Never;
    type TxToken<'a> = Never;

    fn receive(&mut self, _: &mut Context) -> Option<(Never, Never)> {
        None
    }

    fn transmit(&mut self, _: &mut Context) -> Option<Never> {
        None
    }

    fn link_state(&mut self, _: &mut Context) -> LinkState {
        LinkState::Down
    }

    fn capabilities(&self) -> Capabilities {
        let mut caps = Capabilities::default();
        caps.max_transmission_unit = 1514;
        caps
    }

    fn hardware_address(&self) -> HardwareAddress {
        HardwareAddress::Ethernet(self.mac)
    }
}
