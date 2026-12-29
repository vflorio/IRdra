//! The board's log as a controller reads it: the last [`SLOTS`] lines, numbered, in memory that a
//! reset leaves alone.
//!
//! The firmware keeps the journal in RTC memory, which keeps its content through every reset but a
//! power-on, so after a watchdog reset or a panic the lines that led to it are still there. Every
//! line has a slot of its own, number `seq % SLOTS`, and a CRC: a slot that a reset cut short, or
//! the noise of the memory after a power-on, fails it and is dropped alone. Any bytes make a valid
//! [`Journal`], as memory that is not initialised at boot requires; [`Journal::recover`] tells the
//! lines from the noise.
//!
//! Lines are numbered from 1, and the numbers go on through resets; after a power-on, or when no
//! line survived, they start from 1 again. A controller that asks for the lines after a number the
//! journal has not reached gets them all: see [`Journal::resume`].

use serde::Serialize;

use crate::crc::crc32_of;

/// The lines kept: the oldest is overwritten by the next.
pub const SLOTS: usize = 64;
/// The longest text of a line, in bytes; a longer one is cut, and ends with [`ELLIPSIS`].
pub const TEXT_MAX: usize = 78;
/// What ends a text that was cut.
pub const ELLIPSIS: &str = "…";
/// The longest line as [`Line::render`] writes it, its end included.
pub const RENDERED_MAX: usize = 256;

/// `len` of a slot that holds no line.
const EMPTY_LEN: u8 = u8::MAX;

/// How much a line matters, as the `log` crate has it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

impl Level {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warn => "warn",
            Self::Info => "info",
            Self::Debug => "debug",
            Self::Trace => "trace",
        }
    }

    const fn code(self) -> u8 {
        match self {
            Self::Error => 1,
            Self::Warn => 2,
            Self::Info => 3,
            Self::Debug => 4,
            Self::Trace => 5,
        }
    }

    const fn from_code(code: u8) -> Option<Self> {
        match code {
            1 => Some(Self::Error),
            2 => Some(Self::Warn),
            3 => Some(Self::Info),
            4 => Some(Self::Debug),
            5 => Some(Self::Trace),
            _ => None,
        }
    }
}

/// One line, as it sits in memory: integers only, so that any bytes are a slot.
#[derive(Clone, Copy)]
#[repr(C)]
struct Slot {
    seq: u32,
    /// CRC-32 of the rest, `text` as far as `len`.
    check: u32,
    /// Since the boot the line was written in.
    ms: u64,
    level: u8,
    len: u8,
    text: [u8; TEXT_MAX],
}

const _: () = assert!(size_of::<Slot>() == 96);

impl Slot {
    const EMPTY: Self = Self { seq: 0, check: 0, ms: 0, level: 0, len: EMPTY_LEN, text: [0; TEXT_MAX] };

    fn crc(&self) -> u32 {
        let text = self.text.get(..usize::from(self.len)).unwrap_or_default();
        crc32_of(&[&self.seq.to_le_bytes(), &self.ms.to_le_bytes(), &[self.level, self.len], text])
    }

    /// Whether the slot holds a whole line, and the one that belongs at `index`.
    fn is_line_at(&self, index: usize) -> bool {
        self.seq != 0
            && slot_index(self.seq) == index
            && usize::from(self.len) <= TEXT_MAX
            && Level::from_code(self.level).is_some()
            && core::str::from_utf8(&self.text[..usize::from(self.len)]).is_ok()
            && self.check == self.crc()
    }
}

fn slot_index(seq: u32) -> usize {
    seq as usize % SLOTS
}

/// The journal, about 6 KiB.
#[repr(C)]
pub struct Journal {
    /// The number of the next line.
    next: u32,
    /// The number of the first line written since the boot: those before came from earlier boots.
    boot: u32,
    slots: [Slot; SLOTS],
}

impl Journal {
    /// No lines yet.
    pub const EMPTY: Self = Self { next: 1, boot: 1, slots: [Slot::EMPTY; SLOTS] };

    /// Keeps the whole lines that the memory holds, drops the rest, and numbers the next line after
    /// the last one kept; returns how many were kept. Call it once at boot, before any line is
    /// written.
    pub fn recover(&mut self) -> usize {
        let mut kept = 0;
        let mut last = 0;
        for (index, slot) in self.slots.iter_mut().enumerate() {
            if slot.is_line_at(index) {
                kept += 1;
                last = last.max(slot.seq);
            } else {
                *slot = Slot::EMPTY;
            }
        }
        self.next = last + 1;
        self.boot = self.next;
        // A line older than the window of the last ones can only be noise that passed the CRC.
        let first = self.window_start();
        for slot in &mut self.slots {
            if slot.len != EMPTY_LEN && slot.seq < first {
                *slot = Slot::EMPTY;
                kept -= 1;
            }
        }
        kept
    }

