//! The subset of HTTP/1.1 the board speaks: one request per connection, a body only with
//! `Content-Length`, the whole request held in one fixed buffer.
//!
//! Parsing is a pipeline: find the end of the head, parse the request line, fold the headers into
//! the body length, check it fits, slice the body. Each step returns `Result<_, HttpError>`, and
//! the first error is the response to send.

use core::fmt::Write;

use crate::text::SliceWriter;

/// An HTTP status the board answers with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Ok,
    BadRequest,
    NotFound,
    MethodNotAllowed,
    PayloadTooLarge,
    HeadersTooLarge,
    InternalError,
    NotImplemented,
    ServiceUnavailable,
    VersionNotSupported,
}

impl Status {
    pub fn code(self) -> u16 {
        match self {
            Self::Ok => 200,
            Self::BadRequest => 400,
            Self::NotFound => 404,
            Self::MethodNotAllowed => 405,
            Self::PayloadTooLarge => 413,
            Self::HeadersTooLarge => 431,
            Self::InternalError => 500,
            Self::NotImplemented => 501,
            Self::ServiceUnavailable => 503,
            Self::VersionNotSupported => 505,
        }
    }

    pub fn reason(self) -> &'static str {
        match self {
            Self::Ok => "OK",
            Self::BadRequest => "Bad Request",
            Self::NotFound => "Not Found",
            Self::MethodNotAllowed => "Method Not Allowed",
            Self::PayloadTooLarge => "Payload Too Large",
            Self::HeadersTooLarge => "Request Header Fields Too Large",
            Self::InternalError => "Internal Server Error",
            Self::NotImplemented => "Not Implemented",
            Self::ServiceUnavailable => "Service Unavailable",
            Self::VersionNotSupported => "HTTP Version Not Supported",
        }
    }
}

