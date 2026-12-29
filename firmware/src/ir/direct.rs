//! The outputs of the mini: one GPIO per channel, wired straight to the inputs of the ULN2803A.

use esp_hal::gpio::{Output, OutputSignal};
use irdra_core::Channel;
use irdra_core::jobs::sched::LANES;

/// The output of RMT channel 0, the transmitter's.
const SIG: OutputSignal = OutputSignal::RMT_SIG_0;

/// Routes the transmitter to a channel through the GPIO matrix, as the mux does on the full board.
/// The pins of the other channels are plain outputs, held low.
///
/// As with the mux, only change channel while the transmitter's output is low.
pub struct Direct {
    pins: [Output<'static>; LANES],
    current: Option<Channel>,
}

impl Direct {
    /// Takes the pins of the channels in order, all low. The transmitter reaches none of them until
    /// [`Self::select`].
    pub fn new(pins: [Output<'static>; LANES]) -> Self {
        Self { pins, current: None }
    }

    /// Connects the transmitter to `ch`, and to nothing else.
    pub fn select(&mut self, ch: Channel) {
        if let Some(last) = self.current.replace(ch) {
            // The pin goes back to the level it was created with.
            SIG.disconnect_from(self.pin(last));
        }
        SIG.connect_to(self.pin(ch));
    }

    fn pin(&self, ch: Channel) -> &Output<'static> {
        &self.pins[usize::from(ch.number())]
    }
}
