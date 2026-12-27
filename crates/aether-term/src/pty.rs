//! Minimal zero-dependency Linux PTY (`posix_openpt`/`fork`/`execvp`) wrapper.

use std::ffi::{CStr, CString, c_char, c_int, c_ulong, c_void};
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};

const O_RDWR: c_int = 2;
const O_NOCTTY: c_int = 0o400;
const O_NONBLOCK: c_int = 0o4000;
const O_CLOEXEC: c_int = 0o2000000;
const F_GETFL: c_int = 3;
const F_SETFL: c_int = 4;
const TIOCSCTTY: c_ulong = 0x540E;
const TIOCSWINSZ: c_ulong = 0x5414;
const WNOHANG: c_int = 1;
const SIGHUP: c_int = 1;

#[repr(C)]
struct WinSize {
    ws_row: u16,
    ws_col: u16,
    ws_xpixel: u16,
    ws_ypixel: u16,
}

unsafe extern "C" {
    fn posix_openpt(flags: c_int) -> c_int;
    fn grantpt(fd: c_int) -> c_int;
    fn unlockpt(fd: c_int) -> c_int;
    fn ptsname_r(fd: c_int, buf: *mut c_char, buflen: usize) -> c_int;
    fn open(path: *const c_char, oflag: c_int, ...) -> c_int;
    fn close(fd: c_int) -> c_int;
    fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
    fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    fn read(fd: c_int, buf: *mut c_void, count: usize) -> isize;
    fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
    fn fork() -> c_int;
    fn setsid() -> c_int;
    fn dup2(oldfd: c_int, newfd: c_int) -> c_int;
    fn setenv(name: *const c_char, value: *const c_char, overwrite: c_int) -> c_int;
    fn execvp(file: *const c_char, argv: *const *const c_char) -> c_int;
    fn _exit(status: c_int) -> !;
    fn waitpid(pid: c_int, status: *mut c_int, options: c_int) -> c_int;
    fn kill(pid: c_int, sig: c_int) -> c_int;
}

pub struct PtyShell {
    master: OwnedFd,
    child_pid: c_int,
    exited: bool,
}

