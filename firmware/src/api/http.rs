//! The HTTP server: [`HTTP_WORKERS`](arbiter::HTTP_WORKERS) workers, one TCP socket each, request bytes into
//! `irdra_core::api::serve`, its reply back out. A send request goes to the queue, and its worker
//! waits for the job to end; `/learn` and `/events` wait for the learner's key presses; `/logs`
//! copies the journal out.

use embassy_futures::select::{Either, select};
use embassy_net::Stack;
use embassy_net::tcp::{self, TcpSocket};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::mutex::Mutex;
use embassy_time::{Duration, Instant, with_timeout};
use irdra_core::Channel;
use irdra_core::api::http::{self, HttpError, Limits};
use irdra_core::api::status::{BoardStatus, ResetReason};
use irdra_core::api::{self, Served};
use irdra_core::jobs::sched::{LANES, Outcome};
use irdra_core::jobs::send::Id;
use irdra_core::net::Identity;
use irdra_core::net::settings::Settings;
use irdra_core::net::wifi::WifiNetwork;
use log::{info, warn};

use crate::VERSION;
use crate::ir::arbiter::{self, Client};
use crate::ir::learn::{self, LEARNED, Subscription};
use crate::net::{ipv4_config, link_status};
use crate::sys::{counters, journal};

pub const HTTP_PORT: u16 = 80;
/// A client from which nothing comes for this long while its request is incomplete is dropped, so
/// it cannot hold a worker.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// So is one that does not acknowledge a reply for this long, and a large request must arrive
/// whole within it.
///
/// smoltcp aborts a connection once its timeout passes without a packet from the client, whether
/// or not data is waiting to be acknowledged (`TcpSocket::timed_out`, checked on every dispatch).
/// So the timeout is off while the board works on a request (a long job, a learn waiting for a
/// key), and back on as the reply starts: writing to an empty buffer restarts its clock.
const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
/// A comment goes out on an event stream silent for this long. A client that does not acknowledge
/// it within `HTTP_TIMEOUT` is dropped.
const EVENTS_KEEP_ALIVE_PERIOD: Duration = Duration::from_secs(15);
/// TCP receive and transmit buffers of each worker's socket.
const SOCKET_BUFFER: usize = 1024;
/// Request buffer of each worker, for the head and the bodies that fit after it.
const REQUEST_BUFFER: usize = 1024;
/// The buffer for larger requests, shared: room for any raw key (two frames of 512 durations of up
/// to five digits, and its head) or a sequence of shorter ones.
pub const LARGE_REQUEST_BUFFER: usize = 8 * 1024;
const REQUEST_LIMITS: Limits = Limits { head: REQUEST_BUFFER, total: LARGE_REQUEST_BUFFER };
/// How long a request waits for the shared buffer, held only while a body arrives and is parsed.
const LARGE_REQUEST_WAIT: Duration = Duration::from_secs(5);
/// Largest response, head and body.
const RESPONSE_MAX: usize = 1024;

/// The memory of one worker, in a static pool so that it is counted at link time instead of
/// hiding in the task futures. Only byte arrays: all zero bytes are a valid `Buffers`.
pub struct Buffers {
    rx: [u8; SOCKET_BUFFER],
    tx: [u8; SOCKET_BUFFER],
    request: [u8; REQUEST_BUFFER],
    response: [u8; RESPONSE_MAX],
}

/// The shared buffer for larger requests.
pub type LargeRequestLock = Mutex<CriticalSectionRawMutex, &'static mut [u8; LARGE_REQUEST_BUFFER]>;

/// What does not change until the next boot.
#[derive(Clone, Copy)]
pub struct About {
    pub identity: &'static Identity,
    pub last_reset: ResetReason,
    pub settings: &'static Settings,
}

/// What `/status` reports on.
#[derive(Clone, Copy)]
struct Board {
    stack: Stack<'static>,
    about: About,
}

impl Board {
    async fn reply_status(self, response: &mut [u8]) -> Served<'static> {
        let queued = arbiter::depths().await;
        api::reply_status(&self.status(queued), response)
    }

    fn status(self, queued: [u8; LANES]) -> BoardStatus<'static> {
        BoardStatus {
            version: VERSION,
            uptime_ms: Instant::now().as_millis(),
            last_reset: self.about.last_reset,
            identity: self.about.identity,
            link: link_status(),
            ssid: self.about.settings.wifi.as_ref().filter(|_| cfg!(feature = "wifi")).map(WifiNetwork::ssid),
            ipv4: self.stack.config_v4().as_ref().map(ipv4_config),
            queued,
            counters: counters::read(),
        }
    }
}

