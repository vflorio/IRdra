//! Channel select test: type a channel number (0-15) on the serial console and press Enter.
//!
//! The firmware sets S0..S3 of the CD74HC4067 and keeps SIG (GPIO4) low, so no IR LED lights up:
//! check the select lines with a multimeter or a logic probe.

#![no_std]
#![no_main]
#![deny(
    clippy::mem_forget,
    reason = "mem::forget is generally not safe to do with esp_hal types, especially those \
    holding buffers for the duration of a data transfer."
)]
#![deny(clippy::large_stack_frames)]

use esp_backtrace as _;
use esp_hal::clock::CpuClock;
use esp_hal::gpio::{Level, Output, OutputConfig};
use esp_hal::main;
use esp_hal::uart::{self, Uart};
use esp_println::{print, println};
use irdra::Mux;
use irdra_core::Channel;
use log::{info, warn};

esp_bootloader_esp_idf::esp_app_desc!();

/// Longest line accepted from the console ("15" plus some slack for spaces).
const LINE_MAX: usize = 8;

#[main]
fn main() -> ! {
    esp_println::logger::init_logger_from_env();

    let config = esp_hal::Config::default().with_cpu_clock(CpuClock::max());
    let p = esp_hal::init(config);

    // SIG: held low, the IR pulse is not part of this test.
    let _sig = Output::new(p.GPIO4, Level::Low, OutputConfig::default());

    let cfg = OutputConfig::default();
    let mut mux = Mux::new(
        Output::new(p.GPIO33, Level::Low, cfg), // S0
        Output::new(p.GPIO32, Level::Low, cfg), // S1
        Output::new(p.GPIO16, Level::Low, cfg), // S2
        Output::new(p.GPIO13, Level::Low, cfg), // S3
    );

    // UART0 on the USB-serial bridge, same pins and 115200 baud the bootloader uses.
    let mut console = Uart::new(p.UART0, uart::Config::default())
        .expect("UART0 config")
        .with_rx(p.GPIO3)
        .with_tx(p.GPIO1);

    info!("IRdra channel select test");
    println!("Type a channel 0-{} and press Enter.", Channel::COUNT - 1);
    info!("selected {}", mux.current());

    let mut line = [0u8; LINE_MAX];
    let mut len = 0;
    loop {
        let mut byte = [0u8; 1];
        match console.read(&mut byte) {
            Ok(0) => continue,
            Ok(_) => {}
            Err(e) => {
                warn!("serial error: {e:?}");
                len = 0;
                continue;
            }
        }

        match byte[0] {
            b'\r' | b'\n' => {
                println!();
                if len > 0 {
                    handle(&line[..len], &mut mux);
                    len = 0;
                }
            }
            // Backspace / DEL
            0x08 | 0x7f if len > 0 => {
                len -= 1;
                print!("\x08 \x08");
            }
            b if len < LINE_MAX && (b.is_ascii_graphic() || b == b' ') => {
                line[len] = b;
                len += 1;
                print!("{}", b as char);
            }
            _ => {}
        }
    }
}

fn handle(line: &[u8], mux: &mut Mux<'_>) {
    let text = core::str::from_utf8(line).unwrap_or("").trim();
    let n = match text.parse::<u8>() {
        Ok(n) => n,
        Err(_) => {
            warn!("not a number: {text:?}");
            return;
        }
    };
    match Channel::try_from(n) {
        Ok(ch) => {
            mux.select(ch);
            info!("selected {ch}");
        }
        Err(e) => warn!("{e}"),
    }
}
