//! IRdra firmware: the network, the HTTP API, the IR transmitter and the serial bench console.
//!
//! It is built for the full board, or for the mini with the feature `mini`: see `irdra_core::board`.
//! The network is Ethernet, or Wi-Fi with the feature `wifi`, which the mini always has.
//! What differs here is the wiring, in [`boot`]; the mini also has no `receiver` and no `learner`.
//!
//! Every decision is made in `irdra-core`; the tasks here only move bytes:
//!
//! - `arbitrate`: the keys of every queued job onto the transmitter, in the scheduler's order;
//! - `console`: UART bytes into the line editor, commands onto the queue and the learner;
//! - `receiver`: the RMT's bursts from the TSOP and the PCNT's carrier pulses, to the learner;
//! - `learner`: bursts into key presses, each decoded, logged and kept for `/learn` and
//!   `/events`;
//! - `net_runner`: the embassy-net stack over the board's driver;
//! - `net_watch`: logs the board's address as it comes and goes;
//! - `wifi_station`: joins the Wi-Fi network, and joins it again when it is lost;
//! - `mdns_responder`: the board's name and service, for hosts that look for it;
//! - `http_worker`, [`HTTP_WORKERS`] of them: one TCP socket each, request bytes into
//!   `api::serve`, its reply back out; a send request goes to the queue, and its worker waits for
//!   the job to end;
//! - `controller`, two of them: the connection of whoever drives the board, its lines to the queue
//!   and the outcomes back;
//! - `watchdog` and `pulse`: reboot the board if it hangs.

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
use embassy_net::{DhcpConfig, Ipv4Cidr, Runner, StackResources, StaticConfigV4};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::mutex::Mutex;
use embassy_time::{Duration, Instant, with_timeout};
use esp_backtrace as _;
use esp_hal::Async;
use esp_hal::clock::CpuClock;
use esp_hal::efuse;
#[cfg(not(feature = "wifi"))]
use esp_hal::ethernet::clock::ApllClock;
#[cfg(not(feature = "wifi"))]
use esp_hal::ethernet::{Ethernet, EthernetDmaStorage, RmiiPinBundle};
use esp_hal::gpio::{Level, Output, OutputConfig};
use esp_hal::interrupt::Priority;
#[cfg(not(feature = "mini"))]
use esp_hal::pcnt::Pcnt;
use esp_hal::peripherals::Peripherals;
#[cfg(not(feature = "mini"))]
use esp_hal::rmt::PulseCode;
use esp_hal::rmt::Rmt;
use esp_hal::rng::Rng;
use esp_hal::rtc_cntl::{Rtc, Rwdt};
use esp_hal::time::Rate;
use esp_hal::timer::timg::TimerGroup;
use esp_hal::uart::{self, Uart};
use esp_println::{print, println};
#[cfg(feature = "wifi")]
use esp_radio::wifi::{Interface, WifiController};
use esp_rtos::embassy::InterruptExecutor;
use irdra::arbiter::{self, Client, HTTP_WORKERS};
use irdra::learn::{self, LEARNED, Subscription};
use irdra::net::BoardDriver;
#[cfg(not(feature = "wifi"))]
use irdra::phy::{BoardPhy, link_status};
use irdra::reset::{self, Cause};
#[cfg(not(feature = "mini"))]
use irdra::rx::{self, Receiver};
use irdra::settings::{Store, StoreError};
use irdra::tx::{Transmitter, TxMemory};
#[cfg(feature = "wifi")]
use irdra::wifi::{self, link_status};
use irdra::{Outputs, control, counters, mdns, watchdog};
use irdra_core::api::console::{
    Command, CommandError, Edit, Line, LineEditor, NetChange, RECEIVER_COMMANDS, SEND_USAGE, loggable, parse_command,
};
use irdra_core::api::history::History;
use irdra_core::api::http::{self, HttpError, Limits};
use irdra_core::api::status::{BoardStatus, ResetReason};
use irdra_core::api::{self, Served};
use irdra_core::board;
#[cfg(not(feature = "mini"))]
use irdra_core::ir::capture::Grouper;
use irdra_core::ir::loopback::{self, Mismatch, Seen};
use irdra_core::jobs::control::{Hello, LINE_MAX};
use irdra_core::jobs::sched::{LANES, Outcome};
use irdra_core::jobs::send::{Id, SendError};
use irdra_core::net::settings::{Addressing, Settings};
use irdra_core::net::wifi::WifiNetwork;
use irdra_core::net::{Identity, Ipv4Config, MacAddress};
use irdra_core::{Channel, Code};
use log::{error, info, warn};
use static_cell::{ConstStaticCell, StaticCell};

