//! What tells apart the boards the firmware is built for: the full one, and the mini (feature
//! `mini`), with half the channels and no receivers. Their pins and drivers are the firmware's
//! business.

/// The board this build is for, as `/status` and the boot log name it.
pub const NAME: &str = if cfg!(feature = "mini") { "mini" } else { "full" };

/// How many IR outputs it has.
pub const CHANNELS: u8 = if cfg!(feature = "mini") { 8 } else { 16 };

/// Whether it has the receivers, and so can learn keys and check its own transmitter.
pub const RECEIVERS: bool = !cfg!(feature = "mini");