/// Why a request cannot be served; each maps to one response.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HttpError {
    BadRequest(&'static str),
    NotFound,
    MethodNotAllowed {
        allow: &'static str,
    },
    PayloadTooLarge,
    HeadersTooLarge,
    NotImplemented(&'static str),
    /// Nothing is wrong with the request, but the board has no room for it now.
    Unavailable(&'static str),
    VersionNotSupported,
    /// The response did not fit in the output buffer.
    ResponseTooLarge,
    /// The board failed to do what the request asked: a bug, not a bad request.
    Internal(&'static str),
}

impl HttpError {
    pub fn status(self) -> Status {
        match self {
            Self::BadRequest(_) => Status::BadRequest,
            Self::NotFound => Status::NotFound,
            Self::MethodNotAllowed { .. } => Status::MethodNotAllowed,
            Self::PayloadTooLarge => Status::PayloadTooLarge,
            Self::HeadersTooLarge => Status::HeadersTooLarge,
            Self::NotImplemented(_) => Status::NotImplemented,
            Self::Unavailable(_) => Status::ServiceUnavailable,
            Self::VersionNotSupported => Status::VersionNotSupported,
            Self::ResponseTooLarge | Self::Internal(_) => Status::InternalError,
        }
    }

    /// The message put in the error body.
    pub fn message(self) -> &'static str {
        match self {
            Self::BadRequest(why) | Self::NotImplemented(why) | Self::Unavailable(why) | Self::Internal(why) => why,
            Self::NotFound => "no such resource",
            Self::MethodNotAllowed { .. } => "method not allowed on this resource",
            Self::PayloadTooLarge => "request body too large",
            Self::HeadersTooLarge => "request head too large",
            Self::VersionNotSupported => "only HTTP/1.0 and HTTP/1.1 are supported",
            Self::ResponseTooLarge => "response too large",
        }
    }

    /// The `Allow` header to send with the error, if any.
    pub fn allow(self) -> Option<&'static str> {
        match self {
            Self::MethodNotAllowed { allow } => Some(allow),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
}

/// A complete request, borrowed from the receive buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Request<'a> {
    pub method: Method,
    pub path: &'a str,
    pub query: Option<&'a str>,
    pub body: &'a [u8],
}

/// The largest request the board takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Bytes by which the head must be over.
    pub head: usize,
    /// Head and body.
    pub total: usize,
}

/// The result of parsing what has been received so far.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Parsed<'a> {
    /// Valid so far; read more bytes and parse again. The request takes `size` bytes in all, or at
    /// least that many while its head is not over.
    Incomplete {
        size: usize,
    },
    Complete(Request<'a>),
}

const HEAD_END: &[u8] = b"\r\n\r\n";

/// Parses the bytes received so far.
///
/// Requests over the `limits` are refused as soon as that is known, so a buffer of `limits.head`
/// bytes always has room for the rest of a head, and the size of the request is known before its
/// body needs a larger one.
pub fn parse_request(received: &[u8], limits: Limits) -> Result<Parsed<'_>, HttpError> {
    let Some(head_len) = find(received, HEAD_END).map(|at| at + HEAD_END.len()) else {
        return if received.len() >= limits.head {
            Err(HttpError::HeadersTooLarge)
        } else {
            Ok(Parsed::Incomplete { size: received.len() + 1 })
        };
    };
    let head = core::str::from_utf8(&received[..head_len - HEAD_END.len()])
        .map_err(|_| HttpError::BadRequest("request head is not UTF-8"))?;
    let mut lines = head.split("\r\n");
    let (method, path, query) = parse_request_line(lines.next().unwrap_or_default())?;
    let body_len = lines.try_fold(None, |len, line| parse_header(line).and_then(|h| body_length(len, h)))?;
    let total =
        head_len.checked_add(body_len.unwrap_or(0)).filter(|&t| t <= limits.total).ok_or(HttpError::PayloadTooLarge)?;
    Ok(match received.get(head_len..total) {
        Some(body) if received.len() == total => Parsed::Complete(Request { method, path, query, body }),
        Some(_) => return Err(HttpError::BadRequest("data after the request body")),
        None => Parsed::Incomplete { size: total },
    })
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// `METHOD /path[?query] HTTP/1.x`
fn parse_request_line(line: &str) -> Result<(Method, &str, Option<&str>), HttpError> {
    let mut parts = line.split(' ');
    let (Some(method), Some(target), Some(version), None) = (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(HttpError::BadRequest("malformed request line"));
    };
    let method = parse_method(method)?;
    parse_version(version)?;
    if !target.starts_with('/') {
        return Err(HttpError::BadRequest("target must be a path"));
    }
    let (path, query) = target.split_once('?').map_or((target, None), |(p, q)| (p, Some(q)));
    Ok((method, path, query))
}

fn parse_method(method: &str) -> Result<Method, HttpError> {
    match method {
        "GET" => Ok(Method::Get),
        "POST" => Ok(Method::Post),
        m if !m.is_empty() && m.bytes().all(|b| b.is_ascii_uppercase()) => {
            Err(HttpError::NotImplemented("method not implemented"))
        }
        _ => Err(HttpError::BadRequest("malformed method")),
    }
}

fn parse_version(version: &str) -> Result<(), HttpError> {
    match version {
        "HTTP/1.1" | "HTTP/1.0" => Ok(()),
        v if v.starts_with("HTTP/") => Err(HttpError::VersionNotSupported),
        _ => Err(HttpError::BadRequest("malformed HTTP version")),
    }
}

/// The headers that matter to the parser; all others are skipped.
#[derive(Debug, PartialEq, Eq)]
enum Header {
    ContentLength(usize),
    TransferEncoding,
    Other,
}

fn parse_header(line: &str) -> Result<Header, HttpError> {
    let (name, value) = line.split_once(':').ok_or(HttpError::BadRequest("malformed header"))?;
    if name.is_empty() || name.bytes().any(|b| b.is_ascii_whitespace()) {
        return Err(HttpError::BadRequest("malformed header name"));
    }
    let value = value.trim();
    Ok(if name.eq_ignore_ascii_case("content-length") {
        let len = value
            .bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| value.parse().ok())
            .flatten()
            .ok_or(HttpError::BadRequest("invalid Content-Length"))?;
        Header::ContentLength(len)
    } else if name.eq_ignore_ascii_case("transfer-encoding") {
        Header::TransferEncoding
    } else {
        Header::Other
    })
}

/// Folds one header into the body length found so far.
fn body_length(found: Option<usize>, header: Header) -> Result<Option<usize>, HttpError> {
    match (found, header) {
        (_, Header::TransferEncoding) => Err(HttpError::NotImplemented("Transfer-Encoding is not supported")),
        (Some(a), Header::ContentLength(b)) if a != b => Err(HttpError::BadRequest("conflicting Content-Length")),
        (_, Header::ContentLength(len)) => Ok(Some(len)),
        (found, Header::Other) => Ok(found),
    }
}

/// A response: always JSON, always closing the connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Response<'a> {
    pub status: Status,
    pub allow: Option<&'static str>,
    pub body: &'a [u8],
}

