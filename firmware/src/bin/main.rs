//! IRdra firmware: Ethernet with DHCP, the HTTP API, and the serial bench console.
//!
//! Every decision is made in `irdra-core`; the tasks here only move bytes:
//!
//! - `console`: UART bytes into the line editor, commands onto the mux;
//! - `net_runner`: the embassy-net stack over the EMAC;
//! - `net_watch`: logs the DHCP address as it comes and goes;
//! - `http_worker`, [`HTTP_WORKERS`] of them: one TCP socket each, request bytes into
//!   `api::serve`, its reply back out.

#![no_std]
#![no_main]
#![deny(
    clippy::mem_forget,
    reason = "mem::forget is generally not safe to do with esp_hal types, especially those \
    holding buffers for the duration of a data transfer."
)]
#![deny(clippy::large_stack_frames)]

use embassy_executor::Spawner;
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
use esp_hal::peripherals::Peripherals;
use esp_hal::rng::Rng;
use esp_hal::timer::timg::TimerGroup;
use esp_hal::uart::{self, Uart};
use esp_println::{print, println};
use irdra::Mux;
use irdra::phy::{self, BoardPhy};
use irdra_core::Channel;
use irdra_core::api::{self, Served};
use irdra_core::http::HttpError;
use irdra_core::console::{Command, Edit, LineEditor, parse_command};
use irdra_core::net::{Identity, Ipv4Config};
use irdra_core::status::BoardStatus;
use log::{error, info, warn};
use static_cell::{ConstStaticCell, StaticCell};

esp_bootloader_esp_idf::esp_app_desc!();

const VERSION: &str = env!("CARGO_PKG_VERSION");

const HTTP_PORT: u16 = 80;
/// Connections served at once: 16 waiting senders, plus status, learning and events.
const HTTP_WORKERS: usize = 20;
/// A client silent for this long is dropped, so it cannot hold a worker. Enforced around every
/// read: the socket's own timeout only covers data we are waiting to have acknowledged.
const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
/// TCP receive and transmit buffers of each worker's socket.
const SOCKET_BUFFER: usize = 1024;
/// Largest request, head and body.
const REQUEST_MAX: usize = 1024;
/// Largest response, head and body.
const RESPONSE_MAX: usize = 1024;
/// Sockets in the stack: one per HTTP worker, plus DHCP.
const SOCKETS: usize = HTTP_WORKERS + 1;

type Eth = Ethernet<'static, Async, BoardPhy>;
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

/// The memory of one HTTP worker, in a static pool so that it is counted in `.bss` at link time
/// instead of hiding in the task futures.
struct WorkerBuffers {
    rx: [u8; SOCKET_BUFFER],
    tx: [u8; SOCKET_BUFFER],
    request: [u8; REQUEST_MAX],
    response: [u8; RESPONSE_MAX],
}

/// Initialised at compile time: a `const fn` building it would be flagged as an 8 KiB stack frame.
static WORKER_BUFFERS: ConstStaticCell<[WorkerBuffers; HTTP_WORKERS]> = ConstStaticCell::new(
    [const {
        WorkerBuffers {
            rx: [0; SOCKET_BUFFER],
            tx: [0; SOCKET_BUFFER],
            request: [0; REQUEST_MAX],
            response: [0; RESPONSE_MAX],
        }
    }; HTTP_WORKERS],
);

#[esp_rtos::main]
async fn main(spawner: Spawner) -> ! {
    esp_println::logger::init_logger_from_env();
    let p = esp_hal::init(esp_hal::Config::default().with_cpu_clock(CpuClock::max()));
    // Owned by main, which never returns.
    let _sig = boot(spawner, p);
    core::future::pending().await
}

/// Starts the scheduler, sets up the hardware and spawns every task; returns SIG, held low.
fn boot(spawner: Spawner, p: Peripherals) -> Output<'static> {
    esp_rtos::start(TimerGroup::new(p.TIMG0).timer0, p.FROM_CPU_INTR0);
    // SIG: held low until there is a transmitter, so no IR LED lights up.
    let sig = Output::new(p.GPIO4, Level::Low, OutputConfig::default());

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
    spawner.spawn(console(uart.into_async(), mux).expect("console task"));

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
        Ok(eth) => start_network(spawner, eth.into_async(), identity),
        // The console still works without the network, for bench checks.
        Err(e) => error!("Ethernet init failed, running without network: {e:?}"),
    }
    sig
}

