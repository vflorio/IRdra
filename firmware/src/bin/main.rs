//! IRdra firmware: Ethernet with DHCP, the HTTP API, the IR transmitter and the serial bench
//! console.
//!
//! Every decision is made in `irdra-core`; the tasks here only move bytes:
//!
//! - `console`: UART bytes into the line editor, commands onto the transmitter and the learner;
//! - `receiver`: the RMT's bursts from the TSOP and the PCNT's carrier pulses, to the learner;
//! - `learner`: bursts into key presses, each decoded, logged and kept for `/learn` and
//!   `/events`;
//! - `net_runner`: the embassy-net stack over the EMAC;
//! - `net_watch`: logs the DHCP address as it comes and goes;
//! - `http_worker`, [`HTTP_WORKERS`] of them: one TCP socket each, request bytes into
//!   `api::serve`, its reply back out; a send request is transmitted by the worker itself, while
//!   it holds the transmitter.

#![no_std]
#![no_main]
#![deny(
    clippy::mem_forget,
    reason = "mem::forget is generally not safe to do with esp_hal types, especially those \
    holding buffers for the duration of a data transfer."
)]
#![deny(clippy::large_stack_frames)]

use core::mem::MaybeUninit;
use core::sync::atomic::{AtomicBool, Ordering};

use embassy_executor::Spawner;
use embassy_futures::select::{Either, select};
use embassy_net::tcp::{self, TcpSocket};
use embassy_net::{DhcpConfig, Runner, StackResources, StaticConfigV4};
use embassy_time::{Duration, Instant, with_timeout};
use esp_backtrace as _;
use esp_hal::Async;
use esp_hal::clock::CpuClock;
use esp_hal::efuse;
use esp_hal::ethernet::clock::ApllClock;
use esp_hal::ethernet::{Ethernet, EthernetDmaStorage, RmiiPinBundle};
use esp_hal::gpio::{Level, Output, OutputConfig};
use esp_hal::pcnt::Pcnt;
use esp_hal::peripherals::Peripherals;
use esp_hal::rmt::{PulseCode, Rmt};
use esp_hal::rng::Rng;
use esp_hal::time::Rate;
use esp_hal::timer::timg::TimerGroup;
use esp_hal::uart::{self, Uart};
use esp_println::{print, println};
use irdra::Mux;
use irdra::learn::{self, LEARNED};
use irdra::net::SoftTxChecksums;
use irdra::phy::{self, BoardPhy};
use irdra::rx::{self, Receiver};
use irdra::tx::{RawPoolLock, Transmitter, TxError, TxLock, TxMemory};
use irdra_core::api::{self, Served};
use irdra_core::capture::Grouper;
use irdra_core::console::{Command, CommandError, Edit, LOOPBACK_USAGE, Line, LineEditor, SEND_USAGE, parse_command};
use irdra_core::history::History;
use irdra_core::http::HttpError;
use irdra_core::key::RawPool;
use irdra_core::loopback::{self, Mismatch, Seen};
use irdra_core::net::{Identity, Ipv4Config};
use irdra_core::sched::Outcome;
use irdra_core::status::BoardStatus;
use irdra_core::{Channel, Code};
use log::{error, info, warn};
use static_cell::{ConstStaticCell, StaticCell};

esp_bootloader_esp_idf::esp_app_desc!();

const VERSION: &str = env!("CARGO_PKG_VERSION");

const HTTP_PORT: u16 = 80;
/// Connections served at once: 16 waiting senders, plus status, learning and events.
const HTTP_WORKERS: usize = 20;
/// A client silent for this long is dropped, so it cannot hold a worker: enforced around every
/// read, and as the socket's timeout while a reply is written.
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
/// Largest request, head and body.
const REQUEST_MAX: usize = 1024;
/// Largest response, head and body.
const RESPONSE_MAX: usize = 1024;
/// Sockets in the stack: one per HTTP worker, plus DHCP.
const SOCKETS: usize = HTTP_WORKERS + 1;

type Eth = SoftTxChecksums<Ethernet<'static, Async, BoardPhy>>;
type Stack = embassy_net::Stack<'static>;

