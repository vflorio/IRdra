//! The HTTP API: routes, JSON bodies, and [`serve`], the whole request-to-response function.
//!
//! The firmware feeds `serve` the bytes received on a connection, does what it returns, and writes
//! back the reply rendered here; it knows nothing of routes or JSON.
//!
//! Its submodules are the rest of what the board says to the outside: the HTTP parser, the key
//! presses for `/learn` and `/events`, the `/status` snapshot, and the serial console.

pub mod console;
pub mod history;
pub mod http;
pub mod status;

use core::fmt::Write;

use serde::Serialize;

use crate::api::http::{HttpError, Limits, Method, Parsed, Request, Response, Status};
use crate::api::status::{BoardStatus, Counters};
use crate::board;
use crate::channel::Channel;
use crate::ir::capture::{CapturedFrame, RepeatKind, Report};
use crate::jobs::sched::{LANES, Outcome};
use crate::jobs::send::SendError;
use crate::net::{Duplex, Ipv4Config, LinkStatus};
use crate::text::{SliceWriter, Text, text};

/// Largest JSON body the board produces, captures aside: `/status`, with every counter at its longest.
pub const BODY_MAX: usize = 864;

/// How long `POST /learn` waits for a key press when the request does not say, and at most.
pub const LEARN_TIMEOUT_DEFAULT_MS: u32 = 10_000;
pub const LEARN_TIMEOUT_MAX_MS: u32 = 60_000;

/// What the board can do for a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    Status,
    Send(Channel),
    Cancel(Channel),
    Learn { timeout_ms: u32 },
    Events,
    Logs,
}

/// Maps a request to the route that serves it.
pub fn route(request: &Request<'_>) -> Result<Route, HttpError> {
    let post = |route| match request.method {
        Method::Post => Ok(route),
        Method::Get => Err(HttpError::MethodNotAllowed { allow: "POST" }),
    };
    let get = |route| match request.method {
        Method::Get => Ok(route),
        Method::Post => Err(HttpError::MethodNotAllowed { allow: "GET" }),
    };
    match request.path {
        "/status" => get(Route::Status),
        "/logs" => get(Route::Logs),
        "/events" if board::RECEIVERS => get(Route::Events),
        "/learn" if board::RECEIVERS => post(Route::Learn { timeout_ms: learn_timeout(request.query)? }),
        path => match channel_action(path).ok_or(HttpError::NotFound)? {
            (lane, "send") => post(Route::Send(lane)),
            (lane, "cancel") => post(Route::Cancel(lane)),
            _ => Err(HttpError::NotFound),
        },
    }
}

/// The `timeoutMs` of `/learn?timeoutMs=…`, the only query parameter the board takes.
fn learn_timeout(query: Option<&str>) -> Result<u32, HttpError> {
    let Some(query) = query.filter(|q| !q.is_empty()) else { return Ok(LEARN_TIMEOUT_DEFAULT_MS) };
    let ms = query.strip_prefix("timeoutMs=").ok_or(HttpError::BadRequest("the only query parameter is timeoutMs"))?;
    ms.parse::<u32>()
        .ok()
        .filter(|ms| (1..=LEARN_TIMEOUT_MAX_MS).contains(ms))
        .ok_or(HttpError::BadRequest("timeoutMs must be a number of milliseconds from 1 to 60000"))
}

/// `/channels/{n}/{action}`, with `n` a channel number.
fn channel_action(path: &str) -> Option<(Channel, &str)> {
    let (n, action) = path.strip_prefix("/channels/")?.split_once('/')?;
    let n = n.bytes().all(|b| b.is_ascii_digit()).then(|| n.parse::<u8>().ok()).flatten()?;
    Channel::try_from(n).ok().map(|lane| (lane, action))
}

