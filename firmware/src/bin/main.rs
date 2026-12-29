//! IRdra firmware: the network, the HTTP API, the IR transmitter and the serial bench console.
//!
//! It is built for the full board, or for the mini with the feature `mini`: see `irdra_core::board`.
//! The network is Ethernet, or Wi-Fi with the feature `wifi`, which the mini always has.
//! What differs here is the wiring, in [`boot`]; the mini also has no `receiver` and no `learner`.
//!
//! Every decision is made in `irdra-core`; the tasks spawned here, most of them over the `run` of a
//! module of the `irdra` library, only move bytes:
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
use embassy_net::{DhcpConfig, Ipv4Cidr, Runner, StackResources, StaticConfigV4};
use embassy_sync::mutex::Mutex;
use embassy_time::Duration;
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
#[cfg(feature = "wifi")]
use esp_radio::wifi::{Interface, WifiController};
use esp_rtos::embassy::InterruptExecutor;
use irdra::VERSION;
use irdra::api::http::{self, About, HTTP_PORT, LARGE_REQUEST_BUFFER, LargeRequestLock, Worker};
use irdra::api::{console, control};
use irdra::ir::Outputs;
use irdra::ir::arbiter::{self, Client, HTTP_WORKERS};
#[cfg(not(feature = "mini"))]
use irdra::ir::learn;
#[cfg(not(feature = "mini"))]
use irdra::ir::rx::{self, Receiver};
use irdra::ir::tx::{Transmitter, TxMemory};
#[cfg(not(feature = "wifi"))]
use irdra::net::phy::BoardPhy;
use irdra::net::settings::Store;
#[cfg(feature = "wifi")]
use irdra::net::wifi;
use irdra::net::{BoardDriver, ipv4_config, mdns};
use irdra::sys::{journal, reset, watchdog};
use irdra_core::api::status::ResetReason;
use irdra_core::board;
#[cfg(not(feature = "mini"))]
use irdra_core::ir::capture::Grouper;
use irdra_core::jobs::control::{Hello, LINE_MAX};
use irdra_core::net::settings::{Addressing, Settings};
use irdra_core::net::{Identity, MacAddress};
use log::{error, info, warn};
use static_cell::{ConstStaticCell, StaticCell};

esp_bootloader_esp_idf::esp_app_desc!();

/// How long a DHCP server has to answer a request for an address before it is repeated.
const DHCP_DISCOVER_TIMEOUT: Duration = Duration::from_secs(2);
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
static MDNS_BUFFERS: ConstStaticCell<mdns::Buffers> = ConstStaticCell::new(mdns::Buffers::EMPTY);
static NET_RESOURCES: NetResources = NetResources(ConstStaticCell::new(StackResources::new()));

/// `StackResources` holds a raw pointer (the DHCP hostname), so it is not `Send` and cannot sit in a
/// static on its own.
struct NetResources(ConstStaticCell<StackResources<SOCKETS>>);

// SAFETY: the cell is taken once, by `main`, and the resources are then used only by the network
// stack, which runs on the single embassy executor of the first core.
unsafe impl Sync for NetResources {}

/// The memory of the HTTP server and of the control connection.
struct NetMemory {
    workers: [http::Buffers; HTTP_WORKERS],
    large_request: [u8; LARGE_REQUEST_BUFFER],
    control: [control::Buffers; control::CONNECTIONS],
    control_line: [u8; LINE_MAX],
}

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
static TX_MEMORY: ConstStaticCell<TxMemory> = ConstStaticCell::new(TxMemory::EMPTY);
/// The receiver's RMT entries (1 KiB), and the learner's grouper (two presses, about 4 KiB).
#[cfg(not(feature = "mini"))]
static RX_PULSES: ConstStaticCell<[PulseCode; rx::PULSES_MAX]> =
    ConstStaticCell::new([PulseCode::end_marker(); rx::PULSES_MAX]);
#[cfg(not(feature = "mini"))]
static GROUPER: ConstStaticCell<Grouper> = ConstStaticCell::new(Grouper::new());

#[esp_rtos::main]
async fn main(spawner: Spawner) -> ! {
    let kept = journal::init();
    let p = esp_hal::init(esp_hal::Config::default().with_cpu_clock(CpuClock::max()));
    boot(spawner, p, kept);
    core::future::pending().await
}

/// Starts the scheduler, sets up the hardware and spawns every task. `kept` lines of the journal
/// came through the reset.
fn boot(spawner: Spawner, p: Peripherals, kept: usize) {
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
    log_banner(identity, last_reset, kept);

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
    let wire = |rmt: irdra::ir::tx::RmtChannel| rmt.with_pin(p.GPIO33);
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

fn log_banner(identity: &Identity, last_reset: ResetReason, kept: usize) {
    info!("IRdra {VERSION} ({}), {} ({})", board::NAME, identity.hostname, identity.mac);
    info!("last reset: {}, {kept} lines of the journal kept", last_reset.name());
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
        let worker = Worker::new(stack, about, large, client);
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

#[embassy_executor::task(pool_size = HTTP_WORKERS)]
async fn http_worker(worker: Worker, buffers: &'static mut http::Buffers) -> ! {
    http::run(worker, buffers).await
}

#[embassy_executor::task]
async fn console(uart: Uart<'static, Async>, client: Client, store: &'static mut Store) -> ! {
    console::run(uart, client, store).await
}
