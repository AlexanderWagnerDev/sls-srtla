// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 AlexanderWagnerDev
//! Epoll: one wait loop for SRT sockets plus a wake pipe.
//!
//! libsrt's epoll is not the OS epoll: it also wakes on internal events such as
//! `SRT_EPOLL_UPDATE`. A worker sleeps in `uwait` and is woken either by socket
//! readiness or by writing one byte into the wake pipe, so control commands
//! (kick, shutdown) do not need a polling interval.

use crate::error::SrtError;
use crate::socket::Socket;
use std::os::raw::c_int;

/// Ready sockets from one wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Event {
    pub socket: srt_sys::SRTSOCKET,
    pub readable: bool,
    pub writable: bool,
    pub error: bool,
}

/// An epoll instance. Not `Sync`: one worker thread owns it.
pub struct Epoll {
    id: c_int,
}

impl std::fmt::Debug for Epoll {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Epoll").field("id", &self.id).finish()
    }
}

impl Epoll {
    /// Create an epoll that tolerates an empty socket set, so a worker can wait
    /// before any publisher arrives.
    ///
    /// # Errors
    /// Fails when libsrt cannot allocate the instance or rejects the flags.
    pub fn new() -> Result<Self, SrtError> {
        crate::init()?;
        // SAFETY: no arguments; returns a non-negative id or -1.
        let id = unsafe { srt_sys::srt_epoll_create() };
        if id == -1 {
            return Err(SrtError::last());
        }
        // SAFETY: id is a live epoll id. The return value is the *previous* flag
        // set (-1 only on error), so 0 is a valid success result.
        let rc = unsafe { srt_sys::srt_epoll_set(id, srt_sys::SRT_EPOLL_ENABLE_EMPTY) };
        if rc == -1 {
            // SAFETY: release the id we just created before returning the error.
            unsafe { srt_sys::srt_epoll_release(id) };
            return Err(SrtError::last());
        }
        Ok(Self { id })
    }

    #[must_use]
    pub fn id(&self) -> c_int {
        self.id
    }

    /// Watch a socket for the given interest mask.
    pub fn add(&self, socket: &Socket, events: i32) -> Result<(), SrtError> {
        // SAFETY: id is live and events points to a live i32.
        let rc =
            unsafe { srt_sys::srt_epoll_add_usock(self.id, socket.as_raw(), &raw const events) };
        if rc == -1 {
            Err(SrtError::last())
        } else {
            Ok(())
        }
    }

    /// Replace the interest mask of a watched socket.
    pub fn update(&self, socket: &Socket, events: i32) -> Result<(), SrtError> {
        // SAFETY: as `add`.
        let rc =
            unsafe { srt_sys::srt_epoll_update_usock(self.id, socket.as_raw(), &raw const events) };
        if rc == -1 {
            Err(SrtError::last())
        } else {
            Ok(())
        }
    }

    /// Stop watching a socket. Idempotent from the worker's point of view.
    pub fn remove(&self, socket: &Socket) -> Result<(), SrtError> {
        // SAFETY: id is live; removing an unknown socket returns an error, not UB.
        let rc = unsafe { srt_sys::srt_epoll_remove_usock(self.id, socket.as_raw()) };
        if rc == -1 {
            Err(SrtError::last())
        } else {
            Ok(())
        }
    }

    /// Watch a plain OS socket, such as the wake pipe.
    pub fn add_system(&self, fd: i32, events: i32) -> Result<(), SrtError> {
        // SAFETY: fd is an OS file descriptor owned by the caller.
        let rc = unsafe { srt_sys::srt_epoll_add_ssock(self.id, fd, &raw const events) };
        if rc == -1 {
            Err(SrtError::last())
        } else {
            Ok(())
        }
    }