/// What to do with a connection after the bytes received so far.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Served<'a> {
    /// The request is valid so far but incomplete: read more and call `serve` again. It takes
    /// `size` bytes in all, or at least that many while its head is not over.
    NeedMore { size: usize },
    /// Send the first `n` bytes of the output buffer, then close.
    Reply(usize),
    /// Not even an error response fits in the output buffer: close without replying.
    Abort,
    /// Reply with [`reply_status`].
    Status,
    /// Queue `body` on `lane` with [`crate::jobs::queue::Queue::accept`], and reply with [`reply_sent`]
    /// once it is done, or [`reply_send_error`] at once.
    Send { lane: Channel, body: &'a [u8] },
    /// Cancel the lane's jobs and reply with [`reply_cancelled`].
    Cancel { lane: Channel },
    /// Wait up to `timeout_ms` for the next key press; send it with [`capture_head`] and its
    /// [`capture_json`], or reply with [`reply_no_capture`].
    Learn { timeout_ms: u32 },
    /// Send [`events_head`], then every key press as an event ([`event_head`], its
    /// [`capture_json`], [`EVENT_END`]) and [`EVENTS_KEEP_ALIVE`] when there are none, until the
    /// client leaves; or reply with [`reply_events_full`].
    Events,
    /// Send [`logs_head`], then the lines of the journal, as
    /// [`crate::journal::Line::render`] writes them, and close.
    Logs,
}

/// Serves the bytes `received` so far on a connection, writing any response into `out`. What
/// takes more than the request comes back as an action.
pub fn serve<'a>(received: &'a [u8], limits: Limits, out: &mut [u8]) -> Served<'a> {
    let request = match http::parse_request(received, limits) {
        Ok(Parsed::Incomplete { size }) => return Served::NeedMore { size },
        Ok(Parsed::Complete(request)) => request,
        Err(error) => return reply_error(error, out),
    };
    match route(&request) {
        Ok(Route::Status) => Served::Status,
        Ok(Route::Send(lane)) => Served::Send { lane, body: request.body },
        Ok(Route::Cancel(lane)) => Served::Cancel { lane },
        Ok(Route::Learn { timeout_ms }) => Served::Learn { timeout_ms },
        Ok(Route::Events) => Served::Events,
        Ok(Route::Logs) => Served::Logs,
        Err(error) => reply_error(error, out),
    }
}

/// The reply to `/status`.
pub fn reply_status(board: &BoardStatus<'_>, out: &mut [u8]) -> Served<'static> {
    reply(Status::Ok, &StatusBody::from(board), out)
}

/// The reply to a send request whose job has ended. A failure is a bug, not a bad request: `500`.
pub fn reply_sent(id: Option<&str>, outcome: Outcome, out: &mut [u8]) -> Served<'static> {
    let body = match outcome {
        Outcome::Sent { wait_us, duration_us } => {
            SentBody { id, ok: true, wait_ms: Some(ms(wait_us)), duration_ms: Some(ms(duration_us)), error: None }
        }
        Outcome::Cancelled => SentBody { id, ok: false, wait_ms: None, duration_ms: None, error: Some("cancelled") },
        Outcome::Failed => {
            return reply_error(HttpError::Internal("transmission failed, see the board's log"), out);
        }
    };
    reply(Status::Ok, &body, out)
}

/// The reply to a send request that was refused: `400`, or `503` if it may be retried as is.
pub fn reply_send_error(error: &SendError, out: &mut [u8]) -> Served<'static> {
    let status = if error.is_busy() { Status::ServiceUnavailable } else { Status::BadRequest };
    reply(status, &ErrorBody { ok: false, error: &text::<160>(error) }, out)
}

/// The reply to a cancel: how many jobs it ended, the one cut short after its current key included.
pub fn reply_cancelled(jobs: usize, out: &mut [u8]) -> Served<'static> {
    reply(Status::Ok, &CancelBody { ok: true, cancelled: jobs }, out)
}

fn ms(us: u64) -> u64 {
    (us + 500) / 1000
}

/// Renders a response with a JSON body; falls back to a `500`, then to closing the connection.
fn reply(status: Status, body: &impl Serialize, out: &mut [u8]) -> Served<'static> {
    let mut buf = [0u8; BODY_MAX];
    let rendered =
        to_json(body, &mut buf).and_then(|len| http::render(&Response { status, allow: None, body: &buf[..len] }, out));
    match rendered.or_else(|error| render_error(error, out)) {
        Ok(n) => Served::Reply(n),
        Err(_) => Served::Abort,
    }
}

/// The reply to a request that cannot be served, with the error's status and message.
pub fn reply_error(error: HttpError, out: &mut [u8]) -> Served<'static> {
    match render_error(error, out) {
        Ok(n) => Served::Reply(n),
        Err(_) => Served::Abort,
    }
}

fn render_error(error: HttpError, out: &mut [u8]) -> Result<usize, HttpError> {
    let mut body = [0u8; BODY_MAX];
    let len = to_json(&ErrorBody { ok: false, error: error.message() }, &mut body)?;
    http::render(&Response { status: error.status(), allow: error.allow(), body: &body[..len] }, out)
}

