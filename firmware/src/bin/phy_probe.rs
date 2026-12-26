//! Ethernet PHY probe: starts the 50 MHz RMII clock on GPIO17, powers the PHY, finds it on the MDIO
//! bus, prints its identity and strap configuration, then reports the link state and the frames
//! received from the network once per second.
//!
//! Order matters: the LAN8710A's nRST is only pulled up (no capacitor), so it leaves reset as soon
//! as it is powered, and it must already have its reference clock by then. The PHY is therefore
//! powered (GPIO12) only after the EMAC has started the clock.
//!
//! Flash it with `./flash.sh -b phy-probe -m` and plug a network cable.

#![no_std]
#![no_main]

use core::task::Context;

use esp_backtrace as _;
// For `custom_halt`, which esp-backtrace calls after a panic: here too, the board restarts.
use esp_hal::clock::CpuClock;
use esp_hal::delay::Delay;
use esp_hal::efuse;
use esp_hal::ethernet::clock::ApllClock;
use esp_hal::ethernet::mac::LinkState;
use esp_hal::ethernet::phy::generic::GenericPhy;
use esp_hal::ethernet::phy::{BMCR, BMSR, MdioBus, PHYIDR1, PHYIDR2, Phy, PhyError};
use esp_hal::ethernet::{Ethernet, EthernetDmaStorage, RmiiPinBundle};
use esp_hal::gpio::{Level, Output, OutputConfig};
use esp_hal::main;
use irdra as _;
use log::{error, info, warn};

esp_bootloader_esp_idf::esp_app_desc!();

/// LAN8710A "Special Modes" register: MODE[7:5], PHYAD[4:0] as latched from the straps.
const SPECIAL_MODES: u8 = 18;
/// LAN8710A "PHY Special Control/Status" register: speed indication in bits 4:2.
const SPECIAL_STATUS: u8 = 31;

/// Powers the PHY, scans the MDIO bus and logs every PHY found, then hands over to the generic
/// driver. Runs inside `Ethernet::new`, after the RMII clock has been started.
struct ProbePhy {
    inner: GenericPhy,
    power: Output<'static>,
    /// Whether the speed of the current link has been logged.
    reported: bool,
}

impl Phy for ProbePhy {
    fn init<M: MdioBus>(&mut self, mdio: &mut M) -> Result<(), PhyError> {
        let delay = Delay::new();
        info!("RMII clock running, powering the PHY (GPIO12)");
        self.power.set_low();
        delay.delay_millis(20);
        self.power.set_high();
        delay.delay_millis(50);

        let mut found = None;
        for addr in 0..32 {
            let id1 = mdio.read(addr, PHYIDR1);
            let id2 = mdio.read(addr, PHYIDR2);
            if id1 == 0 || id1 == 0xffff {
                continue;
            }
            let oui = (u32::from(id1) << 6) | u32::from(id2 >> 10);
            info!(
                "PHY at address {addr}: ID {id1:04x}:{id2:04x} (OUI {oui:06x}, model {:#04x}, revision {})",
                (id2 >> 4) & 0x3f,
                id2 & 0xf
            );
            found.get_or_insert(addr);
        }
        let Some(addr) = found else {
            error!("no PHY answers on MDIO");
            return Err(PhyError::NotFound);
        };

        let modes = mdio.read(addr, SPECIAL_MODES);
        info!(
            "BMCR {:04x}, BMSR {:04x}, straps: MODE {:03b}, PHYAD {}",
            mdio.read(addr, BMCR),
            mdio.read(addr, BMSR),
            (modes >> 5) & 0b111,
            modes & 0x1f
        );

        self.inner = GenericPhy::new(addr);
        self.inner.init(mdio)
    }

    fn poll_link<M: MdioBus>(&mut self, mdio: &mut M, cx: Option<&mut Context<'_>>) -> LinkState {
        let link = self.inner.poll_link(mdio, cx);
        if link.up == self.reported {
            return link;
        }
        self.reported = link.up;
        if link.up {
            let speed = (mdio.read(self.inner.address(), SPECIAL_STATUS) >> 2) & 0b111;
            info!("PHY speed indication {speed:03b} (001 10M half, 101 10M full, 010 100M half, 110 100M full)");
        }
        link
    }

    fn address(&self) -> u8 {
        self.inner.address()
    }
}

#[main]
fn main() -> ! {
    esp_println::logger::init_logger_from_env();
    let p = esp_hal::init(esp_hal::Config::default().with_cpu_clock(CpuClock::max()));
    let delay = Delay::new();

    // Keep the IR pulse line low: this probe must not light any LED.
    let _sig = Output::new(p.GPIO33, Level::Low, OutputConfig::default());

    info!("IRdra PHY probe");
    let power = Output::new(p.GPIO12, Level::Low, OutputConfig::default());

    // The Ethernet MAC address is the base MAC + 3, as in ESP-IDF.
    let mut mac = [0u8; 6];
    mac.copy_from_slice(efuse::base_mac_address().as_bytes());
    mac[5] = mac[5].wrapping_add(3);

    info!("starting the RMII clock on GPIO17 and the EMAC");
    let storage = alloc_storage();
    let mut eth = match Ethernet::new(
        p.ETH,
        storage,
        mac,
        ProbePhy { inner: GenericPhy::new_auto(), power, reported: false },
        RmiiPinBundle {
            clock: ApllClock::new(p.GPIO17),
            rxd0: p.GPIO25,
            rxd1: p.GPIO26,
            rx_dv: p.GPIO27,
            txd0: p.GPIO19,
            txd1: p.GPIO22,
            tx_en: p.GPIO21,
            mdc: p.GPIO23,
            mdio: p.GPIO18,
        },
    ) {
        Ok(eth) => eth,
        Err(e) => {
            error!("Ethernet init failed: {e:?}");
            loop {
                delay.delay_millis(1000);
            }
        }
    };
    info!("EMAC up, MAC {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}", mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]);

    let mut last: Option<LinkState> = None;
    loop {
        let link = eth.poll_link(None);
        if last != Some(link) {
            if link.up {
                info!("link up: {:?} {:?}", link.speed, link.duplex);
                eth.set_speed(link.speed);
                eth.set_duplex(link.duplex);
            } else {
                warn!("link down");
            }
            last = Some(link);
        }

        let (mut frames, mut bytes) = (0u32, 0usize);
        for _ in 0..1000 {
            let Ok(frame) = eth.receive() else { break };
            bytes += frame.len();
            frames += 1;
            eth.pop_rx();
        }
        if frames > 0 {
            info!("received {frames} frames, {bytes} bytes");
        }
        delay.delay_millis(1000);
    }
}

/// DMA descriptors and buffers, in a static so they live as long as the driver and stay off the
/// stack (about 18 KiB).
fn alloc_storage() -> &'static mut EthernetDmaStorage<8, 4> {
    static mut STORAGE: EthernetDmaStorage<8, 4> = EthernetDmaStorage::new();
    // SAFETY: called once, from main, before anything else can reach STORAGE.
    #[allow(static_mut_refs)]
    unsafe {
        &mut STORAGE
    }
}
