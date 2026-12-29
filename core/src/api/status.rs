//! A snapshot of the board's state, as `/status` and the console report it.

use crate::jobs::sched::LANES;
use crate::net::{Identity, Ipv4Config, LinkStatus};

/// What the board knows about itself at one instant. The firmware gathers it; everything that
/// formats or reports it is pure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoardStatus<'a> {
    pub version: &'a str,
    pub uptime_ms: u64,
    pub last_reset: ResetReason,
    pub identity: &'a Identity,
    pub link: LinkStatus,
    /// The Wi-Fi network the board is set to join, whether it has or not.
    pub ssid: Option<&'a str>,
    pub ipv4: Option<Ipv4Config>,
    /// Jobs on each channel, the running one included.
    pub queued: [u8; LANES],
    pub counters: Counters,
}

/// What happened since boot. Each count wraps around at 2³².
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Counters {
    /// Frames sent on each channel, repeats included.
    pub frames_sent: [u32; LANES],
    /// Key presses seen by the receivers.
    pub captures: u32,
    /// Those of them that no decoder matched.
    pub undecoded: u32,
    /// HTTP requests answered with an error status.
    pub refused: u32,
    /// Times the link went down.
    pub link_drops: u32,
}

/// Why the board last started.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResetReason {
    /// Power, or the reset line: the button, or the serial port opened by a tool.
    PowerOn,
    /// The `reboot` command.
    Reboot,
    /// The firmware panicked; the console had the message.
    Panic,
    /// A task stopped checking in: see [`crate::watch`].
    StuckTask,
    /// Nothing fed the hardware watchdog.
    Watchdog,
    /// The supply voltage dropped.
    BrownOut,
    Other,
}

impl ResetReason {
    /// The name `/status` and the boot log give it.
    pub fn name(self) -> &'static str {
        match self {
            Self::PowerOn => "powerOn",
            Self::Reboot => "reboot",
            Self::Panic => "panic",
            Self::StuckTask => "stuckTask",
            Self::Watchdog => "watchdog",
            Self::BrownOut => "brownOut",
            Self::Other => "other",
        }
    }
}
