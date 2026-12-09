//! The HTTP API: routes, JSON bodies, and [`serve`], the whole request-to-response function.
//!
//! The firmware feeds `serve` the bytes received on a connection and a snapshot of the board, and
//! writes back whatever it returns; it knows nothing of routes or JSON.

use core::fmt::{Display, Write};

use serde::Serialize;

use crate::http::{self, HttpError, Method, Parsed, Request, Response, Status};
use crate::net::{Duplex, Ipv4Config, LinkStatus};
use crate::status::BoardStatus;

/// Largest JSON body the board produces.
pub const BODY_MAX: usize = 512;

/// What the board can do for a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    Status,
}

/// Maps a request to the route that serves it.
pub fn route(request: &Request<'_>) -> Result<Route, HttpError> {
    match (request.path, request.method) {
        ("/status", Method::Get) => Ok(Route::Status),
        ("/status", _) => Err(HttpError::MethodNotAllowed { allow: "GET" }),
        _ => Err(HttpError::NotFound),
    }
}

/// What to do with a connection after the bytes received so far.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Served {
    /// The request is valid so far but incomplete: read more and call `serve` again.
    NeedMore,
    /// Send the first `n` bytes of the output buffer, then close.
    Reply(usize),
    /// Not even an error response fits in the output buffer: close without replying.
    Abort,
}

/// Serves the bytes `received` so far on a connection, out of a receive buffer of `capacity`
/// bytes, writing any response into `out`.
pub fn serve(received: &[u8], capacity: usize, board: &BoardStatus<'_>, out: &mut [u8]) -> Served {
    let answer = match http::parse_request(received, capacity) {
        Ok(Parsed::Incomplete) => return Served::NeedMore,
        Ok(Parsed::Complete(request)) => answer(&request, board, out),
        Err(error) => Err(error),
    };
    match answer.or_else(|error| answer_error(error, out)) {
        Ok(n) => Served::Reply(n),
        Err(_) => Served::Abort,
    }
}

fn answer(request: &Request<'_>, board: &BoardStatus<'_>, out: &mut [u8]) -> Result<usize, HttpError> {
    let mut body = [0u8; BODY_MAX];
    let len = match route(request)? {
        Route::Status => to_json(&StatusBody::from(board), &mut body)?,
    };
    http::render(&Response { status: Status::Ok, allow: None, body: &body[..len] }, out)
}

fn answer_error(error: HttpError, out: &mut [u8]) -> Result<usize, HttpError> {
    let mut body = [0u8; BODY_MAX];
    let len = to_json(&ErrorBody { ok: false, error: error.message() }, &mut body)?;
    http::render(&Response { status: error.status(), allow: error.allow(), body: &body[..len] }, out)
}

fn to_json(value: &impl Serialize, buf: &mut [u8]) -> Result<usize, HttpError> {
    serde_json_core::to_slice(value, buf).map_err(|_| HttpError::ResponseTooLarge)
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
}
