//! The Ethernet driver as embassy-net sees it: esp-hal's, with the outgoing checksums computed
//! by smoltcp.
//!
//! esp-hal hands every checksum to the EMAC (`Checksum::None`: smoltcp neither computes nor
//! verifies them) and asks the EMAC to insert them on transmit. The EMAC can only do that for a
//! frame that fits whole in its TX FIFO: for a longer one it skips the insertion, the frame leaves
//! with a wrong TCP checksum, the client drops it, and every retransmission meets the same fate.
//! On the board, frames of about 500 bytes and more never arrived.
//!
//! With `Checksum::Tx`, smoltcp writes correct checksums into every frame: the EMAC recomputes
//! the same values when the frame fits, and leaves them when it does not. Received frames are
//! still verified by the EMAC alone.

use core::task::Context;

use embassy_net_driver::{Capabilities, Checksum, Driver, HardwareAddress, LinkState};

/// Wraps a driver whose hardware may skip checksum insertion on transmit.
pub struct SoftTxChecksums<D>(pub D);

impl<D: Driver> Driver for SoftTxChecksums<D> {
    type RxToken<'a>
        = D::RxToken<'a>
    where
        Self: 'a;
    type TxToken<'a>
        = D::TxToken<'a>
    where
        Self: 'a;

    fn receive(&mut self, cx: &mut Context) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        self.0.receive(cx)
    }

    fn transmit(&mut self, cx: &mut Context) -> Option<Self::TxToken<'_>> {
        self.0.transmit(cx)
    }

    fn link_state(&mut self, cx: &mut Context) -> LinkState {
        self.0.link_state(cx)
    }

    fn capabilities(&self) -> Capabilities {
        let mut caps = self.0.capabilities();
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
        self.0.hardware_address()
    }
}