/// Writes `response`, head and body, into `out`; returns the number of bytes written.
pub fn render(response: &Response<'_>, out: &mut [u8]) -> Result<usize, HttpError> {
    let head = render_head(response.status, response.allow, response.body.len(), out)?;
    let body = out.get_mut(head..head + response.body.len()).ok_or(HttpError::ResponseTooLarge)?;
    body.copy_from_slice(response.body);
    Ok(head + response.body.len())
}

/// Writes the head of a response whose JSON body of `body_len` bytes is sent separately, for
/// bodies larger than `out`; returns the number of bytes written.
pub fn render_head(
    status: Status,
    allow: Option<&'static str>,
    body_len: usize,
    out: &mut [u8],
) -> Result<usize, HttpError> {
    let mut w = SliceWriter::new(out);
    write!(w, "HTTP/1.1 {} {}\r\n", status.code(), status.reason())
        .and_then(|()| match allow {
            Some(allow) => write!(w, "Allow: {allow}\r\n"),
            None => Ok(()),
        })
        .and_then(|()| {
            write!(w, "Content-Type: application/json\r\nContent-Length: {body_len}\r\nConnection: close\r\n\r\n")
        })
        .map_err(|_| HttpError::ResponseTooLarge)?;
    Ok(w.len())
}

/// Whether `response`, as rendered here, has an error status.
pub fn is_error(response: &[u8]) -> bool {
    response.get("HTTP/1.1 ".len()).is_some_and(|&class| class >= b'4')
}