esp_bootloader_esp_idf::esp_app_desc!();

/// The crate's version and the commit: see `build.rs`.
const VERSION: &str = env!("IRDRA_VERSION");

const HTTP_PORT: u16 = 80;
/// How long a DHCP server has to answer a request for an address before it is repeated.
const DHCP_DISCOVER_TIMEOUT: Duration = Duration::from_secs(2);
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
const LARGE_REQUEST_BUFFER: usize = 8 * 1024;
const REQUEST_LIMITS: Limits = Limits { head: REQUEST_BUFFER, total: LARGE_REQUEST_BUFFER };
/// How long a request waits for the shared buffer, held only while a body arrives and is parsed.
const LARGE_REQUEST_WAIT: Duration = Duration::from_secs(5);
/// Largest response, head and body.
const RESPONSE_MAX: usize = 1024;
/// Sockets in the stack: one per HTTP worker, those for the controller, DHCP and mDNS.
const SOCKETS: usize = HTTP_WORKERS + control::CONNECTIONS + 2;

#[cfg(not(feature = "wifi"))]
type NetDriver = BoardDriver<Ethernet<'static, Async, BoardPhy>>;
#[cfg(feature = "wifi")]
type NetDriver = BoardDriver<Interface>;
type Stack = embassy_net::Stack<'static>;

static IDENTITY: StaticCell<Identity> = StaticCell::new();
/// The settings the board booted with.
static SETTINGS: StaticCell<Settings> = StaticCell::new();
/// Those in flash, for the console.
static STORE: StaticCell<Store> = StaticCell::new();
/// Frames the EMAC can receive before the network stack takes them. Those that find no room are
/// lost, and a lost SYN costs its client a second: 20 clients that connect at once send as many in
/// a row, and on the board 8 buffers lost one SYN in four from 8 clients, 24 hardly any from 20.
#[cfg(not(feature = "wifi"))]
const ETHERNET_RX_FRAMES: usize = 24;
#[cfg(not(feature = "wifi"))]
const ETHERNET_TX_FRAMES: usize = 4;
#[cfg(not(feature = "wifi"))]
type DmaStorage = EthernetDmaStorage<ETHERNET_RX_FRAMES, ETHERNET_TX_FRAMES>;
/// DMA descriptors and buffers (about 43 KiB), built in place rather than on the stack.
#[cfg(not(feature = "wifi"))]
static DMA_STORAGE: ConstStaticCell<DmaStorage> = ConstStaticCell::new(DmaStorage::new());
static MDNS_BUFFERS: ConstStaticCell<mdns::Buffers> = ConstStaticCell::new(mdns::Buffers::new());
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
    request: [u8; REQUEST_BUFFER],
    response: [u8; RESPONSE_MAX],
}

/// The memory of the HTTP server and of the control connection.
struct NetMemory {
    workers: [WorkerBuffers; HTTP_WORKERS],
    large_request: [u8; LARGE_REQUEST_BUFFER],
    control: [control::Buffers; control::CONNECTIONS],
    control_line: [u8; LINE_MAX],
}

type LargeRequestLock = Mutex<CriticalSectionRawMutex, &'static mut [u8; LARGE_REQUEST_BUFFER]>;
static LARGE_REQUEST: StaticCell<LargeRequestLock> = StaticCell::new();
static CONTROL_LINE: StaticCell<control::LineLock> = StaticCell::new();

/// The network buffers, 37 KiB, are in `dram2`, the RAM the bootloader leaves free once
/// the application runs, which keeps the main DRAM for the statics and the stack. That RAM is not
/// initialised at boot: [`net_memory`] zeroes it.
#[esp_hal::ram(reclaimed)]
static mut NET_MEMORY: MaybeUninit<NetMemory> = MaybeUninit::uninit();

