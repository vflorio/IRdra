//! The HTTP API: routes, JSON bodies, and [`serve`], the whole request-to-response function.
//!
//! The firmware feeds `serve` the bytes received on a connection and a snapshot of the board, and
//! writes back whatever it returns; it knows nothing of routes or JSON.

use core::fmt::{Display, Write};

use serde::Serialize;

use crate::channel::Channel;
use crate::http::{self, HttpError, Method, Parsed, Request, Response, Status};
use crate::net::{Duplex, Ipv4Config, LinkStatus};
use crate::sched::Outcome;
use crate::send::SendError;
use crate::status::BoardStatus;

/// Largest JSON body the board produces.
pub const BODY_MAX: usize = 512;

/// What the board can do for a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    Status,
    Send(Channel),
    Cancel(Channel),
}

/// Maps a request to the route that serves it.
pub fn route(request: &Request<'_>) -> Result<Route, HttpError> {
    let post = |route| match request.method {
        Method::Post => Ok(route),
        Method::Get => Err(HttpError::MethodNotAllowed { allow: "POST" }),
    };
    match (request.path, request.method) {
        ("/status", Method::Get) => Ok(Route::Status),
        ("/status", _) => Err(HttpError::MethodNotAllowed { allow: "GET" }),
        (path, _) => match channel_action(path).ok_or(HttpError::NotFound)? {
            (lane, "send") => post(Route::Send(lane)),
            (lane, "cancel") => post(Route::Cancel(lane)),
            _ => Err(HttpError::NotFound),
        },
    }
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
    /// The request is valid so far but incomplete: read more and call `serve` again.
    NeedMore,
    /// Send the first `n` bytes of the output buffer, then close.
    Reply(usize),
    /// Not even an error response fits in the output buffer: close without replying.
    Abort,
    /// Parse `body` with [`crate::send::parse_send`], queue it on `lane`, and reply with
    /// [`reply_sent`] once it is done, or [`reply_send_error`] / [`reply_lane_full`] at once.
    Send { lane: Channel, body: &'a [u8] },
    /// Cancel the lane's jobs and reply with [`reply_cancelled`].
    Cancel { lane: Channel },
}

/// Serves the bytes `received` so far on a connection, out of a receive buffer of `capacity`
/// bytes, writing any response into `out`. What needs the scheduler comes back as an action.
pub fn serve<'a>(received: &'a [u8], capacity: usize, board: &BoardStatus<'_>, out: &mut [u8]) -> Served<'a> {
    let request = match http::parse_request(received, capacity) {
        Ok(Parsed::Incomplete) => return Served::NeedMore,
        Ok(Parsed::Complete(request)) => request,
        Err(error) => return reply_error(error, out),
    };
    match route(&request) {
        Ok(Route::Status) => reply(Status::Ok, &StatusBody::from(board), out),
        Ok(Route::Send(lane)) => Served::Send { lane, body: request.body },
        Ok(Route::Cancel(lane)) => Served::Cancel { lane },
        Err(error) => reply_error(error, out),
    }
}

/// The reply to a send request whose job has ended.
pub fn reply_sent(id: Option<&str>, outcome: Outcome, out: &mut [u8]) -> Served<'static> {
    let body = match outcome {
        Outcome::Sent { wait_us, duration_us } => {
            SentBody { id, ok: true, wait_ms: Some(ms(wait_us)), duration_ms: Some(ms(duration_us)), error: None }
        }
        Outcome::Cancelled => SentBody { id, ok: false, wait_ms: None, duration_ms: None, error: Some("cancelled") },
    };
    reply(Status::Ok, &body, out)
}

/// The reply to a send request that was refused: `400`, or `503` if it may be retried as is.
pub fn reply_send_error(error: &SendError, out: &mut [u8]) -> Served<'static> {
    let status = if error.is_busy() { Status::ServiceUnavailable } else { Status::BadRequest };
    reply(status, &ErrorBody { ok: false, error: &text::<160>(error) }, out)
}

/// The reply to a send request when its lane has no room.
pub fn reply_lane_full(out: &mut [u8]) -> Served<'static> {
    let error = "the channel's queue is full, retry later";
    reply(Status::ServiceUnavailable, &ErrorBody { ok: false, error }, out)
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

type Text<const N: usize> = heapless::String<N>;

/// Formats `value` into a fixed-size string; `N` must hold its longest form.
fn text<const N: usize>(value: impl Display) -> Text<N> {
    let mut s = Text::new();
    let _ = write!(s, "{value}");
    s
}

/// The body of `GET /status`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct StatusBody<'a> {
    version: &'a str,
    uptime_ms: u64,
    hostname: &'a str,
    mac: Text<17>,
    link: LinkBody,
    ipv4: Option<Ipv4Body>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LinkBody {
    up: bool,
    speed_mbps: Option<u16>,
    duplex: Option<&'static str>,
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
            version: board.version,
            uptime_ms: board.uptime_ms,
            hostname: board.identity.hostname.as_str(),
            mac: text(board.identity.mac),
            link: LinkBody::from(board.link),
            ipv4: board.ipv4.map(Ipv4Body::from),
        }
    }
}