fn to_json(value: &impl Serialize, buf: &mut [u8]) -> Result<usize, HttpError> {
    serde_json_core::to_slice(value, buf).map_err(|_| HttpError::ResponseTooLarge)
}

/// The head of the reply to `/learn`: a capture of `len` bytes follows, sent from the buffer it
/// was rendered into, since it can be larger than a worker's output buffer.
pub fn capture_head(len: usize, out: &mut [u8]) -> Result<usize, HttpError> {
    http::render_head(Status::Ok, None, len, out)
}

/// The reply to `/learn` when no key was pressed in time.
pub fn reply_no_capture(timeout_ms: u32, out: &mut [u8]) -> Served<'static> {
    let error: Text<64> = text(format_args!("no key press within {timeout_ms} ms"));
    reply(Status::Ok, &ErrorBody { ok: false, error: &error }, out)
}

/// The head of the reply to `/events`; the events follow.
pub fn events_head(out: &mut [u8]) -> Result<usize, HttpError> {
    http::render_stream_head("text/event-stream", out)
}

/// The head of the reply to `/logs`: one JSON object a line, until the connection closes.
pub fn logs_head(out: &mut [u8]) -> Result<usize, HttpError> {
    http::render_stream_head("application/x-ndjson", out)
}

/// What comes before the JSON of capture number `seq` in the event stream. The number is the
/// event's `id`, so a client that sees it skip knows how many captures it lost.
pub fn event_head(seq: u32, out: &mut [u8]) -> Result<usize, HttpError> {
    let mut w = SliceWriter::new(out);
    write!(w, "event: capture\nid: {seq}\ndata: ").map_err(|_| HttpError::ResponseTooLarge)?;
    Ok(w.len())
}

/// What comes after the JSON of a capture in the event stream. The JSON is a single line.
pub const EVENT_END: &[u8] = b"\n\n";

/// A comment, which clients ignore: sent on a silent event stream, so that a client that is gone
/// without closing the connection is found out.
pub const EVENTS_KEEP_ALIVE: &[u8] = b": keep-alive\n\n";

/// The reply to `/events` when as many clients as the board allows are already subscribed.
pub fn reply_events_full(out: &mut [u8]) -> Served<'static> {
    let error = "too many /events subscribers, retry later";
    reply(Status::ServiceUnavailable, &ErrorBody { ok: false, error }, out)
}

/// Largest capture JSON: two frames of 512 durations of up to five digits, and the rest.
pub const CAPTURE_JSON_MAX: usize = 6_656;

/// Carrier put in a capture's raw key when none was measured, so that it can still be replayed.
pub const RAW_CARRIER_DEFAULT_HZ: u32 = 38_000;

/// Renders a capture as `/learn` returns it and `/events` sends it. Its `raw` member is a raw key
/// as `POST /channels/{n}/send` takes it, so a learned key replays verbatim; its `minRepeats` is
/// the number of repeats seen, so keys are best learned with a short press.
pub fn capture_json(report: &Report<'_>, buf: &mut [u8]) -> Result<usize, HttpError> {
    let press = report.press;
    let frame = |f, gap_us| FrameBody::new(f, gap_us);
    let repeat = press.repeat().zip(press.repeat_gap_us()).map(|(f, gap)| frame(f, gap));
    let body = CaptureBody {
        code: report.decoded.map(|d| text(d.code)),
        carrier_hz: report.carrier_hz,
        repeats: press.repeats(),
        repeat_kind: match press.repeat_kind() {
            RepeatKind::None => "none",
            RepeatKind::Same => "same",
            RepeatKind::Ditto => "ditto",
        },
        toggle: report.decoded.and_then(|d| d.toggle).map(|t| u8::from(t.is_set())),
        during_tx: report.during_tx,
        irregular: press.irregular(),
        raw: RawBody {
            carrier_hz: report.carrier_hz.unwrap_or(RAW_CARRIER_DEFAULT_HZ),
            min_repeats: if repeat.is_some() { u8::try_from(press.repeats()).unwrap_or(u8::MAX) } else { 0 },
            intro: frame(press.intro(), press.intro_gap_us()),
            repeat,
        },
    };
    to_json(&body, buf)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CaptureBody<'a> {
    code: Option<Text<32>>,
    carrier_hz: Option<u32>,
    repeats: u16,
    repeat_kind: &'static str,
    toggle: Option<u8>,
    during_tx: bool,
    irregular: bool,
    raw: RawBody<'a>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RawBody<'a> {
    carrier_hz: u32,
    intro: FrameBody<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    repeat: Option<FrameBody<'a>>,
    min_repeats: u8,
}

/// A frame as raw keys write it: the durations, then the gap.
struct FrameBody<'a> {
    durations: &'a [u16],
    gap_us: u32,
}

