//! Nonblocking Unix RPC with one monotonic absolute deadline. Socket-level
//! timeouts alone reset after every partial read and cannot bound a frame.
use super::{LocalRequest, write_on};
use poimen_protocol::{FrameError, read_frame};
use serde::de::DeserializeOwned;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

fn remaining(deadline: Instant) -> io::Result<Duration> {
    let time = deadline.saturating_duration_since(Instant::now());
    if time.is_zero() {
        Err(io::ErrorKind::TimedOut.into())
    } else {
        Ok(time)
    }
}

/// Reads and writes that end at `deadline`. The socket must be nonblocking.
pub struct Timed<'a> {
    pub socket: &'a UnixStream,
    pub deadline: Instant,
}

impl Timed<'_> {
    fn wait(&self, events: libc::c_short) -> io::Result<()> {
        let mut fd = libc::pollfd {
            fd: self.socket.as_raw_fd(),
            events,
            revents: 0,
        };
        loop {
            let millis = remaining(self.deadline)?.as_nanos().div_ceil(1_000_000);
            let timeout = millis.min(i32::MAX as u128) as i32;
            // SAFETY: fd is an initialized, writable pollfd and the stream is borrowed.
            let n = unsafe { libc::poll(&mut fd, 1, timeout) };
            if n > 0 {
                return Ok(());
            }
            if n < 0 {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
        }
    }

    fn perform(
        &self,
        events: libc::c_short,
        mut op: impl FnMut(&UnixStream) -> io::Result<usize>,
    ) -> io::Result<usize> {
        loop {
            remaining(self.deadline)?;
            match op(self.socket) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => self.wait(events)?,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                result => return result,
            }
        }
    }
}

impl Read for Timed<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.perform(libc::POLLIN, |mut s| s.read(buf))
    }
}
impl Write for Timed<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.perform(libc::POLLOUT, |mut s| s.write(buf))
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub struct Connection(UnixStream);

impl Connection {
    /// UnixStream::connect can block on a full listen backlog. Start in
    /// nonblocking mode and retry only a connection that was never accepted.
    pub fn connect(path: &Path, deadline: Instant) -> io::Result<Self> {
        let bytes = path.as_os_str().as_bytes();
        // SAFETY: sockaddr_un contains only integers and an inline byte array.
        let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        if bytes.is_empty() || bytes.contains(&0) || bytes.len() >= address.sun_path.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid Unix socket path",
            ));
        }
        address.sun_family = libc::AF_UNIX as _;
        for (out, &b) in address.sun_path.iter_mut().zip(bytes) {
            *out = b as libc::c_char;
        }
        let size = (std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1)
            as libc::socklen_t;
        #[cfg(target_os = "macos")]
        {
            address.sun_len = size as u8;
        }
        loop {
            remaining(deadline)?;
            #[cfg(target_os = "linux")]
            let flags = libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK;
            #[cfg(not(target_os = "linux"))]
            let flags = libc::SOCK_STREAM;
            // SAFETY: no pointer arguments, failure returns a negative descriptor.
            let fd = unsafe { libc::socket(libc::AF_UNIX, flags, 0) };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: the freshly created descriptor is owned solely by this stream.
            let stream = unsafe { UnixStream::from_raw_fd(fd) };
            #[cfg(not(target_os = "linux"))]
            {
                // SAFETY: fd is live and F_SETFD expects an integer flag.
                if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
                    return Err(io::Error::last_os_error());
                }
                stream.set_nonblocking(true)?;
            }
            // SAFETY: size covers the valid sockaddr prefix and the trailing NUL.
            if unsafe { libc::connect(fd, (&raw const address).cast(), size) } == 0 {
                return Ok(Self(stream));
            }
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINPROGRESS) {
                Timed {
                    socket: &stream,
                    deadline,
                }
                .wait(libc::POLLOUT)?;
                if let Some(e) = stream.take_error()? {
                    return Err(e);
                }
                return Ok(Self(stream));
            }
            if err.kind() != io::ErrorKind::WouldBlock && err.kind() != io::ErrorKind::Interrupted {
                return Err(err);
            }
            drop(stream);
            std::thread::sleep(remaining(deadline)?.min(Duration::from_millis(2)));
        }
    }

    /// A partial exchange loses framing. Close instead of retrying a request
    /// whose side effects may already have committed.
    pub fn exchange<T: LocalRequest, U: DeserializeOwned>(
        &mut self,
        request: &T,
        deadline: Instant,
    ) -> Result<U, FrameError> {
        let mut io = Timed {
            socket: &self.0,
            deadline,
        };
        let result = write_on(&self.0, &mut io, request).and_then(|_| read_frame(&mut io));
        if result.is_err() {
            let _ = self.0.shutdown(Shutdown::Both);
        }
        result
    }
}

/// Unix clients and the local daemon share this clock even when wall time changes.
pub fn monotonic_ms() -> io::Result<u64> {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: time is a writable timespec for the duration of this call.
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut time) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(time.tv_sec as u64 * 1_000 + time.tv_nsec as u64 / 1_000_000)
}