/// What a worker works with, besides its buffers.
pub struct Worker {
    board: Board,
    large: &'static LargeRequestLock,
    client: Client,
}

impl Worker {
    pub fn new(stack: Stack<'static>, about: About, large: &'static LargeRequestLock, client: Client) -> Self {
        Self { board: Board { stack, about }, large, client }
    }
}

/// Serves one client after another, forever.
pub async fn run(mut worker: Worker, buffers: &'static mut Buffers) -> ! {
    loop {
        connection(&mut worker, buffers).await;
    }
}

/// Waits for a client, serves its request and hangs up.
async fn connection(worker: &mut Worker, buffers: &mut Buffers) {
    let Buffers { rx, tx, request, response } = buffers;
    let mut socket = TcpSocket::new(worker.board.stack, rx, tx);
    socket.set_timeout(Some(HTTP_TIMEOUT));
    if let Err(e) = socket.accept(HTTP_PORT).await {
        log_accept_failed(e);
        return;
    }
    if let Err(e) = exchange(&mut socket, request, response, worker).await {
        log_dropped(e);
    }
    hang_up(&mut socket).await;
}

// The logging is kept out of the tasks: each log line's formatting temporaries count towards the
// stack frame of the function it is written in.
fn log_accept_failed(e: tcp::AcceptError) {
    warn!("HTTP accept failed: {e:?}");
}

fn log_dropped(e: ConnError) {
    info!("HTTP connection dropped: {e:?}");
}

/// What is left to do for a request once it has been received, and its job queued if it is one.
enum Work {
    /// Send the first `n` bytes of the response.
    Reply(usize),
    /// Wait for the job to end, then reply.
    Job {
        lane: Channel,
        id: Option<Id>,
    },
    Learn {
        timeout_ms: u32,
    },
    Events,
    Logs,
    /// Hang up: the client closed before its request was complete, or no reply fits.
    Nothing,
    /// The request is larger than the buffer: receive the rest in the shared one.
    Larger,
}

impl From<Served<'static>> for Work {
    fn from(served: Served<'static>) -> Self {
        match served {
            Served::Reply(n) => Self::Reply(n),
            _ => Self::Nothing,
        }
    }
}

/// Reads one request and writes its reply; all the deciding is done by `api::serve`.
#[expect(
    clippy::large_stack_frames,
    reason = "clippy adds up every temporary of the request handling awaited here, each future \
    counted more than once, while the whole worker future is 480 bytes (`-Zprint-type-sizes`); the \
    large values (jobs, signals, presses) are all in statics"
)]
async fn exchange(
    socket: &mut TcpSocket<'_>,
    request: &mut [u8],
    response: &mut [u8],
    worker: &mut Worker,
) -> Result<(), ConnError> {
    let mut len = 0;
    let mut work = receive_request(socket, request, &mut len, response, worker).await?;
    if let Work::Larger = work {
        work = receive_large_request(socket, &request[..len], response, worker).await?;
    }
    // The work may outlast HTTP_TIMEOUT: see there. `write_all` turns it back on.
    socket.set_timeout(None);
    let len = match work {
        Work::Reply(n) => n,
        Work::Job { lane, id } => {
            let outcome = worker.client.ended().await;
            log_job(lane, id.as_deref(), outcome);
            let Served::Reply(n) = api::reply_sent(id.as_deref(), outcome, response) else { return Ok(()) };
            n
        }
        Work::Learn { timeout_ms } => return learn_reply(socket, timeout_ms, response).await,
        Work::Events => match learn::subscribe() {
            Some(subscription) => return events(socket, subscription, response).await,
            None => {
                let Served::Reply(n) = api::reply_events_full(response) else { return Ok(()) };
                n
            }
        },
        Work::Logs => return send_logs(socket, response).await,
        Work::Nothing | Work::Larger => return Ok(()),
    };
    write_reply(socket, &response[..len]).await
}

/// Writes a whole reply, and counts it if it refuses the request.
async fn write_reply(socket: &mut TcpSocket<'_>, reply: &[u8]) -> Result<(), ConnError> {
    if http::is_error(reply) {
        counters::REFUSED.add_one();
    }
    write_all(socket, reply).await.map_err(ConnError::Tcp)
}

