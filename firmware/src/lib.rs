//! IRdra firmware library.
//!
//! For now it only drives the channel select lines of the CD74HC4067 mux.

#![no_std]

use core::fmt;

use esp_hal::gpio::{Level, Output};

/// One of the 16 mux outputs, C0..C15.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Channel(u8);

impl Channel {
    pub const COUNT: u8 = 16;

    /// Returns the channel number, 0..=15.
    pub fn number(self) -> u8 {
        self.0
    }

    /// Returns the level of select line `bit` (0 = S0 .. 3 = S3) for this channel.
    pub fn bit(self, bit: u8) -> bool {
        (self.0 >> bit) & 1 == 1
    }
}

impl TryFrom<u8> for Channel {
    type Error = InvalidChannel;

    fn try_from(n: u8) -> Result<Self, Self::Error> {
        if n < Self::COUNT { Ok(Self(n)) } else { Err(InvalidChannel(n)) }
    }
}

impl fmt::Display for Channel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "CH{} (S3..S0 = {}{}{}{})", self.0, self.bit(3) as u8, self.bit(2) as u8, self.bit(1) as u8, self.bit(0) as u8)
    }
}

/// A channel number outside 0..=15.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidChannel(pub u8);

impl fmt::Display for InvalidChannel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "channel {} out of range 0..={}", self.0, Channel::COUNT - 1)
    }
}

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
        let mut mux = Self { select: [s0, s1, s2, s3], current: Channel(0) };
        mux.select(Channel(0));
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