impl PtyShell {
    /// Spawns `$SHELL` (or `/bin/sh`) attached to a fresh Linux pseudo-terminal.
    pub fn spawn(cols: u16, rows: u16) -> io::Result<Self> {
        let shell = std::env::var("SHELL")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "/bin/sh".to_owned());
        Self::spawn_program(&shell, cols, rows)
    }

    pub fn spawn_program(program: &str, cols: u16, rows: u16) -> io::Result<Self> {
        let m_raw = unsafe { posix_openpt(O_RDWR | O_NOCTTY | O_CLOEXEC) };
        if m_raw < 0 {
            return Err(io::Error::last_os_error());
        }
        let master = unsafe { OwnedFd::from_raw_fd(m_raw) };
        if unsafe { grantpt(master.as_raw_fd()) } < 0 {
            return Err(io::Error::last_os_error());
        }
        if unsafe { unlockpt(master.as_raw_fd()) } < 0 {
            return Err(io::Error::last_os_error());
        }

        let mut name_buf = [0 as c_char; 128];
        if unsafe { ptsname_r(master.as_raw_fd(), name_buf.as_mut_ptr(), name_buf.len()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let slave_path = unsafe { CStr::from_ptr(name_buf.as_ptr()) }.to_owned();

        let ws = WinSize {
            ws_row: rows.max(1),
            ws_col: cols.max(1),
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let _ = unsafe { ioctl(master.as_raw_fd(), TIOCSWINSZ, &ws) };

        let prog_c = CString::new(program)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid program path"))?;
        let term_k = CString::new("TERM").unwrap();
        let term_v = CString::new("xterm-256color").unwrap();
        let ct_k = CString::new("COLORTERM").unwrap();
        let ct_v = CString::new("truecolor").unwrap();

        let pid = unsafe { fork() };
        if pid < 0 {
            return Err(io::Error::last_os_error());
        }
        if pid == 0 {
            // Child process: establish new session, attach slave PTY as controlling terminal.
            unsafe {
                let _ = setsid();
                let sfd = open(slave_path.as_ptr(), O_RDWR);
                if sfd < 0 {
                    _exit(126);
                }
                let _ = ioctl(sfd, TIOCSCTTY, 0 as c_int);
                let _ = dup2(sfd, 0);
                let _ = dup2(sfd, 1);
                let _ = dup2(sfd, 2);
                if sfd > 2 {
                    let _ = close(sfd);
                }
                let _ = setenv(term_k.as_ptr(), term_v.as_ptr(), 1);
                let _ = setenv(ct_k.as_ptr(), ct_v.as_ptr(), 1);
                let argv = [prog_c.as_ptr(), std::ptr::null()];
                execvp(prog_c.as_ptr(), argv.as_ptr());
                _exit(127);
            }
        }

        // Parent: set master PTY non-blocking for epoll integration.
        let flags = unsafe { fcntl(master.as_raw_fd(), F_GETFL) };
        if flags >= 0 {
            let _ = unsafe { fcntl(master.as_raw_fd(), F_SETFL, flags | O_NONBLOCK) };
        }

        Ok(Self {
            master,
            child_pid: pid,
            exited: false,
        })
    }

    pub fn resize(&self, cols: u16, rows: u16) {
        let ws = WinSize {
            ws_row: rows.max(1),
            ws_col: cols.max(1),
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let _ = unsafe { ioctl(self.master.as_raw_fd(), TIOCSWINSZ, &ws) };
    }

    pub fn read_output(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = unsafe {
            read(
                self.master.as_raw_fd(),
                buf.as_mut_ptr().cast::<c_void>(),
                buf.len(),
            )
        };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(5) {
                // EIO on Linux PTY master indicates slave side closed.
                self.exited = true;
                return Ok(0);
            }
            return Err(err);
        }
        Ok(n as usize)
    }

    pub fn write_input(&self, mut data: &[u8]) -> io::Result<()> {
        while !data.is_empty() {
            let n = unsafe {
                write(
                    self.master.as_raw_fd(),
                    data.as_ptr().cast::<c_void>(),
                    data.len(),
                )
            };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                if err.kind() == io::ErrorKind::WouldBlock {
                    break;
                }
                return Err(err);
            }
            data = &data[n as usize..];
        }
        Ok(())
    }

    pub fn child_exited(&mut self) -> bool {
        if self.exited {
            return true;
        }
        let mut status: c_int = 0;
        let rc = unsafe { waitpid(self.child_pid, &mut status, WNOHANG) };
        if rc == self.child_pid || rc < 0 {
            self.exited = true;
        }
        self.exited
    }
}

impl AsFd for PtyShell {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.master.as_fd()
    }
}

impl Drop for PtyShell {
    fn drop(&mut self) {
        if !self.exited && self.child_pid > 0 {
            unsafe {
                let _ = kill(self.child_pid, SIGHUP);
                let mut status: c_int = 0;
                let _ = waitpid(self.child_pid, &mut status, WNOHANG);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn pty_shell_executes_command_and_exits() {
        let mut pty = PtyShell::spawn_program("/bin/sh", 80, 24).expect("spawn /bin/sh pty");
        pty.write_input(b"echo AETHER_PTY_OK; exit\n").unwrap();

        let mut acc = Vec::new();
        let mut buf = [0u8; 1024];
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            match pty.read_output(&mut buf) {
                Ok(n) if n > 0 => acc.extend_from_slice(&buf[..n]),
                _ => std::thread::sleep(Duration::from_millis(10)),
            }
            if String::from_utf8_lossy(&acc).contains("AETHER_PTY_OK") && pty.child_exited() {
                break;
            }
        }
        assert!(
            String::from_utf8_lossy(&acc).contains("AETHER_PTY_OK"),
            "missing PTY output: {:?}",
            String::from_utf8_lossy(&acc)
        );
    }
}
