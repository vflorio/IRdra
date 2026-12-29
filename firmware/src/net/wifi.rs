//! Wi-Fi: the radio, the heap its driver needs, and the task that keeps the board on its network.
//!
//! The driver is the one part of the firmware that allocates. Its heap is of a fixed size, and when a
//! burst of frames fills it the driver drops frames, which TCP sends again.

use core::cell::Cell;

use embassy_futures::select::{Either, select};
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_time::{Duration, Instant, Timer};
use esp_hal::peripherals::WIFI;
use esp_radio::wifi::sta::StationConfig;
use esp_radio::wifi::{
    AuthenticationMethodConfig, Config, ConnectionError, ControllerConfig, DisconnectReason, Interface, PowerSaveMode,
    WifiController, WifiError,
};
use irdra_core::net::LinkStatus;
use irdra_core::net::wifi::{Backoff, WifiNetwork};
use log::{error, info, warn};

use crate::sys::counters::LINK_DROPS;

/// The heap, in two pieces: what the network buffers leave of `dram2`, and the rest in the main DRAM.
///
/// The driver takes 45 KiB as it starts, 4 to 9 more under load.
const HEAP_DRAM2: usize = 58 * 1024;
const HEAP_DRAM: usize = 6 * 1024;

/// Frames the driver may hold at once in each direction, on the heap. Its default, 32, is more than
/// the heap has room for.
const DYNAMIC_BUFFERS: u16 = 12;

/// How often the strength of the signal is read, for `/status`.
const SIGNAL_PERIOD: Duration = Duration::from_secs(5);

static LINK: Mutex<CriticalSectionRawMutex, Cell<LinkStatus>> = Mutex::new(Cell::new(LinkStatus::Down));

/// The link, for `/status`.
pub fn link_status() -> LinkStatus {
    LINK.lock(Cell::get)
}

/// Starts the radio, set to join `network`. The scheduler must be running.
#[expect(
    clippy::large_stack_frames,
    reason = "runs once, at boot; clippy adds up every step of the builders as a value of its own: \
    `ControllerConfig` (248 bytes) three times, `StationConfig` (116) three times, `Config` (224)"
)]
pub fn start(
    wifi: WIFI<'static>,
    network: Option<&WifiNetwork>,
) -> Result<(WifiController<'static>, Interface), WifiError> {
    esp_alloc::heap_allocator!(#[esp_hal::ram(reclaimed)] size: HEAP_DRAM2);
    esp_alloc::heap_allocator!(size: HEAP_DRAM);
    let config =
        ControllerConfig::default().with_dynamic_rx_buf_num(DYNAMIC_BUFFERS).with_dynamic_tx_buf_num(DYNAMIC_BUFFERS);
    let mut controller = WifiController::new(wifi, config)?;
    // Or the board would hear a request only at the next beacon, up to 0.1 s late.
    controller.set_power_saving(PowerSaveMode::None)?;
    if let Some(network) = network {
        let station = StationConfig::default()
            .with_ssid(network.ssid().try_into()?)
            .with_authentication(AuthenticationMethodConfig::Wpa2Personal(network.password().try_into()?));
        controller.set_config(&Config::Station(station))?;
    }
    Ok((controller, Interface::station()))
}

/// Joins the network, and joins it again whenever it is lost, forever.
pub async fn run(mut controller: WifiController<'static>) -> ! {
    let mut backoff = Backoff::default();
    loop {
        let started = Instant::now();
        match controller.connect_async().await {
            Ok(_) => {
                backoff.reset();
                log_joined(started, observe(&controller));
                let reason = lost(&controller).await;
                set_link(LinkStatus::Down);
                LINK_DROPS.add_one();
                log_lost(reason);
            }
            Err(e) => log_not_joined(&e),
        }
        Timer::after_secs(backoff.next_s().into()).await;
    }
}

/// Keeps the strength of the signal up to date until the network is lost; returns why it was, if the
/// driver says.
async fn lost(controller: &WifiController<'static>) -> Option<DisconnectReason> {
    loop {
        // The first resolves at once if the network was lost between two turns of the loop.
        match select(controller.wait_for_disconnect_async(), Timer::after(SIGNAL_PERIOD)).await {
            Either::First(info) => return info.ok().map(|info| info.reason),
            Either::Second(()) => observe(controller),
        };
    }
}

/// Reads the strength of the signal.
fn observe(controller: &WifiController<'static>) -> LinkStatus {
    // In dBm it is never out of range; without a reading, the weakest there is.
    let signal_dbm = controller.rssi().ok().and_then(|dbm| i8::try_from(dbm).ok()).unwrap_or(i8::MIN);
    let link = LinkStatus::Wifi { signal_dbm };
    set_link(link);
    link
}

fn set_link(link: LinkStatus) {
    LINK.lock(|cell| cell.set(link));
}

/// The most the driver has had of its heap since boot, and its size, in bytes.
pub fn heap_use() -> (usize, usize) {
    let stats = esp_alloc::HEAP.stats();
    (stats.max_usage, stats.size)
}

fn log_joined(started: Instant, link: LinkStatus) {
    info!("Wi-Fi joined in {} ms, link {link}", started.elapsed().as_millis());
}

fn log_lost(reason: Option<DisconnectReason>) {
    warn!("Wi-Fi lost: {reason:?}");
}

/// The reason alone: the rest of the error has the name of the network.
fn log_not_joined(e: &ConnectionError) {
    match e {
        ConnectionError::Failed(info) => warn!("Wi-Fi not joined: {:?}", info.reason),
        e => error!("Wi-Fi not joined: {e:?}"),
    }
}