    /// Writes a line, `ms` after the boot, over the oldest if there is no room; returns its number.
    /// Control characters become spaces, so that the line stays one line wherever it goes.
    pub fn write(&mut self, level: Level, ms: u64, text: &str) -> u32 {
        let seq = self.next;
        let slot = &mut self.slots[slot_index(seq)];
        slot.seq = seq;
        slot.ms = ms;
        slot.level = level.code();
        slot.len = store(text, &mut slot.text);
        // Last: a slot that a reset cuts short fails its CRC.
        slot.check = slot.crc();
        self.next = seq.checked_add(1).unwrap_or(1);
        seq
    }

    /// The number of the next line.
    pub fn next(&self) -> u32 {
        self.next
    }

    /// The number of the oldest line kept, or [`Self::next`] when there is none.
    pub fn first(&self) -> u32 {
        (self.window_start()..self.next).find(|&seq| self.line(seq).is_some()).unwrap_or(self.next)
    }

    /// The oldest line kept after line `after`, or the oldest of all for `None`. Lines that were
    /// overwritten are skipped: the numbers say how many.
    pub fn after(&self, after: Option<u32>) -> Option<Line> {
        let from = after.map_or(0, |seq| seq.saturating_add(1)).max(self.window_start());
        (from..self.next).find_map(|seq| self.line(seq))
    }

    /// Where to start for a controller that has seen the lines up to `after`: there, unless the
    /// journal has not reached that number, which means it started over and every line is new.
    pub fn resume(&self, after: Option<u32>) -> Option<u32> {
        after.filter(|&seq| seq < self.next)
    }

    fn line(&self, seq: u32) -> Option<Line> {
        let slot = self.slots.get(slot_index(seq))?;
        let text = slot.text.get(..usize::from(slot.len))?;
        if slot.seq != seq {
            return None;
        }
        Some(Line {
            seq,
            ms: slot.ms,
            level: Level::from_code(slot.level)?,
            text: core::str::from_utf8(text).ok()?.try_into().ok()?,
            earlier: seq < self.boot,
        })
    }

    /// The number of the oldest line there may still be room for.
    fn window_start(&self) -> u32 {
        self.next.saturating_sub(SLOTS as u32).max(1)
    }
}

/// Copies `text` into a slot's, cut to fit and without control characters; returns its length.
fn store(text: &str, out: &mut [u8; TEXT_MAX]) -> u8 {
    let room = if text.len() <= TEXT_MAX { TEXT_MAX } else { TEXT_MAX - ELLIPSIS.len() };
    let mut len = 0;
    for c in text.chars() {
        let c = if c.is_control() { ' ' } else { c };
        let n = c.len_utf8();
        if len + n > room {
            break;
        }
        c.encode_utf8(&mut out[len..len + n]);
        len += n;
    }
    if text.len() > TEXT_MAX {
        out[len..len + ELLIPSIS.len()].copy_from_slice(ELLIPSIS.as_bytes());
        len += ELLIPSIS.len();
    }
    // At most TEXT_MAX.
    len as u8
}

/// A line of the journal, copied out of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    pub seq: u32,
    /// Since the boot the line was written in.
    pub ms: u64,
    pub level: Level,
    pub text: heapless::String<TEXT_MAX>,
    /// Written before the last boot.
    pub earlier: bool,
}

#[derive(Serialize)]
struct Rendered<'a> {
    log: Body<'a>,
}

#[derive(Serialize)]
struct Body<'a> {
    seq: u32,
    ms: u64,
    level: &'a str,
    text: &'a str,
    #[serde(skip_serializing_if = "core::ops::Not::not")]
    earlier: bool,
}

