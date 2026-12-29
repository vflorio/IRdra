//! The control connection: one JSON object per line, both ways, over a TCP connection that a
//! controller keeps open.
//!
//! ```json
//! {"send":{"id":"a1","channel":3,"keys":[{"code":"nec1:4:8"}],"keyDelayMs":250}}
//! {"cancel":{"channel":3}}
//! {"outcome":{"id":"a1"}}
//! {"ping":{}}
//! {"logs":{"after":1234}}
//! ```
//!
//! [`crate::jobs::queue::Queue::control`] does what a line asks and gives the line to reply, but
//! for `logs`, which it hands back ([`Answer::Logs`]): the journal is the firmware's.
//! [`crate::jobs::queue::Queue::tell`] gives a line for each job that ended. Here are the lines
//! themselves: parsed, rendered, and cut out of the bytes received.

use core::fmt;

use serde::de::{DeserializeSeed, MapAccess, Visitor};
use serde::{Deserialize, Serialize};

use crate::board;
use crate::channel::Channel;
use crate::jobs::key::RawPool;
use crate::jobs::sched::Outcome;
use crate::jobs::send::{Ctx, Id, JobSeed, SendError, SendJob, parse_into};

/// The longest line of a controller, its end included: any raw key fits.
pub const LINE_MAX: usize = 8 * 1024;
/// The longest line of the board, its end included, captures aside.
pub const REPLY_MAX: usize = 512;
const _: () = assert!(crate::journal::RENDERED_MAX <= REPLY_MAX);

/// What a controller asks.
#[derive(Debug, PartialEq, Eq)]
#[expect(clippy::large_enum_variant, reason = "there is no heap, and it lives for one call")]
pub(crate) enum Message {
    Send(SendJob),
    Cancel { channel: u8 },
    Outcome { id: Id },
    Ping,
    Logs { after: Option<u32> },
}

/// What a line of the controller comes to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    /// Send the first `n` bytes of the output.
    Reply(usize),
    /// From now on, send every line of the journal after line `after`, or all of them, as
    /// [`crate::journal::Line::render`] writes them; reply first with [`logs`].
    Logs { after: Option<u32> },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CancelBody {
    channel: u8,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OutcomeBody<'a> {
    id: &'a str,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PingBody {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LogsBody {
    after: Option<u32>,
}

/// Why a line was refused, with the `id` of its job if it was read before the error.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct BadLine {
    pub id: Option<Id>,
    pub error: SendError,
}

/// Parses a line. The raw frames of a send go into `pool`; on error, nothing stays in it.
pub(crate) fn parse_line(line: &[u8], pool: &mut RawPool) -> Result<Message, BadLine> {
    parse_into(line, pool, |ctx, de| MessageSeed(ctx).deserialize(de)).map_err(|(error, id)| BadLine { id, error })
}

struct MessageSeed<'c, 'p>(&'c mut Ctx<'p>);

impl<'de> DeserializeSeed<'de> for MessageSeed<'_, '_> {
    type Value = Message;

    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<Message, D::Error> {
        deserializer.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for MessageSeed<'_, '_> {
    type Value = Message;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an object with one of send, cancel, outcome, ping and logs")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Message, A::Error> {
        let ctx = self.0;
        let message = match map.next_key::<&str>()? {
            Some("send") => Message::Send(map.next_value_seed(JobSeed { ctx: &mut *ctx, addressed: true })?),
            Some("cancel") => Message::Cancel { channel: map.next_value::<CancelBody>()?.channel },
            Some("outcome") => {
                let id = map.next_value::<OutcomeBody<'_>>()?.id;
                Message::Outcome { id: Id::try_from(id).map_err(|_| ctx.fail(SendError::IdTooLong))? }
            }
            Some("ping") => {
                map.next_value::<PingBody>()?;
                Message::Ping
            }
            Some("logs") => Message::Logs { after: map.next_value::<LogsBody>()?.after },
            Some(other) => return Err(ctx.unknown(other, false)),
            None => return Err(serde::de::Error::custom("")),
        };
        // One message a line.
        match map.next_key::<&str>()? {
            Some(other) => Err(ctx.unknown(other, false)),
            None => Ok(message),
        }
    }
}

/// The board's first line on a connection.
#[derive(Clone, Copy, Debug)]
pub struct Hello<'a> {
    pub name: &'a str,
    pub version: &'a str,
    /// Drawn at boot: when it changes, the board has forgotten every job.
    pub boot: u32,
}