/// The network buffers, zeroed; may be taken once.
fn net_memory() -> &'static mut NetMemory {
    static TAKEN: AtomicBool = AtomicBool::new(false);
    assert!(!TAKEN.swap(true, Ordering::Relaxed), "network memory taken twice");
    // SAFETY: taken once, as checked just above, so this is the only reference to the static. All
    // zero bytes are a valid `NetMemory`, which holds only byte arrays.
    unsafe {
        // `MaybeUninit<T>` has the layout of `T`.
        let memory = (&raw mut NET_MEMORY).cast::<NetMemory>();
        memory.write_bytes(0, 1);
        &mut *memory
    }
}

/// Runs the arbiter and the receiver in an interrupt, over every other task: a frame must start on
/// time, and the receiver be ready for the next, even while a long request is being parsed. Its
/// priority is that of the peripherals' interrupts, so it never cuts into the RMT's.
static IR_EXECUTOR: StaticCell<InterruptExecutor<1>> = StaticCell::new();
/// The transmitter's signal and RMT entries (about 3 KiB).
static TX_MEMORY: ConstStaticCell<TxMemory> = ConstStaticCell::new(TxMemory::new());
/// The receiver's RMT entries (1 KiB), and the learner's grouper (two presses, about 4 KiB).
#[cfg(not(feature = "mini"))]
static RX_PULSES: ConstStaticCell<[PulseCode; rx::PULSES_MAX]> =
    ConstStaticCell::new([PulseCode::end_marker(); rx::PULSES_MAX]);
#[cfg(not(feature = "mini"))]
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
    // First of all, so that a boot that hangs is started over.
    let mut rwdt = Rtc::new(p.RTC_TIMER).rwdt;
    watchdog::start(&mut rwdt);
    let last_reset = reset::reason();
    esp_rtos::start(TimerGroup::new(p.TIMG0).timer0, p.FROM_CPU_INTR0);

    // UART0 on the USB-serial bridge, same pins and 115200 baud the bootloader uses. Configured
    // before anything is logged: reconfiguring it cuts off whatever is still in its FIFO.
    let uart = Uart::new(p.UART0, uart::Config::default()).expect("UART0 config").with_rx(p.GPIO3).with_tx(p.GPIO1);

    let store = STORE.init(Store::open(p.FLASH));
    let settings = &*SETTINGS.init(store.saved().clone());
    let identity = &*IDENTITY.init(Identity::from_mac(mac()).named(settings.hostname.clone()));
    log_banner(identity, last_reset);

    let out = OutputConfig::default();
    #[cfg(not(feature = "mini"))]
    let outputs = Outputs::new(
        Output::new(p.GPIO13, Level::Low, out), // S0
        Output::new(p.GPIO15, Level::Low, out), // S1
        Output::new(p.GPIO16, Level::Low, out), // S2
        Output::new(p.GPIO32, Level::Low, out), // S3
    );
    #[cfg(feature = "mini")]
    let outputs = Outputs::new([
        Output::new(p.GPIO23, Level::Low, out), // CH0
        Output::new(p.GPIO22, Level::Low, out),
        Output::new(p.GPIO21, Level::Low, out),
        Output::new(p.GPIO19, Level::Low, out),
        Output::new(p.GPIO18, Level::Low, out),
        Output::new(p.GPIO17, Level::Low, out),
        Output::new(p.GPIO16, Level::Low, out),
        Output::new(p.GPIO4, Level::Low, out), // CH7
    ]);
    // The RMT on the ESP32 runs from its 80 MHz source clock, divided per channel.
    let rmt = Rmt::new(p.RMT, Rate::from_mhz(80)).expect("RMT clock").into_async();
    let source_hz = rmt.frequency().as_hz();
    // SIG (GPIO33) is low when idle; R0 pulls it low until then. On the mini the outputs have the pins.
    #[cfg(not(feature = "mini"))]
    let wire = |rmt: irdra::tx::RmtChannel| rmt.with_pin(p.GPIO33);
    #[cfg(feature = "mini")]
    let wire = core::convert::identity;
    let tx = Transmitter::new(rmt.channel0, wire, outputs, source_hz, TX_MEMORY.take()).expect("RMT channel 0");
    let ir_spawner = IR_EXECUTOR.init(InterruptExecutor::new(p.FROM_CPU_INTR1)).start(Priority::Priority1);
    ir_spawner.spawn(arbitrate(tx).expect("arbiter task"));
    ir_spawner.spawn(watch(rwdt).expect("watchdog task"));
    spawner.spawn(pulse().expect("pulse task"));
    let [console_client, http_clients @ ..] = arbiter::clients();
    spawner.spawn(console(uart.into_async(), console_client, store).expect("console task"));

    #[cfg(not(feature = "mini"))]
    {
        // The TSOP's envelope (GPIO36) on RMT channel 4, whose 4 memory blocks follow the transmitter's;
        // the TSMP98000's carrier pulses (GPIO14) on PCNT unit 0.
        let pcnt = Pcnt::new(p.PCNT);
        let receiver = Receiver::new(rmt.channel4, p.GPIO36, pcnt.unit0, p.GPIO14, source_hz, RX_PULSES.take())
            .expect("RMT channel 4");
        rx::init_buffers();
        ir_spawner.spawn(receive(receiver).expect("receiver task"));
        spawner.spawn(learner(GROUPER.take()).expect("learner task"));
    }

    let about = About { identity, last_reset, settings };
    // Without its network, for whatever reason, the console still works, for bench checks.
    #[cfg(feature = "wifi")]
    match wifi::start(p.WIFI, settings.wifi.as_ref()) {
        Ok((controller, station)) => {
            if settings.wifi.is_some() {
                spawner.spawn(wifi_station(controller).expect("Wi-Fi task"));
            } else {
                warn!("no Wi-Fi network to join: set it with net wifi <network> <password>, then reboot");
            }
            start_network(spawner, BoardDriver::new(station), about, http_clients);
        }
        Err(e) => error!("Wi-Fi init failed, running without network: {e:?}"),
    }
    #[cfg(not(feature = "wifi"))]
    {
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
            Ok(eth) => {
                start_network(spawner, BoardDriver::new(eth.into_async()), about, http_clients);
            }
            Err(e) => error!("Ethernet init failed, running without network: {e:?}"),
        }
    }
}