static IDENTITY: StaticCell<Identity> = StaticCell::new();
/// DMA descriptors and buffers (about 18 KiB), built in place rather than on the stack.
static DMA_STORAGE: ConstStaticCell<EthernetDmaStorage<8, 4>> = ConstStaticCell::new(EthernetDmaStorage::new());
static NET_RESOURCES: NetResources = NetResources(ConstStaticCell::new(StackResources::new()));

/// `StackResources` holds a raw pointer (the DHCP hostname), so it is not `Send` and cannot sit in a
/// static on its own.
struct NetResources(ConstStaticCell<StackResources<SOCKETS>>);

// SAFETY: the cell is taken once, by `main`, and the resources are then used only by the network
// stack, which runs on the single embassy executor of the first core.
unsafe impl Sync for NetResources {}

/// The memory of one HTTP worker, in a static pool so that it is counted at link time instead of
/// hiding in the task futures.
struct WorkerBuffers {
    rx: [u8; SOCKET_BUFFER],
    tx: [u8; SOCKET_BUFFER],
    request: [u8; REQUEST_MAX],
    response: [u8; RESPONSE_MAX],
}

/// The 80 KiB of worker buffers live in `dram2`, the RAM the bootloader leaves free once the
/// application runs (96 KiB), which keeps the main DRAM for the statics and the stack. That RAM is
/// not initialised at boot: [`worker_buffers`] zeroes it.
#[esp_hal::ram(reclaimed)]
static mut WORKER_BUFFERS: MaybeUninit<[WorkerBuffers; HTTP_WORKERS]> = MaybeUninit::uninit();

/// The worker buffers, zeroed; may be taken once.
fn worker_buffers() -> &'static mut [WorkerBuffers; HTTP_WORKERS] {
    static TAKEN: AtomicBool = AtomicBool::new(false);
    assert!(!TAKEN.swap(true, Ordering::Relaxed), "worker buffers taken twice");
    // SAFETY: taken once, as checked just above, so this is the only reference to the static. All
    // zero bytes are a valid `WorkerBuffers`, which holds only byte arrays.
    unsafe {
        // `MaybeUninit<T>` has the layout of `T`.
        let buffers = (&raw mut WORKER_BUFFERS).cast::<[WorkerBuffers; HTTP_WORKERS]>();
        buffers.write_bytes(0, 1);
        &mut *buffers
    }
}

/// The raw frames of the keys accepted and not yet sent (about 33 KiB).
static RAW_POOL: RawPoolLock = RawPoolLock::new(RawPool::new());
static TX: StaticCell<TxLock> = StaticCell::new();
/// The transmitter's job, signal and RMT entries (about 3.5 KiB).
static TX_MEMORY: ConstStaticCell<TxMemory> = ConstStaticCell::new(TxMemory::new());
/// The receiver's RMT entries (1 KiB), and the learner's grouper (two presses, about 4 KiB).
static RX_PULSES: ConstStaticCell<[PulseCode; rx::PULSES_MAX]> =
    ConstStaticCell::new([PulseCode::end_marker(); rx::PULSES_MAX]);
static GROUPER: ConstStaticCell<Grouper> = ConstStaticCell::new(Grouper::new());

/// How long the console's `learn` waits for a key press.
const CONSOLE_LEARN_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the loopback check waits for a key to come back once it has been sent: the silence
/// that ends a press, and some margin.
const LOOPBACK_TIMEOUT: Duration = Duration::from_millis(600);

#[esp_rtos::main]
async fn main(spawner: Spawner) -> ! {
    esp_println::logger::init_logger_from_env();
    let p = esp_hal::init(esp_hal::Config::default().with_cpu_clock(CpuClock::max()));
    boot(spawner, p);
    core::future::pending().await
}