impl<'a> FrameBody<'a> {
    fn new(frame: &'a CapturedFrame, gap_us: u32) -> Self {
        Self { durations: frame.durations(), gap_us }
    }
}

impl Serialize for FrameBody<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut seq = serializer.serialize_seq(Some(self.durations.len() + 1))?;
        self.durations.iter().try_for_each(|d| seq.serialize_element(d))?;
        seq.serialize_element(&self.gap_us)?;
        seq.end()
    }
}

/// The reply to a send request.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SentBody<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<&'a str>,
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    wait_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    duration_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<&'a str>,
}

#[derive(Serialize)]
struct CancelBody {
    ok: bool,
    cancelled: usize,
}

/// `{"ok": false, "error": "…"}`, the body of every error response.
#[derive(Serialize)]
struct ErrorBody<'a> {
    ok: bool,
    error: &'a str,
}

/// The body of `GET /status`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct StatusBody<'a> {
    board: &'static str,
    version: &'a str,
    uptime_ms: u64,
    last_reset: &'static str,
    hostname: &'a str,
    mac: Text<17>,
    link: LinkBody<'a>,
    ipv4: Option<Ipv4Body>,
    queued: [u8; LANES],
    counters: CountersBody,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CountersBody {
    frames_sent: [u32; LANES],
    captures: u32,
    undecoded: u32,
    refused: u32,
    link_drops: u32,
}

impl From<&Counters> for CountersBody {
    fn from(counters: &Counters) -> Self {
        let &Counters { frames_sent, captures, undecoded, refused, link_drops } = counters;
        Self { frames_sent, captures, undecoded, refused, link_drops }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LinkBody<'a> {
    up: bool,
    speed_mbps: Option<u16>,
    duplex: Option<&'static str>,
    ssid: Option<&'a str>,
    signal_dbm: Option<i8>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Ipv4Body {
    address: Text<15>,
    prefix_len: u8,
    gateway: Option<Text<15>>,
}

impl<'a> From<&BoardStatus<'a>> for StatusBody<'a> {
    fn from(board: &BoardStatus<'a>) -> Self {
        Self {
            board: board::NAME,
            version: board.version,
            uptime_ms: board.uptime_ms,
            last_reset: board.last_reset.name(),
            hostname: board.identity.hostname.as_str(),
            mac: text(board.identity.mac),
            link: LinkBody::new(board.link, board.ssid),
            ipv4: board.ipv4.map(Ipv4Body::from),
            queued: board.queued,
            counters: CountersBody::from(&board.counters),
        }
    }
}

impl<'a> LinkBody<'a> {
    fn new(link: LinkStatus, ssid: Option<&'a str>) -> Self {
        let body = Self { up: link.is_up(), speed_mbps: None, duplex: None, ssid, signal_dbm: None };
        match link {
            LinkStatus::Down => body,
            LinkStatus::Wifi { signal_dbm } => Self { signal_dbm: Some(signal_dbm), ..body },
            LinkStatus::Ethernet { speed, duplex } => Self {
                speed_mbps: Some(speed.mbps()),
                duplex: Some(match duplex {
                    Duplex::Half => "half",
                    Duplex::Full => "full",
                }),
                ..body
            },
        }
    }
}

impl From<Ipv4Config> for Ipv4Body {
    fn from(cfg: Ipv4Config) -> Self {
        Self { address: text(cfg.address), prefix_len: cfg.prefix_len, gateway: cfg.gateway.map(text) }
    }
}

#[cfg(test)]
mod tests {
    use core::net::Ipv4Addr;

    use super::*;
    use crate::api::status::ResetReason;
    use crate::net::{Identity, MacAddress, Speed};

    const LIMITS: Limits = Limits { head: 1024, total: 2048 };

    fn identity() -> Identity {
        Identity::from_mac(MacAddress::new([0x24, 0x0a, 0xc4, 0x12, 0x34, 0x59]))
    }