fn log_banner(identity: &Identity, last_reset: ResetReason) {
    info!("IRdra {VERSION} ({}), {} ({})", board::NAME, identity.hostname, identity.mac);
    info!("last reset: {}", last_reset.name());
}

/// The MAC of the board's network interface, derived from the chip's factory base MAC.
fn mac() -> MacAddress {
    let mut base = [0u8; 6];
    base.copy_from_slice(efuse::base_mac_address().as_bytes());
    if cfg!(feature = "wifi") { MacAddress::wifi_from_base(base) } else { MacAddress::ethernet_from_base(base) }
}

fn start_network(spawner: Spawner, driver: NetDriver, about: About, clients: [Client; HTTP_WORKERS]) {
    let rng = Rng::new();
    let seed = (u64::from(rng.random()) << 32) | u64::from(rng.random());
    let config = net_config(about.settings.addressing, about.identity);
    let (stack, runner) = embassy_net::new(driver, config, NET_RESOURCES.0.take(), seed);

    spawner.spawn(net_runner(runner).expect("net runner task"));
    spawner.spawn(net_watch(stack).expect("net watch task"));
    spawner.spawn(mdns_responder(stack, about.identity, MDNS_BUFFERS.take()).expect("mDNS task"));
    let NetMemory { workers, large_request, control, control_line } = net_memory();
    let large = &*LARGE_REQUEST.init(Mutex::new(large_request));
    for (client, buffers) in clients.into_iter().zip(workers) {
        let worker = Worker { board: Board { stack, about }, large, client };
        spawner.spawn(http_worker(worker, buffers).expect("HTTP worker task"));
    }
    let line = &*CONTROL_LINE.init(Mutex::new(control_line));
    let greeting = Hello { name: about.identity.hostname.as_str(), version: VERSION, boot: rng.random() };
    for (n, buffers) in control.iter_mut().enumerate() {
        spawner.spawn(controller(n, stack, greeting, buffers, line).expect("control task"));
    }
}