    /// Wait for readiness.
    ///
    /// Returns an empty vector on timeout. A negative timeout waits forever.
    ///
    /// Only usable when the epoll watches no system sockets: libsrt's `uwait`
    /// rejects those explicitly. Use [`Epoll::wait_with_system`] in that case.
    pub fn wait(&self, timeout_ms: i64, out: &mut Vec<Event>) -> Result<usize, SrtError> {
        const MAX: usize = 128;
        let mut buf = [srt_sys::SRT_EPOLL_EVENT::default(); MAX];
        // SAFETY: buf is a fully initialised array of MAX elements and its size
        // is passed exactly.
        let n = unsafe {
            srt_sys::srt_epoll_uwait(self.id, buf.as_mut_ptr(), MAX as c_int, timeout_ms)
        };
        if n < 0 {
            return Err(SrtError::last());
        }
        let n = n as usize;
        out.clear();
        for ev in &buf[..n] {
            out.push(Event {
                socket: ev.fd,
                readable: ev.events & srt_sys::SRT_EPOLL_IN != 0,
                writable: ev.events & srt_sys::SRT_EPOLL_OUT != 0,
                error: ev.events & srt_sys::SRT_EPOLL_ERR != 0,
            });
        }
        Ok(n)
    }

    /// Wait for SRT readiness and for a system socket, such as the wake pipe.
    ///
    /// This is the call the media worker uses. It fills `srt` with socket
    /// readiness events and reports how many system sockets are readable.
    pub fn wait_with_system(
        &self,
        timeout_ms: i64,
        srt: &mut Vec<Event>,
        system: &mut Vec<i32>,
    ) -> Result<usize, SrtError> {
        const MAX: usize = 128;
        const MAX_SYS: usize = 8;
        let mut read = [srt_sys::SRT_INVALID_SOCK; MAX];
        let mut write = [srt_sys::SRT_INVALID_SOCK; MAX];
        let mut lread = [0i32; MAX_SYS];
        let mut lwrite = [0i32; MAX_SYS];
        let mut rnum: c_int = MAX as c_int;
        let mut wnum: c_int = MAX as c_int;
        let mut lrnum: c_int = MAX_SYS as c_int;
        let mut lwnum: c_int = MAX_SYS as c_int;

        // SAFETY: every pointer refers to a live array of the length passed to
        // the call; libsrt treats the counts as in/out capacity and value.
        let rc = unsafe {
            srt_sys::srt_epoll_wait(
                self.id,
                read.as_mut_ptr(),
                &raw mut rnum,
                write.as_mut_ptr(),
                &raw mut wnum,
                timeout_ms,
                lread.as_mut_ptr(),
                &raw mut lrnum,
                lwrite.as_mut_ptr(),
                &raw mut lwnum,
            )
        };
        if rc < 0 {
            let error = SrtError::last();
            // libsrt reports a wait timeout through the C API as an error with
            // SRT_ETIMEOUT; a timeout is an empty event set, not a failure, or
            // the worker would skip its liveness ticks.
            if error.is(srt_sys::SRT_ETIMEOUT) {
                srt.clear();
                system.clear();
                return Ok(0);
            }
            return Err(error);
        }

        srt.clear();
        system.clear();
        if rc == 0 {
            // A timeout: libsrt only writes the in/out counts back when it
            // returns readiness, so they still hold the capacities passed in.
            return Ok(0);
        }
        // A socket may appear in both sets; merge by socket id.
        let mut merge = |id: srt_sys::SRTSOCKET, readable: bool, writable: bool| {
            if let Some(ev) = srt.iter_mut().find(|e: &&mut Event| e.socket == id) {
                ev.readable |= readable;
                ev.writable |= writable;
            } else {
                srt.push(Event {
                    socket: id,
                    readable,
                    writable,
                    error: false,
                });
            }
        };
        for &id in &read[..rnum.max(0) as usize] {
            merge(id, true, false);
        }
        for &id in &write[..wnum.max(0) as usize] {
            merge(id, false, true);
        }
        system.extend_from_slice(&lread[..lrnum.max(0) as usize]);
        // Write-side system events are irrelevant to the worker, but must not be
        // silently dropped from the count.
        let sys_count = lrnum.max(0) as usize + lwnum.max(0) as usize;
        Ok(srt.len() + sys_count)
    }
}

impl Drop for Epoll {
    fn drop(&mut self) {
        // SAFETY: this is the sole owner of the epoll id.
        unsafe {
            srt_sys::srt_epoll_release(self.id);
        }
    }
}

