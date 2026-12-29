//! The mDNS responder: `irdra_core::net::mdns` over a UDP socket.

use embassy_futures::select::select;
use embassy_net::Stack;
use embassy_net::udp::{PacketMetadata, SendError, UdpMetadata, UdpSocket};
use embassy_time::{Duration, Timer};
use esp_hal::rng::Rng;
use irdra_core::net::Identity;
use irdra_core::net::mdns::{self, GROUP, Host, PACKET_MAX, PORT};
use log::warn;

/// Largest query received: what fits in an Ethernet frame. A longer one is dropped by the socket.
const QUERY_MAX: usize = 1_472;

/// A new address is announced twice, this far apart, in case the first packet is lost.
const ANNOUNCEMENTS: u32 = 2;
const ANNOUNCEMENT_PERIOD: Duration = Duration::from_secs(1);

/// How long an answer that other boards give too waits, at random: from 20 to 120 ms.
const SHARED_DELAY_MIN_MS: u32 = 20;
const SHARED_DELAY_SPREAD_MS: u32 = 100;

/// The buffers of the responder (about 3 KiB), for a static.
pub struct Buffers {
    rx_meta: [PacketMetadata; 4],
    rx: [u8; QUERY_MAX],
    tx_meta: [PacketMetadata; 2],
    tx: [u8; PACKET_MAX],
    answer: [u8; PACKET_MAX],
}

impl Buffers {
    /// Empty buffers, for the static. A constant rather than a function, so that they are never
    /// built on the stack.
    pub const EMPTY: Self = Self {
        rx_meta: [PacketMetadata::EMPTY; 4],
        rx: [0; QUERY_MAX],
        tx_meta: [PacketMetadata::EMPTY; 2],
        tx: [0; PACKET_MAX],
        answer: [0; PACKET_MAX],
    };
}

/// Announces the board each time it gets an address, and answers the queries about it, forever.
pub async fn run(
    stack: Stack<'static>,
    identity: &'static Identity,
    http_port: u16,
    version: &'static str,
    buffers: &'static mut Buffers,
) -> ! {
    let Buffers { rx_meta, rx, tx_meta, tx, answer } = buffers;
    let mut socket = UdpSocket::new(stack, rx_meta, rx, tx_meta, tx);
    // As RFC 6762 wants, so that a host can tell that a packet did not come through a router.
    socket.set_hop_limit(Some(255));
    if let Err(e) = socket.bind(PORT) {
        warn!("mDNS off, socket not bound: {e:?}");
    }
    if let Err(e) = stack.join_multicast_group(GROUP) {
        warn!("mDNS off, multicast group not joined: {e:?}");
    }
    loop {
        stack.wait_config_up().await;
        if let Some(cfg) = stack.config_v4() {
            let host =
                Host { hostname: identity.hostname.as_str(), address: cfg.address.address(), http_port, version };
            let served = async {
                announce(&socket, &host, answer).await;
                serve(&mut socket, &host, answer).await
            };
            select(served, stack.wait_config_down()).await;
        }
        stack.wait_config_down().await;
    }
}

async fn announce(socket: &UdpSocket<'_>, host: &Host<'_>, packet: &mut [u8]) {
    let Some(len) = mdns::announcement(host, packet) else { return };
    for _ in 0..ANNOUNCEMENTS {
        log_unsent(socket.send_to(&packet[..len], (GROUP, PORT)).await);
        Timer::after(ANNOUNCEMENT_PERIOD).await;
    }
}

async fn serve(socket: &mut UdpSocket<'_>, host: &Host<'_>, packet: &mut [u8]) -> ! {
    loop {
        let (from, answer) = socket
            .recv_from_with(|query, UdpMetadata { endpoint: from, .. }| {
                (from, mdns::answer(query, from.port, host, packet))
            })
            .await;
        let Some(answer) = answer else { continue };
        if answer.shared {
            let delay_ms = SHARED_DELAY_MIN_MS + Rng::new().random() % SHARED_DELAY_SPREAD_MS;
            Timer::after_millis(delay_ms.into()).await;
        }
        let packet = &packet[..answer.len];
        log_unsent(match from.port {
            PORT => socket.send_to(packet, (GROUP, PORT)).await,
            _ => socket.send_to(packet, from).await,
        });
    }
}

// Out of the async functions, as in `api::http`: formatting counts towards their stack frames.
fn log_unsent(sent: Result<(), SendError>) {
    if let Err(e) = sent {
        warn!("mDNS packet not sent: {e:?}");
    }
}