/// The board's lines, captures aside.
#[derive(Serialize)]
#[serde(rename_all = "camelCase", rename_all_fields = "camelCase")]
pub(crate) enum Reply<'a> {
    Hello {
        board: &'a str,
        name: &'a str,
        version: &'a str,
        channels: u8,
        receivers: bool,
        boot: u32,
    },
    /// The job is queued, or being sent.
    Accepted {
        id: &'a str,
    },
    /// Nothing was done; `retry` if the same line may work later.
    Refused {
        id: Option<&'a str>,
        error: &'a str,
        retry: bool,
    },
    Sent {
        id: &'a str,
        wait_ms: u64,
        duration_ms: u64,
    },
    Cancelled {
        id: &'a str,
    },
    Failed {
        id: &'a str,
    },
    /// The board does not remember the job.
    Unknown {
        id: &'a str,
    },
    /// Done: it ended `jobs` jobs.
    Cancel {
        channel: u8,
        jobs: usize,
    },
    Pong {},
    /// The journal's lines follow, from the one after `after`: `first` is the oldest it keeps,
    /// `next` the number of the next one to be written.
    Logs {
        first: u32,
        next: u32,
    },
}

impl<'a> Reply<'a> {
    pub fn ended(id: &'a str, outcome: Outcome) -> Self {
        let ms = |us: u64| (us + 500) / 1000;
        match outcome {
            Outcome::Sent { wait_us, duration_us } => {
                Self::Sent { id, wait_ms: ms(wait_us), duration_ms: ms(duration_us) }
            }
            Outcome::Cancelled => Self::Cancelled { id },
            Outcome::Failed => Self::Failed { id },
        }
    }

    /// Writes the line, its end included, into `out`, of [`REPLY_MAX`] bytes; returns its length.
    pub fn render(&self, out: &mut [u8]) -> usize {
        let Some(room) = out.len().checked_sub(1) else { return 0 };
        match serde_json_core::to_slice(self, &mut out[..room]) {
            Ok(n) => {
                out[n] = b'\n';
                n + 1
            }
            // It fits in REPLY_MAX: see the tests.
            Err(_) => 0,
        }
    }
}

/// The line that greets a controller.
pub fn hello(hello: &Hello<'_>, out: &mut [u8]) -> usize {
    let &Hello { name, version, boot } = hello;
    let (channels, receivers) = (Channel::COUNT, board::RECEIVERS);
    Reply::Hello { board: board::NAME, name, version, channels, receivers, boot }.render(out)
}

/// The reply to `logs`: the journal keeps lines `first` to `next - 1`. When `next` is not above the
/// `after` the controller asked for, the journal started over, and every line follows.
pub fn logs(first: u32, next: u32, out: &mut [u8]) -> usize {
    Reply::Logs { first, next }.render(out)
}

/// The reply to a line over [`LINE_MAX`], after which the connection is closed.
pub fn line_too_long(out: &mut [u8]) -> usize {
    Reply::Refused { id: None, error: "line over 8192 bytes", retry: false }.render(out)
}

/// What comes before the JSON of capture number `seq`, as [`crate::api::capture_json`] renders it.
pub fn capture_start(seq: u32, out: &mut [u8]) -> usize {
    use core::fmt::Write;
    let mut w = crate::text::SliceWriter::new(out);
    // At most 41 bytes.
    let _ = write!(w, "{{\"capture\":{{\"seq\":{seq},\"press\":");
    w.len()
}

/// What comes after it.
pub const CAPTURE_END: &[u8] = b"}}\n";

/// Cuts the bytes received into lines, in a buffer that holds the longest.
pub struct Lines<'a> {
    buf: &'a mut [u8],
    /// Where the next line starts, and where the bytes received end.
    start: usize,
    end: usize,
}

