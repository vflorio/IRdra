//! IRdra core: everything that needs no hardware, tested on the host with `cargo test`.

#![cfg_attr(not(test), no_std)]

use core::fmt;

/// One of the 16 mux outputs, C0..C15.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Channel(u8);

impl Channel {
    pub const COUNT: u8 = 16;

    /// Channel 0, the one the mux selects first.
    pub const FIRST: Self = Self(0);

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
        write!(
            f,
            "CH{} (S3..S0 = {}{}{}{})",
            self.0,
            self.bit(3) as u8,
            self.bit(2) as u8,
            self.bit(1) as u8,
            self.bit(0) as u8
        )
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_0_to_15() {
        for n in 0..Channel::COUNT {
            assert_eq!(Channel::try_from(n).map(Channel::number), Ok(n));
        }
    }

    #[test]
    fn refuses_16_and_up() {
        for n in [16, 17, 255] {
            assert_eq!(Channel::try_from(n), Err(InvalidChannel(n)));
        }
    }

    #[test]
    fn select_bits_are_the_binary_value() {
        let ch = Channel::try_from(0b1010).unwrap();
        assert_eq!([ch.bit(0), ch.bit(1), ch.bit(2), ch.bit(3)], [false, true, false, true]);
    }

    #[test]
    fn display() {
        assert_eq!(Channel::try_from(5).unwrap().to_string(), "CH5 (S3..S0 = 0101)");
        assert_eq!(InvalidChannel(16).to_string(), "channel 16 out of range 0..=15");
    }
}
