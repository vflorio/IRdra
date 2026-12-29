//! Infrared: the transmitter and the outputs that route it to a channel, the receivers, the learner
//! that turns what they see into key presses, and the arbiter that owns the transmitter.

pub mod arbiter;
#[cfg(feature = "mini")]
pub mod direct;
pub mod learn;
#[cfg(not(feature = "mini"))]
pub mod mux;
pub mod rx;
pub mod tx;

/// What routes the transmitter to a channel.
#[cfg(feature = "mini")]
pub type Outputs = direct::Direct;
#[cfg(not(feature = "mini"))]
pub type Outputs = mux::Mux<'static>;