/// Starts the scheduler, sets up the hardware and spawns every task.
fn boot(spawner: Spawner, p: Peripherals) {
    esp_rtos::start(TimerGroup::new(p.TIMG0).timer0, p.FROM_CPU_INTR0);

    // UART0 on the USB-serial bridge, same pins and 115200 baud the bootloader uses. Configured
    // before anything is logged: reconfiguring it cuts off whatever is still in its FIFO.
    let uart = Uart::new(p.UART0, uart::Config::default()).expect("UART0 config").with_rx(p.GPIO3).with_tx(p.GPIO1);

    let identity = &*IDENTITY.init(Identity::from_base_mac(base_mac()));
    info!("IRdra {VERSION}, {} ({})", identity.hostname, identity.mac);

    let out = OutputConfig::default();
    let mux = Mux::new(
        Output::new(p.GPIO33, Level::Low, out), // S0
        Output::new(p.GPIO32, Level::Low, out), // S1
        Output::new(p.GPIO16, Level::Low, out), // S2
        Output::new(p.GPIO13, Level::Low, out), // S3
    );
    // SIG (GPIO4) is driven by RMT channel 0, low when idle; R0 pulls it low until then. The RMT
    // on the ESP32 runs from its 80 MHz source clock, divided per channel.
    let rmt = Rmt::new(p.RMT, Rate::from_mhz(80)).expect("RMT clock").into_async();
    let source_hz = rmt.frequency().as_hz();
    let tx = Transmitter::new(rmt.channel0, p.GPIO4, mux, source_hz, TX_MEMORY.take()).expect("RMT channel 0");
    let tx = &*TX.init(TxLock::new(tx));
    spawner.spawn(console(uart.into_async(), tx).expect("console task"));

    // The TSOP's envelope (GPIO5) on RMT channel 4, whose 4 memory blocks follow the transmitter's;
    // the TSMP98000's carrier pulses (GPIO14) on PCNT unit 0.
    let pcnt = Pcnt::new(p.PCNT);
    let receiver =
        Receiver::new(rmt.channel4, p.GPIO5, pcnt.unit0, p.GPIO14, source_hz, RX_PULSES.take()).expect("RMT channel 4");
    rx::init_buffers();
    spawner.spawn(receive(receiver).expect("receiver task"));
    spawner.spawn(learner(GROUPER.take()).expect("learner task"));

    let phy = BoardPhy::new(Output::new(p.GPIO12, Level::Low, out));
    let pins = RmiiPinBundle {
        clock: ApllClock::new(p.GPIO17),
        rxd0: p.GPIO25,
        rxd1: p.GPIO26,
        rx_dv: p.GPIO27,
        txd0: p.GPIO19,
        txd1: p.GPIO22,
        tx_en: p.GPIO21,
        mdc: p.GPIO23,
        mdio: p.GPIO18,
    };
    match Ethernet::new(p.ETH, DMA_STORAGE.take(), identity.mac.octets(), phy, pins) {
        Ok(eth) => start_network(spawner, SoftTxChecksums(eth.into_async()), identity, tx),
        // The console still works without the network, for bench checks.
        Err(e) => error!("Ethernet init failed, running without network: {e:?}"),
    }
}

/// The chip's factory base MAC, from which the Ethernet MAC and the hostname are derived.
fn base_mac() -> [u8; 6] {
    let mut mac = [0u8; 6];
    mac.copy_from_slice(efuse::base_mac_address().as_bytes());
    mac
}

fn start_network(spawner: Spawner, eth: Eth, identity: &'static Identity, tx: &'static TxLock) {
    let mut dhcp = DhcpConfig::default();
    dhcp.hostname = heapless::String::try_from(identity.hostname.as_str()).ok();
    let rng = Rng::new();
    let seed = (u64::from(rng.random()) << 32) | u64::from(rng.random());
    let (stack, runner) = embassy_net::new(eth, embassy_net::Config::dhcpv4(dhcp), NET_RESOURCES.0.take(), seed);

    spawner.spawn(net_runner(runner).expect("net runner task"));
    spawner.spawn(net_watch(stack).expect("net watch task"));
    for buffers in worker_buffers() {
        spawner.spawn(http_worker(stack, identity, tx, buffers).expect("HTTP worker task"));
    }
}

#[embassy_executor::task]
async fn receive(mut receiver: Receiver) -> ! {
    receiver.run().await
}

#[embassy_executor::task]
async fn learner(grouper: &'static mut Grouper) -> ! {
    learn::run(grouper).await
}