    fn board(identity: &Identity) -> BoardStatus<'_> {
        BoardStatus {
            version: "0.1.0",
            uptime_ms: 12_345,
            last_reset: ResetReason::PowerOn,
            identity,
            link: LinkStatus::Ethernet { speed: Speed::Mbps100, duplex: Duplex::Full },
            ssid: None,
            ipv4: Some(Ipv4Config {
                address: Ipv4Addr::new(192, 168, 1, 50),
                prefix_len: 24,
                gateway: Some(Ipv4Addr::new(192, 168, 1, 1)),
            }),
            queued: core::array::from_fn(|lane| u8::from(lane == 3)),
            counters: Counters {
                frames_sent: core::array::from_fn(|lane| if lane == 3 { 42 } else { 0 }),
                captures: 5,
                undecoded: 1,
                refused: 2,
                link_drops: 0,
            },
        }
    }

    /// Serves `request` and splits the reply into head and body.
    fn exchange(request: &[u8], board: &BoardStatus<'_>) -> (String, String) {
        let mut out = [0u8; 1024];
        let served = match serve(request, LIMITS, &mut out) {
            Served::Status => reply_status(board, &mut out),
            served => served,
        };
        let Served::Reply(n) = served else { panic!("no reply: {served:?}") };
        let reply = core::str::from_utf8(&out[..n]).unwrap();
        let (head, body) = reply.split_once("\r\n\r\n").unwrap();
        (head.to_owned(), body.to_owned())
    }

