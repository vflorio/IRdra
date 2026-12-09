//! IRdra firmware library.
//!
//! Hardware drivers only; everything that needs no chip lives in `irdra-core`.
//! For now it only drives the channel select lines of the CD74HC4067 mux.

#![no_std]

use esp_hal::gpio::{Level, Output};
use irdra_core::Channel;

/// The four select lines S0..S3 of the CD74HC4067.
///
/// The mux EN pin is tied to GND on the board, so the selected output is always connected to SIG.
/// The four lines are not written at the same instant (GPIO32/33 and GPIO13/16 sit in different
/// GPIO banks), so other channels show up for a few nanoseconds while switching: only change
/// channel while SIG is low.
pub struct Mux<'d> {
    select: [Output<'d>; 4],
    current: Channel,
}

impl<'d> Mux<'d> {
    /// Takes the outputs wired to S0, S1, S2, S3, in this order, and selects channel 0.
    pub fn new(s0: Output<'d>, s1: Output<'d>, s2: Output<'d>, s3: Output<'d>) -> Self {
        let mut mux = Self { select: [s0, s1, s2, s3], current: Channel::FIRST };
        mux.select(Channel::FIRST);
        mux
    }

    /// Drives S0..S3 to the binary value of `ch`.
    pub fn select(&mut self, ch: Channel) {
        for (bit, pin) in (0u8..).zip(self.select.iter_mut()) {
            pin.set_level(Level::from(ch.bit(bit)));
        }
        self.current = ch;
    }

    /// Returns the channel selected last.
    pub fn current(&self) -> Channel {
        self.current
    }
}