#[embassy_executor::task]
async fn net_runner(mut runner: Runner<'static, Eth>) -> ! {
    runner.run().await
}

#[embassy_executor::task]
async fn net_watch(stack: Stack) -> ! {
    loop {
        stack.wait_config_up().await;
        match stack.config_v4() {
            Some(cfg) => info!("network up: {}", ipv4_config(&cfg)),
            None => info!("network up"),
        }
        stack.wait_config_down().await;
        warn!("network configuration lost");
    }
}

fn ipv4_config(cfg: &StaticConfigV4) -> Ipv4Config {
    Ipv4Config { address: cfg.address.address(), prefix_len: cfg.address.prefix_len(), gateway: cfg.gateway }
}

fn board_status(stack: Stack, identity: &Identity) -> BoardStatus<'_> {
    BoardStatus {
        version: VERSION,
        uptime_ms: Instant::now().as_millis(),
        identity,
        link: phy::link_status(),
        ipv4: stack.config_v4().as_ref().map(ipv4_config),
    }
}

#[embassy_executor::task(pool_size = HTTP_WORKERS)]
async fn http_worker(
    stack: Stack,
    identity: &'static Identity,
    tx: &'static TxLock,
    buffers: &'static mut WorkerBuffers,
) -> ! {
    loop {
        connection(stack, identity, tx, buffers).await;
    }
}

/// Waits for a client, serves its request and hangs up.
#[expect(
    clippy::large_stack_frames,
    reason = "clippy adds up every temporary of the request handling awaited here, each future \
    counted more than once: about 2.2 KiB, while the whole worker future is about 540 bytes \
    (`-Zprint-type-sizes`); the large values (jobs, signals, presses) are all in statics"
)]
async fn connection(stack: Stack, identity: &Identity, tx: &TxLock, buffers: &mut WorkerBuffers) {
    let WorkerBuffers { rx, tx: tx_buffer, request, response } = buffers;
    let mut socket = TcpSocket::new(stack, rx, tx_buffer);
    socket.set_timeout(Some(HTTP_TIMEOUT));
    if let Err(e) = socket.accept(HTTP_PORT).await {
        log_accept_failed(e);
        return;
    }
    if let Err(e) = exchange(&mut socket, request, response, tx, || board_status(stack, identity)).await {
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

/// Reads one request and writes its reply; all the deciding is done by `api::serve`.
async fn exchange<'a>(
    socket: &mut TcpSocket<'_>,
    request: &mut [u8],
    response: &mut [u8],
    tx: &TxLock,
    board: impl Fn() -> BoardStatus<'a>,
) -> Result<(), ConnError> {
    let mut len = 0;
    loop {
        // `serve` refuses a request as soon as it cannot fit, so there is always room here.
        let n = read(socket, &mut request[len..]).await?;
        if n == 0 {
            return Ok(()); // closed before a complete request
        }
        len += n;
        match api::serve(&request[..len], request.len(), &board(), response) {
            Served::NeedMore => {}
            served => return respond(socket, served, response, tx).await,
        }
    }
}

/// Does what `serve` decided and writes the reply.
#[expect(
    clippy::large_stack_frames,
    reason = "as for `connection`: the future of `exchange`, which holds this one, is 480 bytes"
)]
async fn respond(
    socket: &mut TcpSocket<'_>,
    served: Served<'_>,
    response: &mut [u8],
    tx: &TxLock,
) -> Result<(), ConnError> {
    // The work may outlast HTTP_TIMEOUT: see there. `write_all` turns it back on.
    socket.set_timeout(None);
    let served = match served {
        Served::Send { lane, body } => send(tx, lane, body, response).await,
        Served::Cancel { .. } => {
            api::reply_error(HttpError::NotImplemented("cancel comes with the queue of phase 6"), response)
        }
        Served::Learn { timeout_ms } => return learn_reply(socket, timeout_ms, response).await,
        Served::Events => return events(socket, response).await,
        served => served,
    };
    match served {
        Served::Reply(n) => write_all(socket, &response[..n]).await.map_err(ConnError::Tcp),
        _ => Ok(()),
    }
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
async fn events(socket: &mut TcpSocket<'_>, response: &mut [u8]) -> Result<(), ConnError> {
    let Some(_subscription) = learn::subscribe() else {
        let Served::Reply(n) = api::reply_events_full(response) else { return Ok(()) };
        return write_all(socket, &response[..n]).await.map_err(ConnError::Tcp);
    };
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

/// Serves `POST /channels/{lane}/send`: parses the body into a job and transmits it, replying
/// once it is over. No queue until phase 6: `503` while the transmitter is taken.
async fn send(tx: &TxLock, lane: Channel, body: &[u8], response: &mut [u8]) -> Served<'static> {
    let Ok(mut tx) = tx.try_lock() else { return api::reply_lane_full(response) };
    let id = match tx.accept(body, &mut *RAW_POOL.lock().await) {
        Ok(id) => id,
        Err(e) => return api::reply_send_error(&e, response),
    };
    let sent = tx.run_job(lane, &RAW_POOL).await;
    reply_sent(lane, id.as_deref(), sent, response)
}

fn reply_sent(lane: Channel, id: Option<&str>, sent: Result<Outcome, TxError>, response: &mut [u8]) -> Served<'static> {
    match sent {
        Ok(outcome) => {
            if let Outcome::Sent { wait_us, duration_us } = outcome {
                let ms = |us: u64| us / 1000;
                info!("sent {} on {lane}: waited {} ms, took {} ms", id.unwrap_or("-"), ms(wait_us), ms(duration_us));
            }
            api::reply_sent(id, outcome, response)
        }
        Err(e) => {
            error!("send on {lane} failed: {e:?}");
            api::reply_error(HttpError::Internal("transmission failed, see the board's log"), response)
        }
    }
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
    /// The client sent nothing for `HTTP_TIMEOUT`.
    Idle,
    /// A newer key press replaced the capture being sent.
    Superseded,
}

