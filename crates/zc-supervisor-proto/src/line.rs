//! Byte-stream framing without allocation: incoming bytes to lines, and formatting into a
//! fixed buffer.

use core::fmt;

/// One framed input line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineEvent<'a> {
    /// A complete non-empty line, without `\n` and trailing `\r`.
    Line(&'a str),
    /// A line longer than the buffer (or not UTF-8) was dropped.
    TooLong,
}

/// Accumulates bytes into lines of at most `N` bytes.
#[derive(Debug)]
pub struct LineBuf<const N: usize> {
    buf: [u8; N],
    len: usize,
    overflow: bool,
}

impl<const N: usize> Default for LineBuf<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> LineBuf<N> {
    pub const fn new() -> Self {
        Self {
            buf: [0; N],
            len: 0,
            overflow: false,
        }
    }

    /// Feeds one byte; returns an event when it completes a line. Empty lines are skipped.
    pub fn push(&mut self, byte: u8) -> Option<LineEvent<'_>> {
        if byte != b'\n' {
            if self.len < N {
                self.buf[self.len] = byte;
                self.len += 1;
            } else {
                self.overflow = true;
            }
            return None;
        }
        let len = core::mem::take(&mut self.len);
        if core::mem::take(&mut self.overflow) {
            return Some(LineEvent::TooLong);
        }
        let mut line = &self.buf[..len];
        if let [rest @ .., b'\r'] = line {
            line = rest;
        }
        if line.is_empty() {
            return None;
        }
        Some(match core::str::from_utf8(line) {
            Ok(s) => LineEvent::Line(s),
            Err(_) => LineEvent::TooLong,
        })
    }

    /// Drops a partial line (e.g. after the link went away).
    pub fn clear(&mut self) {
        self.len = 0;
        self.overflow = false;
    }
}

/// `core::fmt::Write` into a fixed buffer; a write that does not fit fails as a whole
/// formatting error and leaves the buffer truncated (callers discard it).
#[derive(Debug)]
pub struct FmtBuf<const N: usize> {
    buf: [u8; N],
    len: usize,
}

impl<const N: usize> Default for FmtBuf<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> FmtBuf<N> {
    pub const fn new() -> Self {
        Self {
            buf: [0; N],
            len: 0,
        }
    }

    /// Formats `item` followed by `\n`.
    pub fn line(item: &impl fmt::Display) -> Result<Self, fmt::Error> {
        use fmt::Write as _;
        let mut out = Self::new();
        writeln!(out, "{item}")?;
        Ok(out)
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

impl<const N: usize> fmt::Write for FmtBuf<N> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let end = self
            .len
            .checked_add(s.len())
            .filter(|&e| e <= N)
            .ok_or(fmt::Error)?;
        self.buf[self.len..end].copy_from_slice(s.as_bytes());
        self.len = end;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::string::{String, ToString};
    use std::vec::Vec;

    fn feed<const N: usize>(lb: &mut LineBuf<N>, bytes: &[u8]) -> Vec<Option<String>> {
        let mut out = Vec::new();
        for &b in bytes {
            match lb.push(b) {
                Some(LineEvent::Line(s)) => out.push(Some(s.to_string())),
                Some(LineEvent::TooLong) => out.push(None),
                None => {}
            }
        }
        out
    }

    /// USB delivers arbitrary chunks; lines must come out whole, CRLF-tolerant, and an
    /// overlong or binary line must not corrupt the one after it.
    #[test]
    fn frames_lines_across_chunks_and_recovers_from_overflow() {
        let mut lb = LineBuf::<8>::new();
        assert!(feed(&mut lb, b"HB 1\r").is_empty());
        assert_eq!(
            feed(&mut lb, b"\n\n\r\nOK 2\nLA"),
            [Some("HB 1".into()), Some("OK 2".into())]
        );
        assert_eq!(feed(&mut lb, b"ST\n"), [Some("LAST".to_string())]);
        assert_eq!(
            feed(&mut lb, b"ABCDEFGHIJ\nHB 3\n"),
            [None, Some("HB 3".into())]
        );
        assert_eq!(
            feed(&mut lb, b"\xff\xfe\nHB 4\n"),
            [None, Some("HB 4".into())]
        );
    }
}