fn net_config(addressing: Addressing, identity: &Identity) -> embassy_net::Config {
    match addressing {
        Addressing::Dhcp => {
            let mut dhcp = DhcpConfig::default();
            // The first request often finds the link not ready yet, and is lost.
            dhcp.retry_config.discover_timeout = core::time::Duration::from(DHCP_DISCOVER_TIMEOUT).into();
            dhcp.hostname = heapless::String::try_from(identity.hostname.as_str()).ok();
            embassy_net::Config::dhcpv4(dhcp)
        }
        Addressing::Static(cfg) => embassy_net::Config::ipv4_static(StaticConfigV4 {
            address: Ipv4Cidr::new(cfg.address, cfg.prefix_len),
            gateway: cfg.gateway,
            dns_servers: Default::default(),
        }),
    }
}

#[embassy_executor::task]
async fn arbitrate(tx: Transmitter) -> ! {
    arbiter::run(tx).await
}

#[embassy_executor::task]
async fn watch(rwdt: Rwdt) -> ! {
    watchdog::run(rwdt).await
}

#[embassy_executor::task]
async fn pulse() -> ! {
    watchdog::pulse().await
}

#[cfg(not(feature = "mini"))]
#[embassy_executor::task]
async fn receive(mut receiver: Receiver) -> ! {
    receiver.run().await
}

#[cfg(not(feature = "mini"))]
#[embassy_executor::task]
async fn learner(grouper: &'static mut Grouper) -> ! {
    learn::run(grouper).await
}

#[embassy_executor::task]
async fn net_runner(mut runner: Runner<'static, NetDriver>) -> ! {
    runner.run().await
}

#[cfg(feature = "wifi")]
#[embassy_executor::task]
async fn wifi_station(controller: WifiController<'static>) -> ! {
    wifi::run(controller).await
}

#[embassy_executor::task]
async fn mdns_responder(stack: Stack, identity: &'static Identity, buffers: &'static mut mdns::Buffers) -> ! {
    mdns::run(stack, identity, HTTP_PORT, VERSION, buffers).await
}

#[embassy_executor::task(pool_size = control::CONNECTIONS)]
async fn controller(
    n: usize,
    stack: Stack,
    greeting: Hello<'static>,
    buffers: &'static mut control::Buffers,
    line: &'static control::LineLock,
) -> ! {
    control::run(n, stack, greeting, buffers, line).await
}

#[embassy_executor::task]
async fn net_watch(stack: Stack) -> ! {
    loop {
        stack.wait_config_up().await;
        match stack.config_v4() {
            Some(cfg) => info!("address {}", ipv4_config(&cfg)),
            None => info!("address set"),
        }
        stack.wait_config_down().await;
        warn!("address lost");
    }
}

fn ipv4_config(cfg: &StaticConfigV4) -> Ipv4Config {
    Ipv4Config { address: cfg.address.address(), prefix_len: cfg.address.prefix_len(), gateway: cfg.gateway }
}

/// What does not change until the next boot.
#[derive(Clone, Copy)]
struct About {
    identity: &'static Identity,
    last_reset: ResetReason,
    settings: &'static Settings,
}

/// What `/status` reports on.
#[derive(Clone, Copy)]
struct Board {
    stack: Stack,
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

/// What an HTTP worker works with, besides its buffers.
struct Worker {
    board: Board,
    large: &'static LargeRequestLock,
    client: Client,
}

#[embassy_executor::task(pool_size = HTTP_WORKERS)]
async fn http_worker(mut worker: Worker, buffers: &'static mut WorkerBuffers) -> ! {
    loop {
        connection(&mut worker, buffers).await;
    }
}

/// Waits for a client, serves its request and hangs up.
async fn connection(worker: &mut Worker, buffers: &mut WorkerBuffers) {
    let WorkerBuffers { rx, tx, request, response } = buffers;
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

#[embassy_executor::task]
async fn console(uart: Uart<'static, Async>, client: Client, store: &'static mut Store) -> ! {
    converse(uart, Console { client, store }).await
}

/// What the commands work with.
struct Console {
    client: Client,
    store: &'static mut Store,
}

/// Reads lines from the terminal and runs them, forever.
async fn converse(mut uart: Uart<'static, Async>, mut console: Console) -> ! {
    greet();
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
                run(&line, &mut console).await;
            }
        }
    }
}