/// Receives the rest of a request whose first bytes are `received` in the shared buffer.
async fn receive_large_request(
    socket: &mut TcpSocket<'_>,
    received: &[u8],
    response: &mut [u8],
    worker: &mut Worker,
) -> Result<Work, ConnError> {
    let Ok(mut buffer) = with_timeout(LARGE_REQUEST_WAIT, worker.large.lock()).await else {
        let busy = HttpError::Unavailable("another large request is being received, retry later");
        return Ok(api::reply_error(busy, response).into());
    };
    let mut len = copy_piece(received, &mut **buffer);
    // Bounded as a whole: a slow client must not keep the buffer from the others.
    with_timeout(HTTP_TIMEOUT, receive_request(socket, &mut **buffer, &mut len, response, worker))
        .await
        .map_err(|_| ConnError::Idle)?
}

/// Receives a request into `buffer`, where its first `len` bytes already are, and does what needs
/// the request: queueing a job.
async fn receive_request(
    socket: &mut TcpSocket<'_>,
    buffer: &mut [u8],
    len: &mut usize,
    response: &mut [u8],
    worker: &mut Worker,
) -> Result<Work, ConnError> {
    loop {
        match api::serve(&buffer[..*len], REQUEST_LIMITS, response) {
            Served::NeedMore { size } if size > buffer.len() => return Ok(Work::Larger),
            Served::NeedMore { .. } => {}
            Served::Send { lane, body } => {
                return Ok(match worker.client.send(lane, body).await {
                    Ok(id) => Work::Job { lane, id },
                    Err(e) => api::reply_send_error(&e, response).into(),
                });
            }
            Served::Cancel { lane } => {
                let jobs = arbiter::cancel(lane).await;
                log_cancelled(lane, jobs);
                return Ok(api::reply_cancelled(jobs, response).into());
            }
            Served::Learn { timeout_ms } => return Ok(Work::Learn { timeout_ms }),
            Served::Events => return Ok(Work::Events),
            Served::Logs => return Ok(Work::Logs),
            Served::Status => return Ok(worker.board.reply_status(response).await.into()),
            Served::Reply(n) => return Ok(Work::Reply(n)),
            Served::Abort => return Ok(Work::Nothing),
        }
        let n = read(socket, &mut buffer[*len..]).await?;
        if n == 0 {
            return Ok(Work::Nothing);
        }
        *len += n;
    }
}

fn log_job(lane: Channel, id: Option<&str>, outcome: Outcome) {
    let id = id.unwrap_or("-");
    let ms = |us: u64| us / 1000;
    match outcome {
        Outcome::Sent { wait_us, duration_us } => {
            info!("sent {id} on {lane}: waited {} ms, took {} ms", ms(wait_us), ms(duration_us));
        }
        Outcome::Cancelled => info!("{id} on {lane} cancelled"),
        // The arbiter logged why.
        Outcome::Failed => {}
    }
}

fn log_cancelled(lane: Channel, jobs: usize) {
    info!("cancelled {jobs} jobs on {lane}");
}

/// Serves `POST /learn`: waits for the next key press, then sends its capture.
async fn learn_reply(socket: &mut TcpSocket<'_>, timeout_ms: u32, response: &mut [u8]) -> Result<(), ConnError> {
    let after = learn::latest().await;
    let deadline = Instant::now() + Duration::from_millis(timeout_ms.into());
    let Some(seq) = learn::wait_after(after, deadline).await else {
        let Served::Reply(n) = api::reply_no_capture(timeout_ms, response) else { return Ok(()) };
        return write_all(socket, &response[..n]).await.map_err(ConnError::Tcp);
    };
    let Some(len) = LEARNED.lock().await.json(seq).map(<[u8]>::len) else { return Err(ConnError::Superseded) };
    let Ok(head) = api::capture_head(len, response) else { return Ok(()) };
    write(socket, &response[..head]).await.map_err(ConnError::Tcp)?;
    write_capture(socket, seq, response).await?;
    socket.flush().await.map_err(ConnError::Tcp)
}

/// Serves `GET /events`: sends every key press from now on, until the client leaves.
async fn events(socket: &mut TcpSocket<'_>, _subscription: Subscription, response: &mut [u8]) -> Result<(), ConnError> {
    let mut seen = learn::latest().await;
    let Ok(head) = api::events_head(response) else { return Ok(()) };
    write_all(socket, &response[..head]).await.map_err(ConnError::Tcp)?;
    loop {
        // Nothing is expected from the client until the next write: see HTTP_TIMEOUT.
        socket.set_timeout(None);
        let next = learn::wait_after(seen, Instant::now() + EVENTS_KEEP_ALIVE_PERIOD);
        match select(next, client_left(socket)).await {
            Either::First(Some(seq)) => {
                write_event(socket, seq, response).await?;
                seen = seq;
            }
            Either::First(None) => write_all(socket, api::EVENTS_KEEP_ALIVE).await.map_err(ConnError::Tcp)?,
            Either::Second(()) => return Ok(()),
        }
    }
}

