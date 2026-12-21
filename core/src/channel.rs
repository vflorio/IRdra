//! The IR outputs of the board.

use core::fmt;

use crate::board;

/// One of the board's IR outputs: on the full board, one of the 16 of the mux.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Channel(u8);

impl Channel {
    pub const COUNT: u8 = board::CHANNELS;

    /// Channel 0, the one selected first.
    pub const FIRST: Self = Self(0);

    /// Returns the channel number, from 0.
    pub fn number(self) -> u8 {
        self.0
    }

    /// Returns the level of the mux's select line `bit` (0 = S0 .. 3 = S3) for this channel.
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
        if cfg!(feature = "mini") {
            // No mux, no select lines.
            return write!(f, "CH{}", self.0);
        }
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

/// A channel number the board does not have.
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
    fn accepts_the_channels_of_the_board() {
        for n in 0..Channel::COUNT {
            assert_eq!(Channel::try_from(n).map(Channel::number), Ok(n));
        }
    }

    #[test]
    fn refuses_the_others() {
        for n in [Channel::COUNT, Channel::COUNT + 1, 255] {
            assert_eq!(Channel::try_from(n), Err(InvalidChannel(n)));
        }
    }

    #[test]
    fn select_bits_are_the_binary_value() {
        let ch = Channel::try_from(0b0110).unwrap();
        assert_eq!([ch.bit(0), ch.bit(1), ch.bit(2), ch.bit(3)], [false, true, true, false]);
    }

    #[test]
    fn display() {
        let (ch5, last) = if cfg!(feature = "mini") { ("CH5", 7) } else { ("CH5 (S3..S0 = 0101)", 15) };
        assert_eq!(Channel::try_from(5).unwrap().to_string(), ch5);
        assert_eq!(InvalidChannel(16).to_string(), format!("channel 16 out of range 0..={last}"));
    }
}
