//! The control connection: a controller keeps it open, sends jobs for every channel over it, and is
//! told how each ended. What the lines say, and all the deciding, is in `irdra_core::jobs::control` and
//! `irdra_core::jobs::queue`.
//!
//! The board serves one controller at a time, and the last to connect wins: after a radio drop the
//! old connection may look alive for long. So there are two sockets, one serving and one listening.
//!
//! Once the controller asks for them, the lines of the journal follow as they are written, from the
//! last one it saw: see `crate::sys::journal`.

use embassy_futures::select::{Either, Either4, select, select4};
use embassy_net::Stack;
use embassy_net::tcp::{Error, TcpSocket};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::mutex::Mutex;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Instant, Timer};
use irdra_core::board;
use irdra_core::jobs::control::{
    Answer, CAPTURE_END, Hello, LINE_MAX, Lines, REPLY_MAX, capture_start, hello, line_too_long, logs,
};
use log::{info, warn};

use crate::ir::arbiter;
use crate::ir::learn::{self, LEARNED};
use crate::sys::journal::{self, SERIAL_ONLY};

pub const CONTROL_PORT: u16 = 4747;

/// One serves, the other listens for the controller that will take its place.
pub const CONNECTIONS: usize = 2;

/// A controller that sends nothing for this long is gone: it pings every 5 s.
const SILENCE_MAX: Duration = Duration::from_secs(15);

/// The memory of one connection.
pub struct Buffers {
    rx: [u8; 1024],
    tx: [u8; 1024],
    reply: [u8; REPLY_MAX],
}

/// The line being received, which only the connection that serves needs.
pub type LineLock = Mutex<CriticalSectionRawMutex, &'static mut [u8; LINE_MAX]>;

/// Tells a connection that a newer one takes its place.
static REPLACED: [Signal<CriticalSectionRawMutex, ()>; CONNECTIONS] = [const { Signal::new() }; CONNECTIONS];

/// Why a connection ended.
#[derive(Debug)]
enum End {
    /// The controller closed it.
    Closed,
    Tcp(Error),
    Silent,
    LineTooLong,
    /// A newer key press replaced the capture being sent.
    Superseded,
    Replaced,
}

impl From<Error> for End {
    fn from(e: Error) -> Self {
        Self::Tcp(e)
    }
}

/// Serves connection `n` of [`CONNECTIONS`], forever.
pub async fn run(
    n: usize,
    stack: Stack<'static>,
    greeting: Hello<'static>,
    buffers: &'static mut Buffers,
    line: &'static LineLock,
) -> ! {
    let Buffers { rx, tx, reply } = buffers;
    loop {
        let mut socket = TcpSocket::new(stack, rx, tx);
        socket.set_timeout(Some(SILENCE_MAX));
        // Lines are short, and each is awaited: send them at once.
        socket.set_nagle_enabled(false);
        if let Err(e) = socket.accept(CONTROL_PORT).await {
            log_accept_failed(&e);
            continue;
        }
        REPLACED[n].reset();
        REPLACED[(n + 1) % CONNECTIONS].signal(());
        log_connected();
        let end = match select(serve(&mut socket, &greeting, reply, line), REPLACED[n].wait()).await {
            Either::First(Ok(())) => End::Closed,
            Either::First(Err(end)) => end,
            Either::Second(()) => End::Replaced,
        };
        log_ended(&end);
        if let End::Closed | End::LineTooLong = end {
            // Bounded by the socket's timeout.
            socket.close();
            let _ = socket.flush().await;
        }
        socket.abort();
        let _ = socket.flush().await;
    }
}