/// A self-pipe used to wake an epoll loop from another thread.
#[derive(Debug)]
pub struct Waker {
    read_fd: i32,
    write_fd: i32,
}

impl Waker {
    /// Create the pipe in non-blocking mode on both ends.
    ///
    /// # Errors
    /// Returns the OS error when `pipe()` fails.
    pub fn new() -> std::io::Result<Self> {
        let mut fds = [0i32; 2];
        // SAFETY: fds is a two-element array, which is what pipe() writes.
        let rc = unsafe { libc::pipe(fds.as_mut_ptr()) };
        if rc != 0 {
            return Err(std::io::Error::last_os_error());
        }
        set_nonblocking(fds[0]);
        set_nonblocking(fds[1]);
        Ok(Self {
            read_fd: fds[0],
            write_fd: fds[1],
        })
    }

    #[must_use]
    pub fn read_fd(&self) -> i32 {
        self.read_fd
    }

    /// Wake the waiting thread. Cheap and safe to call repeatedly.
    ///
    /// Returns `false` when the pipe is full, which means a wake is already
    /// pending and needs no second write.
    pub fn wake(&self) -> bool {
        let byte = 1u8;
        // SAFETY: write_fd is a live descriptor; the buffer is one byte.
        let n = unsafe { libc::write(self.write_fd, (&raw const byte).cast(), 1) };
        n == 1
    }

    /// Drain all pending wake bytes. Called by the worker before doing work.
    pub fn drain(&self) {
        let mut buf = [0u8; 64];
        loop {
            // SAFETY: read_fd is live and buf is 64 writable bytes.
            let n = unsafe { libc::read(self.read_fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
            if (n as usize) < buf.len() {
                break;
            }
        }
    }
}

impl Drop for Waker {
    fn drop(&mut self) {
        // SAFETY: both descriptors were created by pipe() and are owned here.
        unsafe {
            libc::close(self.read_fd);
            libc::close(self.write_fd);
        }
    }
}

fn set_nonblocking(fd: i32) {
    // SAFETY: fcntl on a live descriptor; on failure the pipe stays blocking,
    // which only makes the wake path slower, not incorrect.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags != -1 {
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waker_roundtrip() {
        let w = Waker::new().unwrap();
        assert!(w.wake());
        w.drain();
        // A second wake after drain must succeed again.
        assert!(w.wake());
    }

    #[test]
    fn epoll_can_be_created_without_sockets() {
        let e = Epoll::new().unwrap();
        let mut out = Vec::new();
        assert_eq!(e.wait(5, &mut out).unwrap(), 0);
    }

    #[test]
    fn a_timeout_reports_no_events() {
        // libsrt leaves the in/out counts at the capacities on a timeout, so
        // neither its error form nor a zero return may turn into phantom
        // readiness for descriptor -1.
        let e = Epoll::new().unwrap();
        let w = Waker::new().unwrap();
        e.add_system(w.read_fd(), srt_sys::SRT_EPOLL_IN).unwrap();
        let mut srt_events = Vec::new();
        let mut system = Vec::new();
        let n = e
            .wait_with_system(1, &mut srt_events, &mut system)
            .expect("a timeout is not an error");
        assert_eq!(n, 0, "a timeout is not readiness");
        assert!(srt_events.is_empty(), "{srt_events:?}");
        assert!(system.is_empty(), "{system:?}");
    }

    #[test]
    fn waker_interrupts_the_wait() {
        let e = Epoll::new().unwrap();
        let w = Waker::new().unwrap();
        e.add_system(w.read_fd(), srt_sys::SRT_EPOLL_IN).unwrap();
        let t = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(20));
            w.wake();
            // Keep the waker alive until the wait returns.
            std::thread::sleep(std::time::Duration::from_millis(200));
        });
        let mut srt_events = Vec::new();
        let mut system = Vec::new();
        let start = std::time::Instant::now();
        let n = e
            .wait_with_system(2000, &mut srt_events, &mut system)
            .unwrap();
        assert!(start.elapsed() < std::time::Duration::from_millis(500));
        assert!(n >= 1);
        assert_eq!(system.len(), 1);
        t.join().unwrap();
    }
}