/// Reads what the client sent, giving up after `HTTP_TIMEOUT` of silence.
async fn read(socket: &mut TcpSocket<'_>, buf: &mut [u8]) -> Result<usize, ConnError> {
    with_timeout(HTTP_TIMEOUT, socket.read(buf)).await.map_err(|_| ConnError::Idle)?.map_err(ConnError::Tcp)
}

/// Closes gracefully: send FIN, let the client read the reply and close its side, then free the
/// socket. Bounded by `HTTP_TIMEOUT` while reading and by the socket timeout while sending.
async fn hang_up(socket: &mut TcpSocket<'_>) {
    socket.close();
    let mut sink = [0u8; 64];
    while let Ok(1..) = read(socket, &mut sink).await {}
    socket.abort();
    let _ = socket.flush().await;
}

#[embassy_executor::task]
async fn console(uart: Uart<'static, Async>, tx: &'static TxLock) -> ! {
    converse(uart, tx).await
}

/// Reads lines from the terminal and runs them, forever.
#[expect(
    clippy::large_stack_frames,
    reason = "as for `connection`: the future of the whole console task is about 590 bytes"
)]
async fn converse(mut uart: Uart<'static, Async>, tx: &TxLock) -> ! {
    greet(tx.lock().await.selected());
    let mut editor = LineEditor::default();
    let mut bytes = [0u8; 16];
    loop {
        let n = match uart.read_async(&mut bytes).await {
            Ok(n) => n,
            Err(e) => {
                warn!("serial error: {e:?}");
                editor = LineEditor::default();
                continue;
            }
        };
        for &byte in &bytes[..n] {
            if let Some(line) = echo(editor.feed(byte)) {
                run(&line, tx).await;
            }
        }
    }
}

// As for the HTTP workers, the printing is kept out of the async functions.
fn greet(selected: Channel) {
    println!(
        "Type a channel 0-{} to select it, {SEND_USAGE}, learn, or {LOOPBACK_USAGE}, and press Enter.",
        Channel::COUNT - 1
    );
    info!("selected {selected}");
}