impl Line {
    /// Writes the line as the controller and `GET /logs` get it, its end included, into `out`, of
    /// [`RENDERED_MAX`] bytes; returns its length.
    ///
    /// ```json
    /// {"log":{"seq":1235,"ms":5021,"level":"warn","text":"Wi-Fi lost: …"}}
    /// ```
    ///
    /// `earlier` is there, and `true`, for a line written before the last boot, whose `ms` counts
    /// from that boot.
    pub fn render(&self, out: &mut [u8]) -> usize {
        let body =
            Body { seq: self.seq, ms: self.ms, level: self.level.name(), text: &self.text, earlier: self.earlier };
        let Some(room) = out.len().checked_sub(1) else { return 0 };
        match serde_json_core::to_slice(&Rendered { log: body }, &mut out[..room]) {
            Ok(n) => {
                out[n] = b'\n';
                n + 1
            }
            // It fits in RENDERED_MAX: see the tests.
            Err(_) => 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn journal() -> Box<Journal> {
        Box::new(Journal::EMPTY)
    }

    fn texts(journal: &Journal) -> Vec<String> {
        let mut out = Vec::new();
        let mut after = None;
        while let Some(line) = journal.after(after) {
            after = Some(line.seq);
            out.push(format!("{} {}", line.seq, line.text));
        }
        out
    }

    /// The journal's bytes, as RTC memory would hold them.
    fn bytes(journal: &mut Journal) -> &mut [u8] {
        // SAFETY: a Journal is integers only, without padding.
        unsafe { core::slice::from_raw_parts_mut((journal as *mut Journal).cast::<u8>(), size_of::<Journal>()) }
    }

    #[test]
    fn lines_are_numbered_and_the_oldest_overwritten() {
        let mut j = journal();
        assert_eq!((j.first(), j.next(), j.after(None)), (1, 1, None));
        for n in 1..=SLOTS as u32 + 3 {
            assert_eq!(j.write(Level::Info, u64::from(n), &format!("line {n}")), n);
        }
        assert_eq!((j.first(), j.next()), (4, SLOTS as u32 + 4));
        let all = texts(&j);
        assert_eq!((all.len(), all[0].as_str()), (SLOTS, "4 line 4"));
        // Line 2 is gone: the next after it is the oldest kept.
        assert_eq!(j.after(Some(2)).unwrap().seq, 4);
        assert_eq!(j.after(Some(10)).unwrap().seq, 11);
        assert_eq!(j.after(Some(SLOTS as u32 + 3)), None);
        let line = j.after(Some(4)).unwrap();
        assert_eq!((line.ms, line.level, line.earlier), (5, Level::Info, false));
    }

    #[test]
    fn texts_are_cut_and_kept_on_one_line() {
        let mut j = journal();
        j.write(Level::Warn, 0, "two\nlines\tand a \u{7}bell");
        let long = "é".repeat(TEXT_MAX);
        j.write(Level::Error, 0, &long);
        j.write(Level::Info, 0, &"x".repeat(TEXT_MAX));
        let lines = [j.after(None).unwrap(), j.after(Some(1)).unwrap(), j.after(Some(2)).unwrap()];
        assert_eq!(lines[0].text, "two lines and a  bell");
        let cut = &lines[1].text;
        assert!(cut.len() <= TEXT_MAX && cut.ends_with(ELLIPSIS) && cut.starts_with("éé"), "{cut}");
        assert_eq!(lines[2].text.len(), TEXT_MAX, "a text that fits is not cut");
    }

    #[test]
    fn a_reset_keeps_the_whole_lines() {
        let mut j = journal();
        for n in 1..=5 {
            j.write(Level::Info, n, &format!("before {n}"));
        }
        // A reset while line 5 was being written: its last byte is not what its CRC says.
        let at = size_of::<u32>() * 2 + 5 % SLOTS * size_of::<Slot>() + 20;
        bytes(&mut j)[at] ^= 0xff;
        assert_eq!(j.recover(), 4);
        assert_eq!((j.first(), j.next()), (1, 5));
        j.write(Level::Info, 1, "after");
        let lines: Vec<_> = core::iter::successors(j.after(None), |l| j.after(Some(l.seq))).collect();
        assert_eq!(
            lines.iter().map(|l| (l.seq, l.earlier)).collect::<Vec<_>>(),
            [(1, true), (2, true), (3, true), (4, true), (5, false)]
        );
        assert_eq!(lines[4].text, "after");
    }

    #[test]
    fn noise_is_no_line() {
        let mut j = journal();
        let mut state = 0x1234_5678_u32;
        for b in bytes(&mut j) {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            *b = state as u8;
        }
        assert_eq!(j.recover(), 0);
        assert_eq!((j.first(), j.next(), j.after(None)), (1, 1, None));
        let mut zeros = journal();
        bytes(&mut zeros).fill(0);
        assert_eq!(zeros.recover(), 0);
        assert_eq!(zeros.write(Level::Info, 0, "first"), 1);
    }

    #[test]
    fn a_controller_resumes_or_starts_over() {
        let mut j = journal();
        for n in 1..=3 {
            j.write(Level::Info, 0, &format!("{n}"));
        }
        assert_eq!(j.resume(None), None);
        assert_eq!(j.resume(Some(2)), Some(2));
        // It saw line 3: nothing new.
        assert_eq!(j.resume(Some(3)), Some(3));
        assert_eq!(j.after(j.resume(Some(3))), None);
        // It saw line 900 of a journal that has started over since.
        assert_eq!(j.resume(Some(900)), None);
    }

    #[test]
    fn lines_render_as_json() {
        let mut j = journal();
        j.write(Level::Warn, 5021, r#"say "hi" \ bye"#);
        let mut out = [0; RENDERED_MAX];
        let n = j.after(None).unwrap().render(&mut out);
        let text = core::str::from_utf8(&out[..n]).unwrap();
        assert_eq!(text, "{\"log\":{\"seq\":1,\"ms\":5021,\"level\":\"warn\",\"text\":\"say \\\"hi\\\" \\\\ bye\"}}\n");
        j.recover();
        let n = j.after(None).unwrap().render(&mut out);
        assert!(core::str::from_utf8(&out[..n]).unwrap().ends_with(",\"earlier\":true}}\n"));
    }

    #[test]
    fn the_longest_line_fits() {
        let line = Line {
            seq: u32::MAX,
            ms: u64::MAX,
            level: Level::Error,
            text: "\"\\".repeat(TEXT_MAX / 2).as_str().try_into().unwrap(),
            earlier: true,
        };
        let mut out = [0; RENDERED_MAX];
        assert!(line.render(&mut out) > 0);
    }
}