    #[test]
    fn status() {
        let id = identity();
        let (head, body) = exchange(b"GET /status HTTP/1.1\r\nHost: x\r\n\r\n", &board(&id));
        let others = ",0".repeat(LANES - 4);
        assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
        assert_eq!(
            body,
            format!(r#"{{"board":"{}","version":"0.1.0","uptimeMs":12345,"lastReset":"powerOn","#, board::NAME)
                + r#""hostname":"irdra-123459","mac":"24:0a:c4:12:34:59","#
                + r#""link":{"up":true,"speedMbps":100,"duplex":"full","ssid":null,"signalDbm":null},"#
                + r#""ipv4":{"address":"192.168.1.50","prefixLen":24,"gateway":"192.168.1.1"},"#
                + &format!(r#""queued":[0,0,0,1{others}],"counters":{{"framesSent":[0,0,0,42{others}],"#)
                + r#""captures":5,"undecoded":1,"refused":2,"linkDrops":0}}"#
        );
    }

    #[test]
    fn status_without_link_and_address() {
        let id = identity();
        let board = BoardStatus { link: LinkStatus::Down, ipv4: None, ..board(&id) };
        let (_, body) = exchange(b"GET /status HTTP/1.1\r\n\r\n", &board);
        let link = r#""link":{"up":false,"speedMbps":null,"duplex":null,"ssid":null,"signalDbm":null},"ipv4":null,"#;
        assert!(body.contains(link), "{body}");
    }

    #[test]
    fn status_over_wifi() {
        let id = identity();
        let link = |link| {
            let board = BoardStatus { link, ssid: Some("my \"lab\""), ..board(&id) };
            exchange(b"GET /status HTTP/1.1\r\n\r\n", &board).1
        };
        let up = r#""link":{"up":true,"speedMbps":null,"duplex":null,"ssid":"my \"lab\"","signalDbm":-58},"#;
        assert!(link(LinkStatus::Wifi { signal_dbm: -58 }).contains(up));
        assert!(link(LinkStatus::Down).contains(r#""up":false"#));
    }

    #[test]
    fn the_longest_status_fits() {
        let id = identity().named(Some("h".repeat(crate::net::HOSTNAME_MAX).parse().unwrap()));
        let far = Ipv4Addr::new(192, 168, 100, 100);
        let board = BoardStatus {
            version: "0.1.0+0123456789abcdef0123456789abcdef01234567-dirty",
            uptime_ms: u64::MAX,
            last_reset: ResetReason::StuckTask,
            link: LinkStatus::Wifi { signal_dbm: -100 },
            // Escaped, each takes two characters.
            ssid: Some(&"\"".repeat(crate::net::wifi::SSID_MAX)),
            ipv4: Some(Ipv4Config { address: far, prefix_len: 24, gateway: Some(far) }),
            counters: Counters {
                frames_sent: [u32::MAX; LANES],
                captures: u32::MAX,
                undecoded: u32::MAX,
                refused: u32::MAX,
                link_drops: u32::MAX,
            },
            ..board(&id)
        };
        let (head, body) = exchange(b"GET /status HTTP/1.1\r\n\r\n", &board);
        assert!(head.starts_with("HTTP/1.1 200 OK\r\n") && body.ends_with("}}"), "{head} {body}");
    }

    #[test]
    fn errors_have_a_json_body() {
        let id = identity();
        let (head, body) = exchange(b"GET /nope HTTP/1.1\r\n\r\n", &board(&id));
        assert!(head.starts_with("HTTP/1.1 404 Not Found\r\n"));
        assert_eq!(body, r#"{"ok":false,"error":"no such resource"}"#);
    }

    #[test]
    fn wrong_method_names_the_allowed_one() {
        let id = identity();
        let (head, _) = exchange(b"POST /status HTTP/1.1\r\n\r\n", &board(&id));
        assert!(head.starts_with("HTTP/1.1 405 Method Not Allowed\r\nAllow: GET\r\n"), "{head}");
    }

    #[test]
    fn parse_errors_are_answered() {
        let id = identity();
        let (head, _) = exchange(b"BREW /pot HTTP/1.1\r\n\r\n", &board(&id));
        assert!(head.starts_with("HTTP/1.1 501 "), "{head}");
    }

    #[test]
    fn incomplete_request_needs_more() {
        let mut out = [0u8; 1024];
        let mut size = |request| match serve(request, LIMITS, &mut out) {
            Served::NeedMore { size } => size,
            served => panic!("{served:?}"),
        };
        assert_eq!(size(b"GET /status HTTP/1.1\r\n"), 23);
        assert_eq!(size(b"POST /channels/1/send HTTP/1.1\r\nContent-Length: 1500\r\n\r\n{"), 56 + 1_500);
    }

    #[test]
    fn output_too_small_for_status_falls_back_to_500() {
        let id = identity();
        let mut out = [0u8; 160];
        let Served::Reply(n) = reply_status(&board(&id), &mut out) else { panic!("no reply") };
        assert!(out[..n].starts_with(b"HTTP/1.1 500 "));
    }

    #[test]
    fn output_too_small_for_anything_aborts() {
        let id = identity();
        let mut out = [0u8; 16];
        assert_eq!(reply_status(&board(&id), &mut out), Served::Abort);
    }

    fn served<'a>(request: &'a [u8], out: &mut [u8]) -> Served<'a> {
        serve(request, LIMITS, out)
    }

    fn reply_text(served: Served<'_>, out: &[u8]) -> String {
        let Served::Reply(n) = served else { panic!("no reply: {served:?}") };
        String::from_utf8(out[..n].to_vec()).unwrap()
    }

    #[test]
    fn channel_routes_become_actions() {
        let mut out = [0u8; 1024];
        let last = Channel::COUNT - 1;
        let request = format!("POST /channels/{last}/send HTTP/1.1\r\nContent-Length: 2\r\n\r\n{{}}");
        let lane = Channel::try_from(last).unwrap();
        assert_eq!(served(request.as_bytes(), &mut out), Served::Send { lane, body: b"{}" });
        let request = b"POST /channels/0/cancel HTTP/1.1\r\n\r\n";
        assert_eq!(served(request, &mut out), Served::Cancel { lane: Channel::FIRST });
    }

    #[test]
    fn bad_channel_routes() {
        let mut out = [0u8; 1024];
        for path in ["/channels/16/send", "/channels/+1/send", "/channels/01x/send", "/channels/1/fire", "/channels/1"]
        {
            let request = format!("POST {path} HTTP/1.1\r\n\r\n");
            let reply = reply_text(served(request.as_bytes(), &mut out), &out);
            assert!(reply.starts_with("HTTP/1.1 404 "), "{path}: {reply}");
        }
        let reply = reply_text(served(b"GET /channels/1/send HTTP/1.1\r\n\r\n", &mut out), &out);
        assert!(reply.starts_with("HTTP/1.1 405 Method Not Allowed\r\nAllow: POST\r\n"), "{reply}");
    }

    #[test]
    fn send_replies() {
        let mut out = [0u8; 1024];
        let sent = Outcome::Sent { wait_us: 1_499, duration_us: 358_500 };
        let reply = reply_text(reply_sent(Some("tv"), sent, &mut out), &out);
        assert!(reply.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(reply.ends_with(r#"{"id":"tv","ok":true,"waitMs":1,"durationMs":359}"#), "{reply}");
        let reply = reply_text(reply_sent(None, Outcome::Cancelled, &mut out), &out);
        assert!(reply.ends_with(r#"{"ok":false,"error":"cancelled"}"#), "{reply}");

        let reply = reply_text(reply_send_error(&SendError::NoKeys, &mut out), &out);
        assert!(reply.starts_with("HTTP/1.1 400 ") && reply.ends_with(r#"{"ok":false,"error":"no keys"}"#), "{reply}");
        let reply = reply_text(reply_send_error(&SendError::PoolFull, &mut out), &out);
        assert!(reply.starts_with("HTTP/1.1 503 Service Unavailable\r\n"), "{reply}");
        let reply = reply_text(reply_send_error(&SendError::LaneFull, &mut out), &out);
        assert!(reply.starts_with("HTTP/1.1 503 "), "{reply}");
        let reply = reply_text(reply_sent(None, Outcome::Failed, &mut out), &out);
        assert!(reply.starts_with("HTTP/1.1 500 "), "{reply}");
        let reply = reply_text(reply_cancelled(2, &mut out), &out);
        assert!(reply.ends_with(r#"{"ok":true,"cancelled":2}"#), "{reply}");
    }

    #[cfg(feature = "mini")]
    #[test]
    fn nothing_to_learn_with_on_the_mini() {
        let mut out = [0u8; 1024];
        for request in ["POST /learn", "GET /events", "POST /channels/8/send"] {
            let reply = reply_text(served(format!("{request} HTTP/1.1\r\n\r\n").as_bytes(), &mut out), &out);
            assert!(reply.starts_with("HTTP/1.1 404 "), "{request}: {reply}");
        }
    }

    #[cfg(not(feature = "mini"))]
    #[test]
    fn learn_takes_a_timeout() {
        let mut out = [0u8; 1024];
        let learn = |ms| Served::Learn { timeout_ms: ms };
        assert_eq!(served(b"POST /learn HTTP/1.1\r\n\r\n", &mut out), learn(LEARN_TIMEOUT_DEFAULT_MS));
        assert_eq!(served(b"POST /learn? HTTP/1.1\r\n\r\n", &mut out), learn(LEARN_TIMEOUT_DEFAULT_MS));
        assert_eq!(served(b"POST /learn?timeoutMs=500 HTTP/1.1\r\n\r\n", &mut out), learn(500));
        for query in ["timeoutMs=0", "timeoutMs=60001", "timeoutMs=x", "timeout=5"] {
            let request = format!("POST /learn?{query} HTTP/1.1\r\n\r\n");
            let reply = reply_text(served(request.as_bytes(), &mut out), &out);
            assert!(reply.starts_with("HTTP/1.1 400 "), "{query}: {reply}");
        }
        let reply = reply_text(served(b"GET /learn HTTP/1.1\r\n\r\n", &mut out), &out);
        assert!(reply.starts_with("HTTP/1.1 405 Method Not Allowed\r\nAllow: POST\r\n"), "{reply}");
    }

    #[test]
    fn learn_replies() {
        let mut out = [0u8; 1024];
        let n = capture_head(1234, &mut out).unwrap();
        let head = core::str::from_utf8(&out[..n]).unwrap();
        assert!(
            head.starts_with("HTTP/1.1 200 OK\r\n")
                && head.ends_with("Content-Length: 1234\r\nConnection: close\r\n\r\n")
        );
        let reply = reply_text(reply_no_capture(500, &mut out), &out);
        assert!(reply.ends_with(r#"{"ok":false,"error":"no key press within 500 ms"}"#), "{reply}");
    }

    #[cfg(not(feature = "mini"))]
    #[test]
    fn events_stream() {
        let mut out = [0u8; 1024];
        assert_eq!(served(b"GET /events HTTP/1.1\r\nAccept: text/event-stream\r\n\r\n", &mut out), Served::Events);
        let reply = reply_text(served(b"POST /events HTTP/1.1\r\n\r\n", &mut out), &out);
        assert!(reply.starts_with("HTTP/1.1 405 Method Not Allowed\r\nAllow: GET\r\n"), "{reply}");
        let reply = reply_text(reply_events_full(&mut out), &out);
        assert!(reply.starts_with("HTTP/1.1 503 "), "{reply}");

        let n = events_head(&mut out).unwrap();
        let head = core::str::from_utf8(&out[..n]).unwrap();
        assert!(head.starts_with("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n"), "{head}");
        assert!(head.ends_with("\r\n\r\n") && !head.contains("Content-Length"), "{head}");
        let n = event_head(7, &mut out).unwrap();
        assert_eq!(&out[..n], b"event: capture\nid: 7\ndata: ");
        assert_eq!(event_head(7, &mut [0; 8]), Err(HttpError::ResponseTooLarge));
    }

    #[test]
    fn logs() {
        let mut out = [0u8; 1024];
        assert_eq!(served(b"GET /logs HTTP/1.1\r\n\r\n", &mut out), Served::Logs);
        let reply = reply_text(served(b"POST /logs HTTP/1.1\r\n\r\n", &mut out), &out);
        assert!(reply.starts_with("HTTP/1.1 405 Method Not Allowed\r\nAllow: GET\r\n"), "{reply}");
        let n = logs_head(&mut out).unwrap();
        let head = core::str::from_utf8(&out[..n]).unwrap();
        assert!(head.starts_with("HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\n"), "{head}");
        assert!(head.ends_with("\r\n\r\n") && !head.contains("Content-Length"), "{head}");
    }

    #[test]
    fn a_capture_replays_as_a_raw_key() {
        use crate::ir::capture::{Burst, Grouper};
        use crate::jobs::key::{RAW_BLOCKS, RawPool, Source};
        use crate::{Code, Toggle, encode};

        let nec = encode(&"nec1:4:8".parse::<Code>().unwrap(), Toggle::default()).unwrap();
        let mut grouper = Grouper::new();
        let mut at = 0;
        for frame in [nec.intro(), nec.repeat().unwrap()] {
            let pulses = frame.durations().iter().step_by(2).map(|&d| u32::from(d)).sum::<u32>() * 384 / 10_000;
            assert!(
                grouper.push(&Burst { start_us: at, durations: frame.durations(), carrier_pulses: pulses }).is_none()
            );
            at += u64::from(frame.length_us());
        }
        let press = grouper.poll(u64::MAX).cloned().unwrap();
        let mut buf = [0u8; CAPTURE_JSON_MAX];
        let n = capture_json(&Report::new(&press, false), &mut buf).unwrap();
        let json = core::str::from_utf8(&buf[..n]).unwrap();
        // Whole pulses counted over 30 ms of marks: the carrier is within 40 Hz.
        assert!(json.starts_with(r#"{"code":"nec1:4:8","carrierHz":383"#), "{json}");
        let fields = r#","repeats":1,"repeatKind":"ditto","toggle":null,"duringTx":false,"irregular":false,"#;
        assert!(json.contains(fields), "{json}");
        assert!(json.contains(r#""intro":[9024,4512,564,564,"#), "{json}");
        assert!(json.ends_with(r#""repeat":[9024,2256,564,96156],"minRepeats":1}}"#), "{json}");

        assert!(!json.contains(['\r', '\n']), "an event's data is one line");

        // The raw member, sent back as a key, gives the frames that were captured.
        let raw = &json[json.find(r#""raw":"#).unwrap() + 6..json.len() - 1];
        let mut pool = RawPool::new();
        let job =
            crate::jobs::send::parse_send(format!(r#"{{"keys":[{{"raw":{raw}}}]}}"#).as_bytes(), &mut pool).unwrap();
        let key = job.keys.into_iter().next().unwrap();
        assert!(matches!(key.source, Source::Raw(_)));
        let replayed = key.signal(Toggle::default(), &pool).unwrap();
        assert_eq!((replayed.intro(), replayed.repeat()), (nec.intro(), nec.repeat()));
        key.release(&mut pool);
        assert_eq!(pool.free_blocks(), RAW_BLOCKS);
    }

    #[test]
    fn the_largest_capture_fits() {
        use crate::ir::capture::{Burst, Grouper};
        let frame: Vec<u16> = (0..511).map(|i| if i % 2 == 0 { 30_000 } else { 5_999 }).collect();
        let mut grouper = Grouper::new();
        let _ = grouper.push(&Burst { start_us: 0, durations: &frame, carrier_pulses: 0 });
        let _ = grouper.push(&Burst { start_us: 20_000_000, durations: &frame, carrier_pulses: 0 });
        let press = grouper.poll(u64::MAX).cloned().unwrap();
        let mut buf = [0u8; CAPTURE_JSON_MAX];
        assert!(capture_json(&Report::new(&press, true), &mut buf).is_ok());
    }
}