/// The chip's factory base MAC, from which the Ethernet MAC and the hostname are derived.
fn base_mac() -> [u8; 6] {
    let mut mac = [0u8; 6];
    mac.copy_from_slice(efuse::base_mac_address().as_bytes());
    mac
}

fn start_network(spawner: Spawner, eth: Eth, identity: &'static Identity) {
    let mut dhcp = DhcpConfig::default();
    dhcp.hostname = heapless::String::try_from(identity.hostname.as_str()).ok();
    let rng = Rng::new();
    let seed = (u64::from(rng.random()) << 32) | u64::from(rng.random());
    let (stack, runner) = embassy_net::new(eth, embassy_net::Config::dhcpv4(dhcp), NET_RESOURCES.0.take(), seed);

    spawner.spawn(net_runner(runner).expect("net runner task"));
    spawner.spawn(net_watch(stack).expect("net watch task"));
    for buffers in WORKER_BUFFERS.take() {
        spawner.spawn(http_worker(stack, identity, buffers).expect("HTTP worker task"));
    }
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
async fn http_worker(stack: Stack, identity: &'static Identity, buffers: &'static mut WorkerBuffers) -> ! {
    let WorkerBuffers { rx, tx, request, response } = buffers;
    loop {
        let mut socket = TcpSocket::new(stack, rx, tx);
        socket.set_timeout(Some(HTTP_TIMEOUT));
        if let Err(e) = socket.accept(HTTP_PORT).await {
            warn!("HTTP accept failed: {e:?}");
            continue;
        }
        if let Err(e) = exchange(&mut socket, request, response, || board_status(stack, identity)).await {
            info!("HTTP connection dropped: {e:?}");
        }
        hang_up(&mut socket).await;
    }
}

/// Reads one request and writes its reply; all the deciding is done by `api::serve`.
async fn exchange<'a>(
    socket: &mut TcpSocket<'_>,
    request: &mut [u8],
    response: &mut [u8],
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
        let served = match api::serve(&request[..len], request.len(), &board(), response) {
            // No transmitter until phase 3.
            Served::Send { .. } | Served::Cancel { .. } => {
                api::reply_error(HttpError::NotImplemented("transmitter not available yet"), response)
            }
            served => served,
        };
        match served {
            Served::NeedMore => {}
            Served::Reply(n) => return write_all(socket, &response[..n]).await.map_err(ConnError::Tcp),
            Served::Abort | Served::Send { .. } | Served::Cancel { .. } => return Ok(()),
        }
    }
}

async fn write_all(socket: &mut TcpSocket<'_>, mut bytes: &[u8]) -> Result<(), tcp::Error> {
    while !bytes.is_empty() {
        let n = socket.write(bytes).await?;
        bytes = &bytes[n..];
    }
    socket.flush().await
}

/// Why a connection ended without a reply.
#[derive(Debug)]
enum ConnError {
    Tcp(tcp::Error),
    /// The client sent nothing for `HTTP_TIMEOUT`.
    Idle,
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
async fn console(mut uart: Uart<'static, Async>, mut mux: Mux<'static>) -> ! {
    println!("Type a channel 0-{} and press Enter.", Channel::COUNT - 1);
    info!("selected {}", mux.current());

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
            match editor.feed(byte) {
                Edit::Echo(b) => print!("{}", char::from(b)),
                Edit::Erase => print!("\x08 \x08"),
                Edit::Newline => println!(),
                Edit::Submit(line) => {
                    println!();
                    run(&line, &mut mux);
                }
                Edit::Ignore => {}
            }
        }
    }
}

fn run(line: &str, mux: &mut Mux<'_>) {
    match parse_command(line) {
        Ok(Command::Select(ch)) => {
            mux.select(ch);
            info!("selected {ch}");
        }
        Err(e) => warn!("{line:?}: {e}"),
    }
}