/// Serves `GET /logs`: the lines the journal holds as the request arrives, oldest first.
async fn send_logs(socket: &mut TcpSocket<'_>, response: &mut [u8]) -> Result<(), ConnError> {
    let Ok(head) = api::logs_head(response) else { return Ok(()) };
    write(socket, &response[..head]).await.map_err(ConnError::Tcp)?;
    let (_, end) = journal::bounds();
    let mut sent = None;
    while let Some((seq, len)) =
        journal::after(sent).filter(|line| line.seq < end).map(|line| (line.seq, line.render(response)))
    {
        write(socket, &response[..len]).await.map_err(ConnError::Tcp)?;
        sent = Some(seq);
    }
    socket.flush().await.map_err(ConnError::Tcp)
}

/// Sends press `seq` as an event. If the press is overwritten meanwhile, the error closes the
/// connection, and the client discards the incomplete event.
async fn write_event(socket: &mut TcpSocket<'_>, seq: u32, response: &mut [u8]) -> Result<(), ConnError> {
    let Ok(head) = api::event_head(seq, response) else { return Ok(()) };
    write(socket, &response[..head]).await.map_err(ConnError::Tcp)?;
    write_capture(socket, seq, response).await?;
    write_all(socket, api::EVENT_END).await.map_err(ConnError::Tcp)
}

/// Sends the JSON of press `seq` from the learner's history, a piece at a time through
/// `response`, since it can be larger. The caller flushes.
async fn write_capture(socket: &mut TcpSocket<'_>, seq: u32, response: &mut [u8]) -> Result<(), ConnError> {
    let mut sent = 0;
    loop {
        let n = LEARNED.lock().await.json(seq).map(|json| copy_piece(&json[sent..], response));
        match n.ok_or(ConnError::Superseded)? {
            0 => return Ok(()),
            n => {
                write(socket, &response[..n]).await.map_err(ConnError::Tcp)?;
                sent += n;
            }
        }
    }
}

/// Waits for the client to close its side, or for the connection to break. Anything it sends
/// after its request is ignored.
async fn client_left(socket: &mut TcpSocket<'_>) {
    let mut sink = [0u8; 16];
    while let Ok(1..) = socket.read(&mut sink).await {}
}

/// Copies as much of `from` as fits into `to`; returns how much.
fn copy_piece(from: &[u8], to: &mut [u8]) -> usize {
    let n = from.len().min(to.len());
    to[..n].copy_from_slice(&from[..n]);
    n
}

/// Writes a reply, or the last part of one, and waits until the client has it all.
async fn write_all(socket: &mut TcpSocket<'_>, bytes: &[u8]) -> Result<(), tcp::Error> {
    write(socket, bytes).await?;
    socket.flush().await
}

/// Writes part of a reply into the socket's buffer, with the socket's timeout on.
async fn write(socket: &mut TcpSocket<'_>, mut bytes: &[u8]) -> Result<(), tcp::Error> {
    socket.set_timeout(Some(HTTP_TIMEOUT));
    while !bytes.is_empty() {
        let n = socket.write(bytes).await?;
        bytes = &bytes[n..];
    }
    Ok(())
}

/// Why a connection ended without a reply.
#[derive(Debug)]
enum ConnError {
    Tcp(tcp::Error),
    /// The client sent nothing for `REQUEST_TIMEOUT`, or a large request too slowly.
    Idle,
    /// A newer key press replaced the capture being sent.
    Superseded,
}

/// Reads what the client sent, giving up after `REQUEST_TIMEOUT` of silence.
async fn read(socket: &mut TcpSocket<'_>, buf: &mut [u8]) -> Result<usize, ConnError> {
    with_timeout(REQUEST_TIMEOUT, socket.read(buf)).await.map_err(|_| ConnError::Idle)?.map_err(ConnError::Tcp)
}

/// Closes gracefully: send FIN, let the client read the reply and close its side, then free the
/// socket. Bounded by `REQUEST_TIMEOUT` while reading and by the socket timeout while sending.
async fn hang_up(socket: &mut TcpSocket<'_>) {
    socket.close();
    let mut sink = [0u8; 64];
    while let Ok(1..) = read(socket, &mut sink).await {}
    socket.abort();
    let _ = socket.flush().await;
}