// As for the HTTP workers, the printing is kept out of the async functions.
fn greet() {
    println!(
        "Type a channel 0-{} to select it, {SEND_USAGE}, {RECEIVER_COMMANDS}net, or reboot, and press Enter.",
        Channel::COUNT - 1
    );
    log_selected(Channel::FIRST);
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

/// What a console command leaves to wait for.
enum Waiting {
    Send { lane: Channel, code: Code, hold_ms: u32 },
    Learn,
    Loopback(Channel),
}

/// Runs a console command; a send is queued behind the HTTP requests for its channel.
async fn run(line: &str, console: &mut Console) {
    let waiting = start(line, console.store);
    let client = &mut console.client;
    match waiting {
        Some(Waiting::Send { lane, code, hold_ms }) => {
            let sent = send_key(client, lane, code, hold_ms).await;
            log_console_send(lane, code, hold_ms, sent);
        }
        Some(Waiting::Learn) => {
            let after = learn::latest().await;
            log_learning();
            match learn::wait_after(after, Instant::now() + CONSOLE_LEARN_TIMEOUT).await {
                Some(seq) => print_capture(&*LEARNED.lock().await, seq),
                None => log_no_capture(),
            }
        }
        Some(Waiting::Loopback(lane)) => loop_back(client, lane).await,
        None => {}
    }
}

/// Does all of a command that needs no waiting, which keeps the settings out of the task.
fn start(line: &str, store: &mut Store) -> Option<Waiting> {
    match parse_command(line) {
        Ok(Command::Send { lane, code, hold_ms }) => return Some(Waiting::Send { lane, code, hold_ms }),
        Ok(Command::Learn) => return Some(Waiting::Learn),
        Ok(Command::Loopback(lane)) => return Some(Waiting::Loopback(lane)),
        Ok(Command::Select(ch)) => {
            arbiter::select(ch);
            log_selected(ch);
        }
        Ok(Command::ShowNet) => print_settings(store.saved()),
        Ok(Command::SetNet(change)) => save_settings(store, change),
        Ok(Command::Reboot) => reset::restart(Cause::Reboot),
        Err(e) => log_command_error(line, e),
    }
    None
}

fn print_settings(settings: &Settings) {
    println!("{settings}");
    #[cfg(feature = "wifi")]
    {
        let (most, size) = wifi::heap_use();
        println!("link {}, at most {most} of {size} bytes of heap used since boot", link_status());
    }
}

fn save_settings(store: &mut Store, change: NetChange) {
    let settings = change.apply(store.saved().clone());
    match store.save(settings) {
        Ok(()) => println!("saved, for the next boot (type reboot): {}", store.saved()),
        Err(e) => log_not_saved(&e),
    }
}

fn log_not_saved(e: &StoreError) {
    error!("network settings not saved: {e:?}");
}

/// Sends one key and waits for its end.
async fn send_key(client: &mut Client, lane: Channel, code: Code, hold_ms: u32) -> Result<Outcome, SendError> {
    client.send_key(lane, code, hold_ms).await?;
    Ok(client.ended().await)
}

/// Sends every protocol on `lane`, whose LED must be at the receivers, and compares what the
/// learner sees with what was sent. Nothing else may be sent on `lane` meanwhile.
async fn loop_back(client: &mut Client, lane: Channel) {
    let mut failed = 0;
    for code in loopback::codes() {
        let after = learn::latest().await;
        let sent = send_key(client, lane, code, loopback::HOLD_MS).await;
        if !matches!(sent, Ok(Outcome::Sent { .. })) {
            log_console_send(lane, code, loopback::HOLD_MS, sent);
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

fn log_console_send(lane: Channel, code: Code, hold_ms: u32, sent: Result<Outcome, SendError>) {
    match sent {
        Ok(Outcome::Sent { duration_us, .. }) => {
            info!("sent {code} on {lane}, held {hold_ms} ms: {} ms of frames", duration_us / 1000);
        }
        Ok(Outcome::Cancelled) => warn!("send of {code} on {lane} cancelled"),
        Ok(Outcome::Failed) => error!("send of {code} on {lane} failed"),
        Err(e) => warn!("send of {code} on {lane} refused: {e}"),
    }
}

fn log_command_error(line: &str, e: CommandError) {
    warn!("{:?}: {e}", loggable(line));
}
