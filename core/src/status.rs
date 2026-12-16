//! A snapshot of the board's state, as `/status` and the console report it.

use crate::net::{Identity, Ipv4Config, LinkStatus};
use crate::sched::LANES;

/// What the board knows about itself at one instant. The firmware gathers it; everything that
/// formats or reports it is pure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoardStatus<'a> {
    pub version: &'a str,
    pub uptime_ms: u64,
    pub identity: &'a Identity,
    pub link: LinkStatus,
    pub ipv4: Option<Ipv4Config>,
    /// Jobs on each channel, the running one included.
    pub queued: [u8; LANES],
}