impl<'a> Lines<'a> {
    pub fn new(buf: &'a mut [u8]) -> Self {
        Self { buf, start: 0, end: 0 }
    }

    /// Where to receive the next bytes, once [`Self::next_line`] has returned `None`. Empty if the line
    /// is longer than the buffer.
    pub fn space(&mut self) -> &mut [u8] {
        self.buf.copy_within(self.start..self.end, 0);
        self.end -= self.start;
        self.start = 0;
        &mut self.buf[self.end..]
    }

    /// `n` bytes were received into [`Self::space`].
    pub fn received(&mut self, n: usize) {
        self.end = (self.end + n).min(self.buf.len());
    }

    /// The next whole line that is not blank, without its end.
    pub fn next_line(&mut self) -> Option<&[u8]> {
        loop {
            let rest = &self.buf[self.start..self.end];
            let len = rest.iter().position(|&b| b == b'\n')?;
            let line = self.start..self.start + len;
            self.start += len + 1;
            if !self.buf[line.clone()].trim_ascii().is_empty() {
                return Some(self.buf[line].trim_ascii());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channel::InvalidChannel;
    use crate::ir::signal::Signal;
    use crate::jobs::key::RAW_BLOCKS;
    use crate::jobs::queue::Queue;
    use crate::jobs::sched::{Decision, JOBS_PER_LANE, Ticket};

    /// The board's end of the connection, without the transmitter.
    #[derive(Default)]
    struct Desk {
        queue: Queue,
        now_us: u64,
    }

    impl Desk {
        fn ask(&mut self, line: &str) -> String {
            let mut out = [0; REPLY_MAX];
            match self.queue.control(line.as_bytes(), self.now_us, &mut out, |_| {}) {
                Answer::Reply(n) => text(&out[..n]),
                logs => panic!("{line}: {logs:?}"),
            }
        }

        fn told(&mut self) -> Option<String> {
            let mut out = [0; REPLY_MAX];
            self.queue.tell(&mut out).map(|n| text(&out[..n]))
        }

        /// Sends the next key, for 60 ms; returns its channel.
        fn transmit(&mut self) -> Option<u8> {
            let Decision::Send { lane, key, toggle } = self.queue.next(self.now_us) else { return None };
            let mut signal = Signal::EMPTY;
            self.queue.load(key, toggle, &mut signal).unwrap();
            let start = self.now_us;
            self.now_us += 60_000;
            let _ = self.queue.sent(start, self.now_us, 0);
            Some(lane.number())
        }
    }

    fn text(line: &[u8]) -> String {
        let line = core::str::from_utf8(line).unwrap();
        assert_eq!(line.find('\n'), Some(line.len() - 1), "{line:?}");
        line.trim_end().to_string()
    }

    const SEND: &str = r#"{"send":{"id":"a","channel":2,"keys":[{"code":"nec1:4:8"}]}}"#;

    #[test]
    fn a_job_is_accepted_then_told() {
        let mut desk = Desk::default();
        assert_eq!(desk.ask(SEND), r#"{"accepted":{"id":"a"}}"#);
        assert_eq!(desk.told(), None);
        desk.now_us = 5_000;
        assert_eq!(desk.transmit(), Some(2));
        assert_eq!(desk.told().unwrap(), r#"{"sent":{"id":"a","waitMs":5,"durationMs":60}}"#);
        assert_eq!(desk.told(), None);
    }

    #[test]
    fn the_same_id_is_never_sent_twice() {
        let mut desk = Desk::default();
        desk.ask(SEND);
        // The connection dropped, and the controller sends again: the job is queued already.
        assert_eq!(desk.ask(SEND), r#"{"accepted":{"id":"a"}}"#);
        assert_eq!(desk.queue.depths()[2], 1);
        assert_eq!((desk.transmit(), desk.transmit()), (Some(2), None));
        let sent = r#"{"sent":{"id":"a","waitMs":0,"durationMs":60}}"#;
        assert_eq!(desk.ask(SEND), sent);
        assert_eq!(desk.ask(r#"{"outcome":{"id":"a"}}"#), sent);
        assert_eq!(desk.transmit(), None);
        assert_eq!(desk.ask(r#"{"outcome":{"id":"b"}}"#), r#"{"unknown":{"id":"b"}}"#);
        // Nor does a raw key sent again keep its frames.
        let raw = r#"{"send":{"id":"a","channel":2,"keys":[{"raw":{"carrierHz":38000,"intro":[560,9]}}]}}"#;
        assert_eq!(desk.ask(raw), sent);
        assert_eq!(desk.queue.free_blocks(), RAW_BLOCKS);
    }

    #[test]
    fn jobs_of_many_channels_are_in_flight_together() {
        let mut desk = Desk::default();
        for n in 0..Channel::COUNT {
            let line = format!(r#"{{"send":{{"id":"job{n}","channel":{n},"keys":[{{"code":"nec1:4:8"}}]}}}}"#);
            assert!(desk.ask(&line).starts_with(r#"{"accepted""#));
        }
        let sent = core::iter::from_fn(|| desk.transmit()).count();
        let told = core::iter::from_fn(|| desk.told()).collect::<Vec<_>>();
        assert_eq!((sent, told.len()), (Channel::COUNT.into(), Channel::COUNT.into()));
        assert!(told[1].contains(r#""id":"job1""#), "{told:?}");
    }

    #[test]
    fn a_cancel_ends_the_jobs_of_a_channel_whoever_queued_them() {
        let mut desk = Desk::default();
        desk.ask(SEND);
        let http = Ticket(3);
        let lane = Channel::try_from(2).unwrap();
        desk.queue.accept(http, lane, br#"{"keys":[{"code":"nec1:4:8"}]}"#, 0).unwrap();
        let (mut out, mut ended) = ([0; REPLY_MAX], Vec::new());
        let answer = desk.queue.control(br#"{"cancel":{"channel":2}}"#, 0, &mut out, |job| ended.push(job.ticket));
        let Answer::Reply(n) = answer else { panic!("{answer:?}") };
        assert_eq!(text(&out[..n]), r#"{"cancel":{"channel":2,"jobs":2}}"#);
        assert!(ended.contains(&http));
        assert_eq!(desk.told().unwrap(), r#"{"cancelled":{"id":"a"}}"#);
        assert_eq!(desk.told(), None);
    }

    #[test]
    fn refusals_say_whether_to_retry_and_are_not_remembered() {
        let mut desk = Desk::default();
        for n in 0..JOBS_PER_LANE {
            desk.ask(&SEND.replace(r#""a""#, &format!(r#""{n}""#)));
        }
        let full = r#"{"refused":{"id":"a","error":"the channel's queue is full, retry later","retry":true}}"#;
        assert_eq!(desk.ask(SEND), full);
        desk.transmit();
        assert_eq!(desk.ask(SEND), r#"{"accepted":{"id":"a"}}"#);
    }

    #[test]
    fn bad_lines_are_refused() {
        let mut desk = Desk::default();
        let mut refused = |line: &str, id: &str, error: &str| {
            let id = if id.is_empty() { "null".to_string() } else { format!("{id:?}") };
            assert_eq!(desk.ask(line), format!(r#"{{"refused":{{"id":{id},"error":"{error}","retry":false}}}}"#));
            assert_eq!(desk.queue.free_blocks(), RAW_BLOCKS, "{line}");
        };
        let raw = r#"[{"raw":{"carrierHz":38000,"intro":[560,9]}}]"#;
        refused(&format!(r#"{{"send":{{"channel":1,"keys":{raw}}}}}"#), "", "id missing");
        refused(&format!(r#"{{"send":{{"id":"x","keys":{raw}}}}}"#), "x", "channel missing");
        let error = InvalidChannel(99).to_string();
        refused(&format!(r#"{{"send":{{"id":"x","channel":99,"keys":{raw}}}}}"#), "x", &error);
        refused(r#"{"cancel":{"channel":99}}"#, "", &error);
        refused(r#"{"send":{"id":"x","channel":1,"keys":[]}}"#, "x", "no keys");
        refused(r#"{"send":{"id":"x","channel":1,"keys":[{"holdMs":1}]}}"#, "x", "keys[0]: needs either code or raw");
        refused(r#"{"dance":{}}"#, "", "unknown field `dance`");
        // Whole and valid, but for what follows it.
        let twice = format!(r#"{{"send":{{"id":"x","channel":1,"keys":{raw}}},"ping":{{}}}}"#);
        refused(&twice, "x", "unknown field `ping`");
        for line in ["", "{}", "ping", r#"{"ping":{}"#, r#"{"ping":{"x":1}}"#, r#"{"cancel":{}}"#] {
            assert!(desk.ask(line).starts_with(r#"{"refused":{"id":null,"error":"malformed request"#), "{line}");
        }
        assert_eq!(desk.ask(r#"{"ping":{}}"#), r#"{"pong":{}}"#);
    }

    #[test]
    fn logs_are_handed_back() {
        let mut desk = Desk::default();
        let mut out = [0; REPLY_MAX];
        let mut answer = |line: &str| desk.queue.control(line.as_bytes(), 0, &mut out, |_| {});
        assert_eq!(answer(r#"{"logs":{}}"#), Answer::Logs { after: None });
        assert_eq!(answer(r#"{"logs":{"after":null}}"#), Answer::Logs { after: None });
        assert_eq!(answer(r#"{"logs":{"after":1234}}"#), Answer::Logs { after: Some(1234) });
        for line in [r#"{"logs":{"after":-1}}"#, r#"{"logs":{"before":3}}"#, r#"{"logs":3}"#] {
            assert!(desk.ask(line).starts_with(r#"{"refused":{"id":null,"error":"malformed request"#), "{line}");
        }
        let n = logs(4, 68, &mut out);
        assert_eq!(text(&out[..n]), r#"{"logs":{"first":4,"next":68}}"#);
    }

    #[test]
    fn the_longest_replies_fit() {
        let mut out = [0; REPLY_MAX];
        // A control character takes six bytes.
        let id = "\u{1}".repeat(crate::jobs::send::ID_MAX);
        let sent = Outcome::Sent { wait_us: u64::MAX - 500, duration_us: u64::MAX - 500 };
        assert!(Reply::ended(&id, sent).render(&mut out) > 0);
        assert!(Reply::Refused { id: Some(&id), error: &"x".repeat(160), retry: false }.render(&mut out) > 0);
        let (name, version) = ("n".repeat(32), "0.1.0+0123456789abcdef-dirty");
        let n = hello(&Hello { name: &name, version, boot: u32::MAX }, &mut out);
        assert!(text(&out[..n]).starts_with(r#"{"hello":{"board":""#));
        assert!(line_too_long(&mut out) > 0);
        assert!(logs(u32::MAX, u32::MAX, &mut out) > 0);
        let n = capture_start(u32::MAX, &mut out);
        assert_eq!(&out[..n], br#"{"capture":{"seq":4294967295,"press":"#);
    }

    #[test]
    fn bytes_are_cut_into_lines_wherever_they_split() {
        let bytes = b"first\r\n\n  \nsecond\nthird, not over";
        for step in 1..bytes.len() {
            let mut buf = [0; 20];
            let mut lines = Lines::new(&mut buf);
            let mut found = Vec::new();
            for piece in bytes.chunks(step) {
                let mut piece = piece;
                while !piece.is_empty() {
                    let space = lines.space();
                    let n = piece.len().min(space.len());
                    space[..n].copy_from_slice(&piece[..n]);
                    lines.received(n);
                    piece = &piece[n..];
                    while let Some(line) = lines.next_line() {
                        found.push(line.to_vec());
                    }
                }
            }
            assert_eq!(found, [&b"first"[..], b"second"], "{step} bytes at a time");
        }
        let mut buf = [b'x'; 4];
        let mut lines = Lines::new(&mut buf);
        lines.received(4);
        assert_eq!(lines.next_line(), None);
        assert!(lines.space().is_empty());
    }
}
