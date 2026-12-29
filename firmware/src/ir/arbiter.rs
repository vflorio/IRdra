//! The arbiter: the one task that owns the transmitter and the mux.
//!
//! The HTTP workers and the console queue jobs with their [`Client`] and wait for them to end; the
//! arbiter takes the next key the scheduler picks, transmits it, and tells the client whose job it
//! ends. All the deciding is in `irdra_core::jobs::queue`.

use core::sync::atomic::{AtomicBool, Ordering};

use embassy_futures::select::select3;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::mutex::Mutex;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Instant, Timer};
use irdra_core::jobs::control::Answer;
use irdra_core::jobs::queue::{CONTROL_TICKETS, Ended, Queue};
use irdra_core::jobs::sched::{Decision, LANES, Outcome, Ticket};
use irdra_core::jobs::send::{Id, SendError};
use irdra_core::{Channel, Code};
use log::error;

use crate::ir::tx::{Transmitter, TxError};
use crate::sys::watchdog::{self, Task};

/// The connections the HTTP server serves at once: two `/events` subscribers, a send and `/status`.
/// Whoever drives the board all day uses the control connection instead: see [`crate::api::control`].
pub const HTTP_WORKERS: usize = 4;

/// Those who can wait for a job: the HTTP workers and the console.
pub const CLIENTS: usize = HTTP_WORKERS + 1;
const _: () = assert!(CLIENTS <= CONTROL_TICKETS as usize);

/// The arbiter looks at its queue at least this often, so that the watchdog sees it alive.
const WAIT_MAX: Duration = Duration::from_secs(1);
/// How late it may be before it is taken for stuck; the transmitter checks in for every frame.
const ALLOWANCE: Duration = Duration::from_secs(5);

/// The jobs of every channel, the frames of their raw keys, and how the last ones of the control
/// connection ended (about 63 KiB).
static QUEUE: Mutex<CriticalSectionRawMutex, Queue> = Mutex::new(Queue::new());
/// How each client's job ended.
static ENDED: [Signal<CriticalSectionRawMutex, Outcome>; CLIENTS] = [const { Signal::new() }; CLIENTS];
/// A job of the control connection is over.
static TELL: Signal<CriticalSectionRawMutex, ()> = Signal::new();
/// New work for an arbiter that waits.
static QUEUED: Signal<CriticalSectionRawMutex, ()> = Signal::new();
/// A channel to select by hand, from the console.
static SELECT: Signal<CriticalSectionRawMutex, Channel> = Signal::new();

/// The right to queue a job and wait for its end, one at a time.
pub struct Client(u8);

/// Every client; may be taken once.
pub fn clients() -> [Client; CLIENTS] {
    static TAKEN: AtomicBool = AtomicBool::new(false);
    assert!(!TAKEN.swap(true, Ordering::Relaxed), "clients taken twice");
    // There are far fewer than 256.
    core::array::from_fn(|n| Client(n as u8))
}

impl Client {
    /// Queues the job in the body of a send request; returns its `id`. [`Self::ended`] must follow.
    pub async fn send(&mut self, lane: Channel, body: &[u8]) -> Result<Option<Id>, SendError> {
        let mut queue = QUEUE.lock().await;
        self.signal().reset();
        let id = queue.accept(Ticket(self.0), lane, body, now_us())?;
        QUEUED.signal(());
        Ok(id)
    }

    /// Queues a job of one key. [`Self::ended`] must follow.
    pub async fn send_key(&mut self, lane: Channel, code: Code, hold_ms: u32) -> Result<(), SendError> {
        let mut queue = QUEUE.lock().await;
        self.signal().reset();
        queue.accept_key(Ticket(self.0), lane, code, hold_ms, now_us())?;
        QUEUED.signal(());
        Ok(())
    }

    /// Waits for the end of the job queued last.
    pub async fn ended(&mut self) -> Outcome {
        self.signal().wait().await
    }

    fn signal(&self) -> &'static Signal<CriticalSectionRawMutex, Outcome> {
        &ENDED[usize::from(self.0)]
    }
}

/// Cancels the jobs of `lane`, but for the key being sent; returns how many.
pub async fn cancel(lane: Channel) -> usize {
    QUEUE.lock().await.cancel(lane, report)
}

/// Does what a line of the control connection asks, and writes the reply into `out`: see
/// `Queue::control`.
pub async fn control(line: &[u8], out: &mut [u8]) -> Answer {
    let len = QUEUE.lock().await.control(line, now_us(), out, report);
    // Not every line queues a job, but looking at the queue once more costs nothing.
    QUEUED.signal(());
    len
}

/// Writes the line for the next job of the control connection that is over; returns its length.
pub async fn tell(out: &mut [u8]) -> Option<usize> {
    QUEUE.lock().await.tell(out)
}

/// Waits until there may be something to [`tell`].
pub async fn told() {
    TELL.wait().await;
}

/// Jobs on each channel, the running one included.
pub async fn depths() -> [u8; LANES] {
    QUEUE.lock().await.depths()
}

/// Selects `ch` on the mux, after the key being sent if there is one. The next key of any other
/// channel moves the mux again.
pub fn select(ch: Channel) {
    SELECT.signal(ch);
}

fn report(ended: Ended) {
    match ENDED.get(usize::from(ended.ticket.0)) {
        Some(client) => client.signal(ended.outcome),
        None => TELL.signal(()),
    }
}

fn now_us() -> u64 {
    Instant::now().as_micros()
}

/// Sends every key as it is due, forever.
pub async fn run(mut tx: Transmitter) -> ! {
    loop {
        watchdog::check_in(Task::Arbiter, ALLOWANCE);
        if let Some(ch) = SELECT.try_take() {
            tx.select(ch);
        }
        let mut queue = QUEUE.lock().await;
        let wake_at = match queue.next(now_us()) {
            Decision::Send { lane, key, toggle } => {
                let hold_ms = key.hold_ms;
                let loaded = queue.load(key, toggle, tx.signal());
                drop(queue);
                let sent = match loaded {
                    Ok(()) => tx.send(lane, hold_ms).await,
                    Err(e) => Err(TxError::Frame(e)),
                };
                let mut queue = QUEUE.lock().await;
                let ended = match sent {
                    Ok(sent) => queue.sent(sent.start.as_micros(), sent.end.as_micros(), sent.gap_us),
                    Err(e) => {
                        log_failed(lane, &e);
                        queue.failed(now_us())
                    }
                };
                ended.into_iter().for_each(report);
                continue;
            }
            Decision::Wait { until_us } => Instant::from_micros(until_us),
            // Busy cannot be: every key sent was reported just above.
            Decision::Idle | Decision::Busy => Instant::MAX,
        };
        drop(queue);
        let wake_at = wake_at.min(Instant::now() + WAIT_MAX);
        select3(Timer::at(wake_at), QUEUED.wait(), selection()).await;
    }
}

/// Waits for a channel to be selected by hand, and leaves it for [`run`] to take.
async fn selection() {
    SELECT.signal(SELECT.wait().await);
}

fn log_failed(lane: Channel, e: &TxError) {
    error!("send on {lane} failed: {e:?}");
}