/// Writes the head of a `200` reply of `content_type` without a length: it lasts until either side
/// closes the connection, as a stream of server-sent events does. Returns the number of bytes
/// written.
pub fn render_stream_head(content_type: &str, out: &mut [u8]) -> Result<usize, HttpError> {
    let mut w = SliceWriter::new(out);
    write!(
        w,
        "HTTP/1.1 {} {}\r\nContent-Type: {content_type}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        Status::Ok.code(),
        Status::Ok.reason()
    )
    .map_err(|_| HttpError::ResponseTooLarge)?;
    Ok(w.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMITS: Limits = Limits { head: 256, total: 512 };

    fn parse(bytes: &[u8]) -> Result<Parsed<'_>, HttpError> {
        parse_request(bytes, LIMITS)
    }

    fn complete(bytes: &[u8]) -> Request<'_> {
        match parse(bytes) {
            Ok(Parsed::Complete(req)) => req,
            other => panic!("expected a complete request, got {other:?}"),
        }
    }

    #[test]
    fn errors_are_told_from_the_rendered_response() {
        let mut out = [0u8; 256];
        for (status, error) in [(Status::Ok, false), (Status::BadRequest, true), (Status::ServiceUnavailable, true)] {
            let n = render(&Response { status, allow: None, body: b"{}" }, &mut out).unwrap();
            assert_eq!(is_error(&out[..n]), error, "{status:?}");
        }
        assert!(!is_error(b""));
    }

    #[test]
    fn get_without_body() {
        let req = complete(b"GET /status HTTP/1.1\r\nHost: irdra\r\nAccept: */*\r\n\r\n");
        assert_eq!(req, Request { method: Method::Get, path: "/status", query: None, body: b"" });
    }

    #[test]
    fn query_is_split_from_the_path() {
        let req = complete(b"POST /learn?timeoutMs=500 HTTP/1.0\r\n\r\n");
        assert_eq!((req.method, req.path, req.query), (Method::Post, "/learn", Some("timeoutMs=500")));
    }

    #[test]
    fn post_with_body() {
        let req = complete(b"POST /x HTTP/1.1\r\ncontent-LENGTH: 4\r\n\r\nabcd");
        assert_eq!(req.body, b"abcd");
    }

    #[test]
    fn incomplete_until_head_and_body_arrive() {
        let full = b"POST /x HTTP/1.1\r\nContent-Length: 4\r\n\r\nabcd";
        for cut in 0..full.len() {
            // The size is known once the head is over.
            let size = if cut < full.len() - 4 { cut + 1 } else { full.len() };
            assert_eq!(parse(&full[..cut]), Ok(Parsed::Incomplete { size }), "cut at {cut}");
        }
        assert!(matches!(parse(full), Ok(Parsed::Complete(_))));
    }

    #[test]
    fn head_filling_the_buffer_is_too_large() {
        let head = [b'a'; LIMITS.head];
        assert_eq!(parse(&head), Err(HttpError::HeadersTooLarge));
    }

    #[test]
    fn body_that_cannot_fit_is_refused_before_it_arrives() {
        assert_eq!(parse(b"POST /x HTTP/1.1\r\nContent-Length: 1000\r\n\r\n"), Err(HttpError::PayloadTooLarge));
        assert_eq!(
            parse(b"POST /x HTTP/1.1\r\nContent-Length: 99999999999999999999\r\n\r\n"),
            Err(HttpError::BadRequest("invalid Content-Length"))
        );
    }

    #[test]
    fn a_body_may_outgrow_the_buffer_of_the_head() {
        let head = b"POST /x HTTP/1.1\r\nContent-Length: 400\r\n\r\n";
        assert_eq!(parse(head), Ok(Parsed::Incomplete { size: head.len() + 400 }));
        let request = [&head[..], &[b'z'; 400]].concat();
        assert_eq!(complete(&request).body.len(), 400);
    }

    #[test]
    fn data_after_the_body_is_refused() {
        assert_eq!(
            parse(b"GET /x HTTP/1.1\r\n\r\nGET /y HTTP/1.1\r\n\r\n"),
            Err(HttpError::BadRequest("data after the request body"))
        );
    }

    #[test]
    fn malformed_requests() {
        let cases: &[(&[u8], HttpError)] = &[
            (b"GET /x\r\n\r\n", HttpError::BadRequest("malformed request line")),
            (b"GET  /x HTTP/1.1\r\n\r\n", HttpError::BadRequest("malformed request line")),
            (b"get /x HTTP/1.1\r\n\r\n", HttpError::BadRequest("malformed method")),
            (b"DELETE /x HTTP/1.1\r\n\r\n", HttpError::NotImplemented("method not implemented")),
            (b"GET /x HTTP/2\r\n\r\n", HttpError::VersionNotSupported),
            (b"GET /x FTP\r\n\r\n", HttpError::BadRequest("malformed HTTP version")),
            (b"GET http://a/x HTTP/1.1\r\n\r\n", HttpError::BadRequest("target must be a path")),
            (b"GET /x HTTP/1.1\r\nnocolon\r\n\r\n", HttpError::BadRequest("malformed header")),
            (b"GET /x HTTP/1.1\r\nBad Name: 1\r\n\r\n", HttpError::BadRequest("malformed header name")),
            (b"GET /x HTTP/1.1\r\nContent-Length: -1\r\n\r\n", HttpError::BadRequest("invalid Content-Length")),
            (b"GET /x HTTP/1.1\r\nContent-Length: +1\r\n\r\n", HttpError::BadRequest("invalid Content-Length")),
            (
                b"GET /x HTTP/1.1\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\n",
                HttpError::BadRequest("conflicting Content-Length"),
            ),
            (
                b"POST /x HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n",
                HttpError::NotImplemented("Transfer-Encoding is not supported"),
            ),
            (b"GET /\xff HTTP/1.1\r\n\r\n", HttpError::BadRequest("request head is not UTF-8")),
        ];
        for (bytes, error) in cases {
            assert_eq!(parse(bytes), Err(*error), "{}", String::from_utf8_lossy(bytes));
        }
    }

    #[test]
    fn repeated_equal_content_length_is_accepted() {
        let req = complete(b"POST /x HTTP/1.1\r\nContent-Length: 1\r\nContent-Length: 1\r\n\r\nz");
        assert_eq!(req.body, b"z");
    }

    #[test]
    fn renders_head_and_body() {
        let mut out = [0u8; 256];
        let n = render(&Response { status: Status::Ok, allow: None, body: b"{}" }, &mut out).unwrap();
        assert_eq!(
            core::str::from_utf8(&out[..n]).unwrap(),
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}"
        );
    }

    #[test]
    fn renders_allow_header() {
        let mut out = [0u8; 256];
        let response = Response { status: Status::MethodNotAllowed, allow: Some("GET"), body: b"" };
        let n = render(&response, &mut out).unwrap();
        assert!(
            core::str::from_utf8(&out[..n]).unwrap().starts_with("HTTP/1.1 405 Method Not Allowed\r\nAllow: GET\r\n")
        );
    }

    #[test]
    fn render_refuses_to_truncate() {
        let mut out = [0u8; 40];
        let response = Response { status: Status::Ok, allow: None, body: b"{}" };
        assert_eq!(render(&response, &mut out), Err(HttpError::ResponseTooLarge));
    }
}
