//! --usb, live: the device's USB CDC-ACM console (if its configuration has one) as a PTY on this
//! computer (macOS, Linux), for a terminal program (screen, minicom, ...) to talk to.
//!
//! All of it runs on the emulation thread, so nothing here may wait: the PTY's master does not
//! block. Nobody has to be reading at the other end, and at the start nobody is: what the PTY
//! does not take stays in `Usb`'s queue, which is bounded and loses its oldest bytes.

use std::fs::File;
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::io::{AsRawFd, FromRawFd};

use fm1_soc::usb::Usb;
use nix::fcntl::{fcntl, FcntlArg, FdFlag, OFlag};
use nix::sys::termios::{cfmakeraw, tcgetattr, tcsetattr, InputFlags, SetArg};

/// A PTY: its master, and the path of the slave end for a terminal program to open.
struct Pty {
    master: File,
    /// Held, never read: with no fd open on the slave, reading or writing the master is an error
    /// (EIO) or the PTY's settings and what waits in it may go, so terminals could not come and go.
    _slave: File,
    path: String,
}

impl Pty {
    fn open() -> io::Result<Pty> {
        let fds = nix::pty::openpty(None, None)?;
        // (SAFETY: openpty's two new descriptors, owned by nothing else)
        let (master, slave) = unsafe { (File::from_raw_fd(fds.master), File::from_raw_fd(fds.slave)) };
        // bytes as they are: no echo, no line editing, no CR/LF translation, no XON/XOFF
        let mut t = tcgetattr(slave.as_raw_fd())?;
        cfmakeraw(&mut t);
        t.input_flags.remove(InputFlags::IXON | InputFlags::IXOFF);
        tcsetattr(slave.as_raw_fd(), SetArg::TCSANOW, &t)?;
        let flags = OFlag::from_bits_truncate(fcntl(master.as_raw_fd(), FcntlArg::F_GETFL)?);
        fcntl(master.as_raw_fd(), FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK))?;
        for f in [&master, &slave] {
            fcntl(f.as_raw_fd(), FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
        }
        let path = nix::unistd::ttyname(slave.as_raw_fd())?.to_string_lossy().into_owned();
        Ok(Pty { master, _slave: slave, path })
    }

    /// As much of `bytes` as the PTY takes now (0: it is full, nobody reads).
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        now(self.master.write(bytes))
    }

    /// What a terminal has sent, up to `buf` (0: nothing).
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        now(self.master.read(buf))
    }
}

/// A non-blocking read or write that would have had to wait did nothing.
fn now(r: io::Result<usize>) -> io::Result<usize> {
    match r {
        Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => Ok(0),
        r => r,
    }
}

/// The console's place in the emulation thread's loop.
#[derive(Default)]
pub struct CdcPort {
    pty: Option<Pty>,
    /// The PTY could not be opened or broke: said once, not tried again.
    failed: bool,
}

impl CdcPort {
    /// Bytes typed into the PTY go to the device, its console output comes back out of the PTY.
    pub fn service(&mut self, usb: &mut Usb) {
        if self.pty.is_none() {
            if self.failed || !usb.cdc_present() {
                return;
            }
            match Pty::open() {
                Ok(pty) => {
                    eprintln!("USB: CDC console on {0} (connect with: screen {0}, or minicom -D {0})", pty.path);
                    self.pty = Some(pty);
                    usb.cdc_open();
                }
                Err(e) => return self.fail(usb, &e),
            }
        }
        // The PTY stays while the device is off the bus for a moment (a chip reset), so the
        // terminal sees it boot; it goes with the cable, or when another device came up.
        if !usb.cable || (usb.product().is_some() && !usb.cdc_present()) {
            usb.cdc_close();
            self.pty = None;
            return;
        }
        if let Err(e) = self.shuttle(usb) {
            self.fail(usb, &e);
        }
    }

    fn shuttle(&mut self, usb: &mut Usb) -> io::Result<()> {
        let Some(pty) = self.pty.as_mut() else { return Ok(()) };
        let mut buf = [0u8; 256];
        if usb.cdc_connected() {
            // (no more than the device's queue has room for: the rest waits in the PTY)
            let room = usb.cdc_room().min(buf.len());
            if room > 0 {
                let n = pty.read(&mut buf[..room])?;
                usb.cdc_send(&buf[..n]);
            }
        } else {
            pty.read(&mut buf)?; // (typed with no device there: lost, as on a serial port)
        }
        let mut wrote = Ok(0);
        usb.cdc_take_with(|out| {
            wrote = pty.write(out);
            *wrote.as_ref().unwrap_or(&0)
        });
        wrote.map(drop)
    }

    fn fail(&mut self, usb: &mut Usb, e: &io::Error) {
        eprintln!("USB: no CDC console: {e}");
        usb.cdc_close();
        *self = CdcPort { pty: None, failed: true };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;
    use std::os::unix::fs::OpenOptionsExt;
    use std::time::{Duration, Instant};

    fn terminal(path: &str) -> File {
        OpenOptions::new().read(true).write(true).custom_flags(OFlag::O_NOCTTY.bits()).open(path).unwrap()
    }

    /// What arrives at the master within a second, until `n` bytes have.
    fn typed(pty: &mut Pty, n: usize) -> Vec<u8> {
        let (mut got, start) = (Vec::new(), Instant::now());
        while got.len() < n && start.elapsed() < Duration::from_secs(1) {
            let mut buf = [0u8; 64];
            let k = pty.read(&mut buf).unwrap();
            got.extend(&buf[..k]);
        }
        got
    }

    /// With nobody at the other end a write never waits: the PTY fills, then takes nothing.
    /// (On a thread, so that one that did wait fails the test instead of hanging it.)
    #[test]
    fn an_unread_pty_does_not_block() {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut pty = Pty::open().unwrap();
            let (mut total, mut full) = (0, 0);
            while full < 10 {
                match pty.write(&[b'x'; 1024]).unwrap() {
                    0 => full += 1,
                    n => total += n,
                }
            }
            assert_eq!(pty.read(&mut [0; 16]).unwrap(), 0, "nor does a read");
            let _ = tx.send(total);
        });
        let total = rx.recv_timeout(Duration::from_secs(20)).expect("a write or a read blocked");
        assert!(total > 0);
    }

    /// Bytes both ways unchanged, and terminals that come and go; when the port closes, the
    /// terminal still attached sees the end of it.
    #[test]
    fn terminals_come_and_go() {
        let mut pty = Pty::open().unwrap();
        pty.write(b"boot\r\n").unwrap(); // before anybody attached
        for _ in 0..2 {
            let mut t = terminal(&pty.path);
            t.write_all(b"a\r\x03\x11").unwrap();
            assert_eq!(typed(&mut pty, 4), b"a\r\x03\x11");
        }
        let mut t = terminal(&pty.path);
        let mut buf = [0u8; 16];
        let n = t.read(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"boot\r\n");

        drop(pty);
        assert!(!matches!(t.read(&mut buf), Ok(n) if n > 0));
        assert!(t.write(b"x").is_err(), "nobody reads what it types any more");
    }

    /// No console on the bus: no PTY.
    #[test]
    fn no_device_no_pty() {
        let (mut port, mut usb) = (CdcPort::default(), Usb::default());
        port.service(&mut usb);
        assert!(port.pty.is_none() && !port.failed);
    }
}
