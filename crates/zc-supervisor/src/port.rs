//! Raw serial line I/O with deadlines (termios via rustix).

use rustix::event::{PollFd, PollFlags, Timespec};
use rustix::fs::{Mode, OFlags};
use rustix::io::Errno;
use rustix::termios::{self, ControlModes, OptionalActions, QueueSelector, SpecialCodeIndex};
use std::io;
use std::os::fd::OwnedFd;
use std::path::Path;
use std::time::Instant;
use zc_supervisor_proto::MAX_LINE;

/// An open tty in raw mode, exclusive to this process while open.
#[derive(Debug)]
pub(crate) struct Port {
    fd: OwnedFd,
    rx: Vec<u8>,
}

impl Port {
    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        let fd = rustix::fs::open(
            path,
            OFlags::RDWR | OFlags::NOCTTY | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        let mut t = termios::tcgetattr(&fd)?;
        t.make_raw();
        // No modem-control semantics; the ESP's USB-Serial-JTAG ignores the baud rate.
        t.control_modes
            .insert(ControlModes::CLOCAL | ControlModes::CREAD);
        t.special_codes[SpecialCodeIndex::VMIN] = 0;
        t.special_codes[SpecialCodeIndex::VTIME] = 0;
        termios::tcsetattr(&fd, OptionalActions::Now, &t)?;
        // Keep ModemManager and friends off the port while we own it.
        termios::ioctl_tiocexcl(&fd)?;
        Ok(Self { fd, rx: Vec::new() })
    }

    /// Drops everything received so far (stale replies, boot chatter).
    pub(crate) fn discard_input(&mut self) -> io::Result<()> {
        self.rx.clear();
        termios::tcflush(&self.fd, QueueSelector::IFlush)?;
        Ok(())
    }

    pub(crate) fn write_all(&mut self, mut bytes: &[u8], deadline: Instant) -> io::Result<()> {
        while !bytes.is_empty() {
            match rustix::io::write(&self.fd, bytes) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => bytes = &bytes[n..],
                Err(Errno::AGAIN | Errno::INTR) => {
                    if !self.wait(PollFlags::OUT, deadline)? {
                        return Err(io::ErrorKind::TimedOut.into());
                    }
                }
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    /// The next complete line (without `\n`/`\r`), or `None` at the deadline.
    pub(crate) fn read_line(&mut self, deadline: Instant) -> io::Result<Option<String>> {
        loop {
            if let Some(pos) = self.rx.iter().position(|&b| b == b'\n') {
                let mut line: Vec<u8> = self.rx.drain(..=pos).collect();
                line.pop();
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                return Ok(Some(String::from_utf8_lossy(&line).into_owned()));
            }
            if self.rx.len() > 4 * MAX_LINE {
                // No newline in sight: noise, not a reply.
                self.rx.clear();
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            let mut buf = [0u8; 256];
            match rustix::io::read(&self.fd, &mut buf) {
                Ok(n) if n > 0 => self.rx.extend_from_slice(&buf[..n]),
                // Raw mode with VMIN = VTIME = 0 reads 0 when nothing is queued; a vanished
                // device shows up as HUP in the poll.
                Ok(_) | Err(Errno::AGAIN | Errno::INTR) => {
                    if !self.wait(PollFlags::IN, deadline)? {
                        return Ok(None);
                    }
                }
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Waits for `events`; false at the deadline. A hung-up or failed tty (device
    /// unplugged) is an error.
    fn wait(&self, events: PollFlags, deadline: Instant) -> io::Result<bool> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(false);
        }
        let timeout = Timespec::try_from(remaining).map_err(|_| io::ErrorKind::InvalidInput)?;
        let mut fds = [PollFd::new(&self.fd, events)];
        match rustix::event::poll(&mut fds, Some(&timeout)) {
            Ok(0) => Ok(false),
            // Interrupted: the caller retries its read/write and waits again.
            Err(Errno::INTR) => Ok(true),
            Ok(_) => {
                if fds[0]
                    .revents()
                    .intersects(PollFlags::HUP | PollFlags::ERR | PollFlags::NVAL)
                {
                    return Err(io::ErrorKind::BrokenPipe.into());
                }
                Ok(true)
            }
            Err(e) => Err(e.into()),
        }
    }
}

impl Drop for Port {
    fn drop(&mut self) {
        // The exclusive flag outlives our fd if someone else keeps the tty open.
        let _ = termios::ioctl_tiocnxcl(&self.fd);
    }
}