impl From<LinkStatus> for LinkBody {
    fn from(link: LinkStatus) -> Self {
        match link {
            LinkStatus::Down => Self { up: false, speed_mbps: None, duplex: None },
            LinkStatus::Up { speed, duplex } => Self {
                up: true,
                speed_mbps: Some(speed.mbps()),
                duplex: Some(match duplex {
                    Duplex::Half => "half",
                    Duplex::Full => "full",
                }),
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
    use crate::net::{Identity, Speed};

    const CAP: usize = 1024;

    fn identity() -> Identity {
        Identity::from_base_mac([0x24, 0x0a, 0xc4, 0x12, 0x34, 0x56])
    }

    fn board(identity: &Identity) -> BoardStatus<'_> {
        BoardStatus {
            version: "0.1.0",
            uptime_ms: 12_345,
            identity,
            link: LinkStatus::Up { speed: Speed::Mbps100, duplex: Duplex::Full },
            ipv4: Some(Ipv4Config {
                address: Ipv4Addr::new(192, 168, 1, 50),
                prefix_len: 24,
                gateway: Some(Ipv4Addr::new(192, 168, 1, 1)),
            }),
        }
    }

    /// Serves `request` and splits the reply into head and body.
    fn exchange(request: &[u8], board: &BoardStatus<'_>) -> (String, String) {
        let mut out = [0u8; 1024];
        let Served::Reply(n) = serve(request, CAP, board, &mut out) else { panic!("no reply") };
        let reply = core::str::from_utf8(&out[..n]).unwrap();
        let (head, body) = reply.split_once("\r\n\r\n").unwrap();
        (head.to_owned(), body.to_owned())
    }

    #[test]
    fn status() {
        let id = identity();
        let (head, body) = exchange(b"GET /status HTTP/1.1\r\nHost: x\r\n\r\n", &board(&id));
        assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
        assert_eq!(
            body,
            r#"{"version":"0.1.0","uptimeMs":12345,"hostname":"irdra-123459","mac":"24:0a:c4:12:34:59","#.to_owned()
                + r#""link":{"up":true,"speedMbps":100,"duplex":"full"},"#
                + r#""ipv4":{"address":"192.168.1.50","prefixLen":24,"gateway":"192.168.1.1"}}"#
        );
    }

    #[test]
    fn status_without_link_and_address() {
        let id = identity();
        let board = BoardStatus { link: LinkStatus::Down, ipv4: None, ..board(&id) };
        let (_, body) = exchange(b"GET /status HTTP/1.1\r\n\r\n", &board);
        assert!(body.ends_with(r#""link":{"up":false,"speedMbps":null,"duplex":null},"ipv4":null}"#), "{body}");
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
        let id = identity();
        let mut out = [0u8; 1024];
        assert_eq!(serve(b"GET /status HTTP/1.1\r\n", CAP, &board(&id), &mut out), Served::NeedMore);
    }

    #[test]
    fn output_too_small_for_status_falls_back_to_500() {
        let id = identity();
        let mut out = [0u8; 160];
        let Served::Reply(n) = serve(b"GET /status HTTP/1.1\r\n\r\n", CAP, &board(&id), &mut out) else {
            panic!("no reply")
        };
        assert!(out[..n].starts_with(b"HTTP/1.1 500 "));
    }

    #[test]
    fn output_too_small_for_anything_aborts() {
        let id = identity();
        let mut out = [0u8; 16];
        assert_eq!(serve(b"GET /status HTTP/1.1\r\n\r\n", CAP, &board(&id), &mut out), Served::Abort);
    }

    fn served<'a>(request: &'a [u8], out: &mut [u8]) -> Served<'a> {
        let id = identity();
        serve(request, CAP, &board(&id), out)
    }

    fn reply_text(served: Served<'_>, out: &[u8]) -> String {
        let Served::Reply(n) = served else { panic!("no reply: {served:?}") };
        String::from_utf8(out[..n].to_vec()).unwrap()
    }

    #[test]
    fn channel_routes_become_actions() {
        let mut out = [0u8; 1024];
        let request = b"POST /channels/15/send HTTP/1.1\r\nContent-Length: 2\r\n\r\n{}";
        assert_eq!(served(request, &mut out), Served::Send { lane: Channel::try_from(15).unwrap(), body: b"{}" });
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
        let reply = reply_text(reply_lane_full(&mut out), &out);
        assert!(reply.starts_with("HTTP/1.1 503 "), "{reply}");
        let reply = reply_text(reply_cancelled(2, &mut out), &out);
        assert!(reply.ends_with(r#"{"ok":true,"cancelled":2}"#), "{reply}");
    }
}
