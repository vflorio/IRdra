//! The serial bench console: UART bytes into the line editor, commands onto the queue and the
//! learner. The editing and the parsing are in `irdra_core::api::console`.

#![deny(clippy::large_stack_frames)]

use embassy_time::{Duration, Instant};
use esp_hal::Async;
use esp_hal::uart::Uart;
use esp_println::{print, println};
use irdra_core::api::console::{
    Command, CommandError, Edit, Line, LineEditor, NetChange, RECEIVER_COMMANDS, SEND_USAGE, loggable, parse_command,
};
use irdra_core::api::history::History;
use irdra_core::ir::loopback::{self, Mismatch, Seen};
use irdra_core::jobs::sched::Outcome;
use irdra_core::jobs::send::SendError;
use irdra_core::net::settings::Settings;
use irdra_core::{Channel, Code};
use log::{error, info, warn};

use crate::ir::arbiter::{self, Client};
use crate::ir::learn::{self, LEARNED};
#[cfg(feature = "wifi")]
use crate::net::link_status;
use crate::net::settings::{Store, StoreError};
#[cfg(feature = "wifi")]
use crate::net::wifi;
use crate::sys::reset::{self, Cause};

/// How long the console's `learn` waits for a key press.
const CONSOLE_LEARN_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the loopback check waits for a key to come back once it has been sent: the silence
/// that ends a press, and some margin.
const LOOPBACK_TIMEOUT: Duration = Duration::from_millis(600);

/// What the commands work with.
struct Console {
    client: Client,
    store: &'static mut Store,
}

/// Reads lines from the terminal and runs them, forever.
pub async fn run(mut uart: Uart<'static, Async>, client: Client, store: &'static mut Store) -> ! {
    let mut console = Console { client, store };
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
                execute(&line, &mut console).await;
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
async fn execute(line: &str, console: &mut Console) {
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