/// Greets the controller, then answers its lines and tells it what happens, until it leaves. May be
/// dropped at any point: a job is either queued or not, and its outcome is remembered.
#[expect(
    clippy::large_stack_frames,
    reason = "clippy adds up every future awaited here, the four of the select among them, as if all \
    were alive at once, while the whole future is 184 bytes (`-Zprint-type-sizes`); the reply and \
    the line are in statics"
)]
async fn serve(
    socket: &mut TcpSocket<'_>,
    greeting: &Hello<'_>,
    reply: &mut [u8; REPLY_MAX],
    line: &LineLock,
) -> Result<(), End> {
    // Free as soon as the connection before this one sees that it was replaced.
    let mut line = line.lock().await;
    let mut lines = Lines::new(&mut **line);
    let mut seen = learn::latest().await;
    // The last line of the journal sent, once the controller has asked for them.
    let mut journal_sent: Option<Option<u32>> = None;
    let len = hello(greeting, reply);
    write(socket, &reply[..len]).await?;
    let mut heard = Instant::now();
    loop {
        while let Some(len) = arbiter::tell(reply).await {
            log_told(&reply[..len]);
            write(socket, &reply[..len]).await?;
        }
        if let Some(sent) = &mut journal_sent {
            while let Some((seq, len)) = journal::after(*sent).map(|line| (line.seq, line.render(reply))) {
                write(socket, &reply[..len]).await?;
                *sent = Some(seq);
            }
        }
        let space = lines.space();
        if space.is_empty() {
            let len = line_too_long(reply);
            write(socket, &reply[..len]).await?;
            return Err(End::LineTooLong);
        }
        let news = select(arbiter::told(), journal::logged());
        match select4(socket.read(space), news, pressed(seen), Timer::at(heard + SILENCE_MAX)).await {
            Either4::First(received) => {
                let received = received?;
                if received == 0 {
                    return Ok(());
                }
                heard = Instant::now();
                lines.received(received);
                while let Some(line) = lines.next_line() {
                    let len = match arbiter::control(line, reply).await {
                        Answer::Reply(len) => len,
                        Answer::Logs { after } => {
                            journal_sent = Some(journal::resume(after));
                            let (first, next) = journal::bounds();
                            logs(first, next, reply)
                        }
                    };
                    write(socket, &reply[..len]).await?;
                }
            }
            // Told, and sent, at the top of the loop.
            Either4::Second(_) => {}
            Either4::Third(seq) => {
                write_capture(socket, seq, reply).await?;
                seen = seq;
            }
            Either4::Fourth(()) => return Err(End::Silent),
        }
    }
}

/// Waits for a key press after `seen`; forever on a board without receivers.
async fn pressed(seen: u32) -> u32 {
    if board::RECEIVERS {
        while let Some(deadline) = Instant::now().checked_add(SILENCE_MAX) {
            if let Some(seq) = learn::wait_after(seen, deadline).await {
                return seq;
            }
        }
    }
    core::future::pending().await
}

/// Sends press `seq`, a piece at a time through `piece`, since it can be larger. If the press is
/// overwritten meanwhile the line cannot be finished, and the error closes the connection.
async fn write_capture(socket: &mut TcpSocket<'_>, seq: u32, piece: &mut [u8]) -> Result<(), End> {
    let len = capture_start(seq, piece);
    write(socket, &piece[..len]).await?;
    let mut sent = 0;
    loop {
        let copied = LEARNED.lock().await.json(seq).map(|json| {
            let rest = &json[sent..];
            let len = rest.len().min(piece.len());
            piece[..len].copy_from_slice(&rest[..len]);
            len
        });
        match copied.ok_or(End::Superseded)? {
            0 => break,
            len => {
                write(socket, &piece[..len]).await?;
                sent += len;
            }
        }
    }
    write(socket, CAPTURE_END).await
}

async fn write(socket: &mut TcpSocket<'_>, mut bytes: &[u8]) -> Result<(), End> {
    while !bytes.is_empty() {
        let n = socket.write(bytes).await?;
        bytes = &bytes[n..];
    }
    Ok(())
}

// The logging is kept out of the async functions: its temporaries count towards their stack frames.
fn log_accept_failed(e: &embassy_net::tcp::AcceptError) {
    warn!("control accept failed: {e:?}");
}

fn log_connected() {
    info!("controller connected");
}

fn log_ended(end: &End) {
    info!("controller connection ended: {end:?}");
}

/// On the serial console only: the controller has the line already.
fn log_told(line: &[u8]) {
    info!(target: SERIAL_ONLY, "{}", core::str::from_utf8(line).unwrap_or_default().trim_end());
}