/// Shows a typed byte on the terminal; returns the line when Enter submits it.
fn echo(edit: Edit) -> Option<Line> {
    match edit {
        Edit::Echo(b) => print!("{}", char::from(b)),
        Edit::Erase => print!("\x08 \x08"),
        Edit::Newline => println!(),
        Edit::Submit(line) => {
            println!();
            return Some(line);
        }
        Edit::Ignore => {}
    }
    None
}

/// Runs a console command; a send waits for the transmitter, if an HTTP request holds it.
#[expect(
    clippy::large_stack_frames,
    reason = "as for `connection`: the future of the whole console task is about 590 bytes"
)]
async fn run(line: &str, tx: &TxLock) {
    match parse_command(line) {
        Ok(Command::Select(ch)) => {
            tx.lock().await.select(ch);
            log_selected(ch);
        }
        Ok(Command::Send { lane, code, hold_ms }) => {
            let mut tx = tx.lock().await;
            tx.accept_key(code, hold_ms);
            let sent = tx.run_job(lane, &RAW_POOL).await;
            log_console_send(lane, code, hold_ms, sent);
        }
        Ok(Command::Learn) => {
            let after = learn::latest().await;
            log_learning();
            match learn::wait_after(after, Instant::now() + CONSOLE_LEARN_TIMEOUT).await {
                Some(seq) => print_capture(&*LEARNED.lock().await, seq),
                None => log_no_capture(),
            }
        }
        Ok(Command::Loopback(lane)) => loop_back(tx, lane).await,
        Err(e) => log_command_error(line, e),
    }
}

/// Sends every protocol on `lane`, whose LED must be at the receivers, and compares what the
/// learner sees with what was sent. Holds the transmitter throughout.
async fn loop_back(tx: &TxLock, lane: Channel) {
    let mut tx = tx.lock().await;
    let mut failed = 0;
    for code in loopback::codes() {
        let after = learn::latest().await;
        tx.accept_key(code, loopback::HOLD_MS);
        if let Err(e) = tx.run_job(lane, &RAW_POOL).await {
            log_console_send(lane, code, loopback::HOLD_MS, Err(e));
            failed += 1;
            continue;
        }
        let seq = learn::wait_after(after, Instant::now() + LOOPBACK_TIMEOUT).await;
        let seen = match seq {
            Some(seq) => LEARNED.lock().await.seen(seq),
            None => None,
        };
        let checked = loopback::check(code, loopback::HOLD_MS, seen);
        failed += usize::from(checked.is_err());
        print_checked(code, checked);
    }
    print_loopback(lane, failed);
}

fn print_checked(code: Code, checked: Result<Seen, Mismatch>) {
    match checked {
        Ok(seen) => println!("ok    {code}: {} Hz, {} repeats", seen.carrier_hz.unwrap_or(0), seen.repeats),
        Err(e) => println!("FAIL  {code}: {e}"),
    }
}

fn print_loopback(lane: Channel, failed: usize) {
    let sent = loopback::codes().count();
    println!("loopback on {lane}: {} of {sent} passed", sent - failed);
}

fn log_learning() {
    info!("press a key on the remote, in front of the receivers ({} s)", CONSOLE_LEARN_TIMEOUT.as_secs());
}

fn log_no_capture() {
    warn!("no key press within {} s", CONSOLE_LEARN_TIMEOUT.as_secs());
}

fn print_capture(learned: &History, seq: u32) {
    match learned.json(seq).map(core::str::from_utf8) {
        Some(Ok(json)) => println!("{json}"),
        _ => warn!("the capture was replaced by a newer one"),
    }
}

fn log_selected(ch: Channel) {
    info!("selected {ch}");
}

fn log_console_send(lane: Channel, code: Code, hold_ms: u32, sent: Result<Outcome, TxError>) {
    match sent {
        Ok(Outcome::Sent { duration_us, .. }) => {
            info!("sent {code} on {lane}, held {hold_ms} ms: {} ms of frames", duration_us / 1000);
        }
        Ok(Outcome::Cancelled) => warn!("send of {code} on {lane} cancelled"),
        Err(e) => error!("send of {code} on {lane} failed: {e:?}"),
    }
}

fn log_command_error(line: &str, e: CommandError) {
    warn!("{line:?}: {e}");
}
