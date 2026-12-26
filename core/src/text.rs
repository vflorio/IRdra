//! Formatting into fixed-size buffers.

use core::fmt::{self, Write as _};

pub(crate) type Text<const N: usize> = heapless::String<N>;

/// Formats `value` into a fixed-size string; `N` must hold its longest form.
pub(crate) fn text<const N: usize>(value: impl fmt::Display) -> Text<N> {
    let mut s = Text::new();
    let _ = write!(s, "{value}");
    s
}

/// A `fmt::Write` over a byte slice that fails, instead of truncating, when the slice is full.
pub(crate) struct SliceWriter<'a> {
    buf: &'a mut [u8],
    len: usize,
}

impl<'a> SliceWriter<'a> {
    pub(crate) fn new(buf: &'a mut [u8]) -> Self {
        Self { buf, len: 0 }
    }

    /// Appends raw bytes.
    pub(crate) fn write_bytes(&mut self, bytes: &[u8]) -> fmt::Result {
        let end = self.len.checked_add(bytes.len()).filter(|&end| end <= self.buf.len()).ok_or(fmt::Error)?;
        self.buf[self.len..end].copy_from_slice(bytes);
        self.len = end;
        Ok(())
    }

    /// Bytes written so far.
    pub(crate) fn len(&self) -> usize {
        self.len
    }
}

impl fmt::Write for SliceWriter<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.write_bytes(s.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use core::fmt::Write;

    use super::*;

    #[test]
    fn writes_until_full_then_fails() {
        let mut buf = [0u8; 5];
        let mut w = SliceWriter::new(&mut buf);
        assert!(write!(w, "abc").is_ok());
        assert!(write!(w, "def").is_err());
        assert_eq!(w.len(), 3);
        assert_eq!(&buf[..3], b"abc");
    }
}
