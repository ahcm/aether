//! Linux syscall wrappers for SOCK_SEQPACKET IPC, SCM_RIGHTS fd passing,
//! SO_PEERCRED authentication, memfd shared buffers, and eventfd explicit fences.
//!
//! ABI assumption: Linux x86_64 glibc (`cmsg_len: usize`, `msg_iovlen: usize`).

use std::ffi::c_void;
use std::io;
use std::mem::{size_of, zeroed};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::path::Path;
use std::ptr;
use std::slice;

const AF_UNIX: i32 = 1;
const AF_NETLINK: i32 = 16;
const SOCK_STREAM: i32 = 1;
const SOCK_DGRAM: i32 = 2;
const SOCK_SEQPACKET: i32 = 5;
const SOCK_NONBLOCK: i32 = 0o4000;
const SOCK_CLOEXEC: i32 = 0o2000000;
const NETLINK_KOBJECT_UEVENT: i32 = 15;
const SOL_SOCKET: i32 = 1;
const SO_PEERCRED: i32 = 17;
const SCM_RIGHTS: i32 = 1;
const MSG_NOSIGNAL: i32 = 0x4000;
const MSG_CMSG_CLOEXEC: i32 = 0x4000_0000;
const MSG_TRUNC: i32 = 0x20;
const MSG_CTRUNC: i32 = 0x08;
const MFD_CLOEXEC: u32 = 0x0001;
const MFD_ALLOW_SEALING: u32 = 0x0002;
const PROT_READ: i32 = 0x1;
const PROT_WRITE: i32 = 0x2;
const MAP_SHARED: i32 = 0x01;
const EFD_CLOEXEC: i32 = 0o2000000;
const EFD_NONBLOCK: i32 = 0o4000;
const POLLIN: i16 = 0x0001;
const F_SETFD: i32 = 2;
const FD_CLOEXEC: i32 = 1;
const F_GETFL: i32 = 3;
const F_SETFL: i32 = 4;
const O_NONBLOCK: i32 = 0o4000;
const SEEK_SET: i32 = 0;
const SEEK_END: i32 = 2;
const EPOLL_CLOEXEC: i32 = 0o2000000;
const EPOLL_CTL_ADD: i32 = 1;
const EPOLL_CTL_DEL: i32 = 2;
const EPOLLIN: u32 = 0x001;
const SIGINT: i32 = 2;
const SIGTERM: i32 = 15;
const O_RDWR: i32 = 2;
const O_CLOEXEC: i32 = 0o2000000;
const VT_GETSTATE: u64 = 0x5603;
const VT_ACTIVATE: u64 = 0x5606;
// _IOW('E', 0x90, int): Linux evdev passes 1/0 directly as the ioctl scalar argument.
const EVIOCGRAB: u64 = (1u64 << 30) | (4u64 << 16) | ((b'E' as u64) << 8) | 0x90;
// _IOR('E', 0x18, 96): reads live 768-bit kernel key state for SYN_DROPPED recovery.
const EVIOCGKEY_96: u64 = (2u64 << 30) | (96u64 << 16) | ((b'E' as u64) << 8) | 0x18;

#[repr(C)]
struct VtStat {
    v_active: u16,
    v_signal: u16,
    v_state: u16,
}

#[repr(C)]
struct SockAddrUn {
    sun_family: u16,
    sun_path: [u8; 108],
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerCred {
    pub pid: i32,
    pub uid: u32,
    pub gid: u32,
}

#[repr(C)]
struct IoVec {
    iov_base: *mut c_void,
    iov_len: usize,
}

#[repr(C)]
struct MsgHdr {
    msg_name: *mut c_void,
    msg_namelen: u32,
    msg_iov: *mut IoVec,
    msg_iovlen: usize,
    msg_control: *mut c_void,
    msg_controllen: usize,
    msg_flags: i32,
}

#[repr(C)]
struct CmsgHdr {
    cmsg_len: usize,
    cmsg_level: i32,
    cmsg_type: i32,
}

#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

#[repr(C, packed)]
#[derive(Clone, Copy)]
struct EpollEvent {
    events: u32,
    data: u64,
}

#[repr(C)]
struct SockAddrNl {
    nl_family: u16,
    nl_pad: u16,
    nl_pid: u32,
    nl_groups: u32,
}

unsafe extern "C" {
    fn socket(domain: i32, ty: i32, protocol: i32) -> i32;
    fn socketpair(domain: i32, ty: i32, protocol: i32, sv: *mut i32) -> i32;
    fn bind(sockfd: i32, addr: *const c_void, addrlen: u32) -> i32;
    fn listen(sockfd: i32, backlog: i32) -> i32;
    fn accept4(sockfd: i32, addr: *mut SockAddrUn, addrlen: *mut u32, flags: i32) -> i32;
    fn connect(sockfd: i32, addr: *const SockAddrUn, addrlen: u32) -> i32;
    fn sendmsg(sockfd: i32, msg: *const MsgHdr, flags: i32) -> isize;
    fn recvmsg(sockfd: i32, msg: *mut MsgHdr, flags: i32) -> isize;
    fn getsockopt(
        sockfd: i32,
        level: i32,
        optname: i32,
        optval: *mut c_void,
        optlen: *mut u32,
    ) -> i32;
    fn fcntl(fd: i32, cmd: i32, ...) -> i32;
    fn memfd_create(name: *const u8, flags: u32) -> i32;
    fn ftruncate(fd: i32, length: i64) -> i32;
    fn lseek(fd: i32, offset: i64, whence: i32) -> i64;
    fn mmap(
        addr: *mut c_void,
        length: usize,
        prot: i32,
        flags: i32,
        fd: i32,
        offset: i64,
    ) -> *mut c_void;
    fn munmap(addr: *mut c_void, length: usize) -> i32;
    fn eventfd(initval: u32, flags: i32) -> i32;
    fn poll(fds: *mut PollFd, nfds: usize, timeout: i32) -> i32;
    fn read(fd: i32, buf: *mut c_void, count: usize) -> isize;
    fn write(fd: i32, buf: *const c_void, count: usize) -> isize;
    fn getrandom(buf: *mut c_void, buflen: usize, flags: u32) -> isize;
    fn epoll_create1(flags: i32) -> i32;
    fn epoll_ctl(epfd: i32, op: i32, fd: i32, event: *mut EpollEvent) -> i32;
    fn epoll_wait(epfd: i32, events: *mut EpollEvent, maxevents: i32, timeout: i32) -> i32;
    fn signal(signum: i32, handler: extern "C" fn(i32)) -> usize;
    fn kill(pid: i32, sig: i32) -> i32;
    fn open(path: *const i8, oflag: i32, ...) -> i32;
    fn ioctl(fd: i32, request: u64, ...) -> i32;
}

const fn cmsg_align(len: usize) -> usize {
    let align = size_of::<usize>();
    (len + align - 1) & !(align - 1)
}

const fn cmsg_space(len: usize) -> usize {
    cmsg_align(len) + cmsg_align(size_of::<CmsgHdr>())
}

const fn cmsg_len(len: usize) -> usize {
    cmsg_align(size_of::<CmsgHdr>()) + len
}

fn make_sockaddr_un(path: &Path) -> io::Result<(SockAddrUn, u32)> {
    let bytes = path.as_os_str().as_encoded_bytes();
    if bytes.is_empty() || bytes.len() >= 108 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "unix socket path length out of range",
        ));
    }
    let mut addr = SockAddrUn {
        sun_family: AF_UNIX as u16,
        sun_path: [0u8; 108],
    };
    addr.sun_path[..bytes.len()].copy_from_slice(bytes);
    let len = (size_of::<u16>() + bytes.len() + 1) as u32;
    Ok((addr, len))
}

/// Generates a 128-bit cryptographically random capability activation token via `getrandom`.
pub fn random_token() -> io::Result<[u8; 16]> {
    let mut buf = [0u8; 16];
    let mut filled = 0usize;
    while filled < buf.len() {
        let rc = unsafe {
            getrandom(
                buf[filled..].as_mut_ptr().cast::<c_void>(),
                buf.len() - filled,
                0,
            )
        };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        filled += rc as usize;
    }
    Ok(buf)
}

pub struct SeqPacketListener {
    fd: OwnedFd,
}

impl SeqPacketListener {
    pub fn bind(path: &Path) -> io::Result<Self> {
        let _ = std::fs::remove_file(path);
        let raw = unsafe { socket(AF_UNIX, SOCK_SEQPACKET | SOCK_CLOEXEC, 0) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let (addr, len) = make_sockaddr_un(path)?;
        if unsafe { bind(fd.as_raw_fd(), (&addr as *const SockAddrUn).cast::<c_void>(), len) } < 0 {
            return Err(io::Error::last_os_error());
        }
        if unsafe { listen(fd.as_raw_fd(), 128) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { fd })
    }

    pub fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        set_fd_nonblocking(self.fd.as_raw_fd(), nonblocking)
    }

    pub fn accept(&self) -> io::Result<SeqPacketStream> {
        let raw = unsafe {
            accept4(
                self.fd.as_raw_fd(),
                ptr::null_mut(),
                ptr::null_mut(),
                SOCK_CLOEXEC,
            )
        };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(SeqPacketStream {
            fd: unsafe { OwnedFd::from_raw_fd(raw) },
        })
    }
}

impl AsFd for SeqPacketListener {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

pub struct SeqPacketStream {
    fd: OwnedFd,
}

impl SeqPacketStream {
    pub fn connect(path: &Path) -> io::Result<Self> {
        let raw = unsafe { socket(AF_UNIX, SOCK_SEQPACKET | SOCK_CLOEXEC, 0) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let (addr, len) = make_sockaddr_un(path)?;
        if unsafe { connect(fd.as_raw_fd(), &addr, len) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { fd })
    }

    pub fn pair() -> io::Result<(Self, Self)> {
        let mut sv = [-1i32; 2];
        if unsafe { socketpair(AF_UNIX, SOCK_SEQPACKET | SOCK_CLOEXEC, 0, sv.as_mut_ptr()) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((
            Self {
                fd: unsafe { OwnedFd::from_raw_fd(sv[0]) },
            },
            Self {
                fd: unsafe { OwnedFd::from_raw_fd(sv[1]) },
            },
        ))
    }

    pub fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        set_fd_nonblocking(self.fd.as_raw_fd(), nonblocking)
    }

    pub fn peer_cred(&self) -> io::Result<PeerCred> {
        let mut cred = PeerCred {
            pid: 0,
            uid: 0,
            gid: 0,
        };
        let mut len = size_of::<PeerCred>() as u32;
        let rc = unsafe {
            getsockopt(
                self.fd.as_raw_fd(),
                SOL_SOCKET,
                SO_PEERCRED,
                (&mut cred as *mut PeerCred).cast::<c_void>(),
                &mut len,
            )
        };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(cred)
    }

    /// Sends one atomic packet with optional `SCM_RIGHTS` file descriptors.
    pub fn send_packet(&self, payload: &[u8], fds: &[BorrowedFd<'_>]) -> io::Result<usize> {
        if fds.len() > crate::MAX_FDS_PER_MSG {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "too many file descriptors for single packet",
            ));
        }

        let mut iov = IoVec {
            iov_base: payload.as_ptr() as *mut c_void,
            iov_len: payload.len(),
        };

        // 8-byte aligned control buffer large enough for MAX_FDS_PER_MSG raw fds.
        const CMSG_WORDS: usize = cmsg_space(crate::MAX_FDS_PER_MSG * size_of::<RawFd>()) / size_of::<usize>() + 1;
        let mut cmsg_buf = [0usize; CMSG_WORDS];

        let mut msg: MsgHdr = unsafe { zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;

        if !fds.is_empty() {
            let fds_bytes = fds.len() * size_of::<RawFd>();
            msg.msg_control = cmsg_buf.as_mut_ptr().cast::<c_void>();
            msg.msg_controllen = cmsg_space(fds_bytes);

            let hdr = msg.msg_control.cast::<CmsgHdr>();
            unsafe {
                (*hdr).cmsg_level = SOL_SOCKET;
                (*hdr).cmsg_type = SCM_RIGHTS;
                (*hdr).cmsg_len = cmsg_len(fds_bytes);
                let data = (msg.msg_control.cast::<u8>())
                    .add(cmsg_align(size_of::<CmsgHdr>()))
                    .cast::<RawFd>();
                for (i, fd) in fds.iter().enumerate() {
                    ptr::write_unaligned(data.add(i), fd.as_raw_fd());
                }
            }
        }

        loop {
            let n = unsafe { sendmsg(self.fd.as_raw_fd(), &msg, MSG_NOSIGNAL) };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            return Ok(n as usize);
        }
    }

    /// Receives one atomic packet and any attached `SCM_RIGHTS` fds (with `MSG_CMSG_CLOEXEC`).
    /// Returns `Ok(0)` on orderly EOF. Rejects truncated payloads or truncated cmsgs.
    pub fn recv_packet(&self, buf: &mut [u8], fds_out: &mut Vec<OwnedFd>) -> io::Result<usize> {
        fds_out.clear();

        let mut iov = IoVec {
            iov_base: buf.as_mut_ptr().cast::<c_void>(),
            iov_len: buf.len(),
        };

        const CMSG_WORDS: usize = cmsg_space(crate::MAX_FDS_PER_MSG * size_of::<RawFd>()) / size_of::<usize>() + 1;
        let mut cmsg_buf = [0usize; CMSG_WORDS];

        let mut msg: MsgHdr = unsafe { zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cmsg_buf.as_mut_ptr().cast::<c_void>();
        msg.msg_controllen = size_of::<[usize; CMSG_WORDS]>();

        let n = loop {
            let n = unsafe { recvmsg(self.fd.as_raw_fd(), &mut msg, MSG_CMSG_CLOEXEC) };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            break n as usize;
        };

        // Parse any received fds first so they are owned and closed on error paths.
        if msg.msg_controllen >= size_of::<CmsgHdr>() {
            let base = cmsg_buf.as_ptr().cast::<u8>();
            let mut offset = 0usize;
            while offset + size_of::<CmsgHdr>() <= msg.msg_controllen {
                let hdr = unsafe { &*base.add(offset).cast::<CmsgHdr>() };
                if hdr.cmsg_len < size_of::<CmsgHdr>() || offset + hdr.cmsg_len > msg.msg_controllen {
                    break;
                }
                if hdr.cmsg_level == SOL_SOCKET && hdr.cmsg_type == SCM_RIGHTS {
                    let data_off = cmsg_align(size_of::<CmsgHdr>());
                    let data_len = hdr.cmsg_len.saturating_sub(data_off);
                    let fd_count = data_len / size_of::<RawFd>();
                    let data_ptr = unsafe { base.add(offset + data_off).cast::<RawFd>() };
                    for i in 0..fd_count {
                        let raw = unsafe { ptr::read_unaligned(data_ptr.add(i)) };
                        if raw >= 0 {
                            fds_out.push(unsafe { OwnedFd::from_raw_fd(raw) });
                        }
                    }
                }
                let step = cmsg_align(hdr.cmsg_len);
                if step == 0 {
                    break;
                }
                offset += step;
            }
        }

        if (msg.msg_flags & (MSG_TRUNC | MSG_CTRUNC)) != 0 {
            fds_out.clear();
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "truncated seqpacket payload or control message",
            ));
        }

        Ok(n)
    }

    pub fn is_readable(&self, timeout_ms: i32) -> io::Result<bool> {
        let mut pfd = PollFd {
            fd: self.fd.as_raw_fd(),
            events: POLLIN,
            revents: 0,
        };
        let rc = unsafe { poll(&mut pfd, 1, timeout_ms) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(rc > 0 && (pfd.revents & POLLIN) != 0)
    }
}

impl AsFd for SeqPacketStream {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

fn set_fd_nonblocking(fd: RawFd, nonblocking: bool) -> io::Result<()> {
    let flags = unsafe { fcntl(fd, F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    let next = if nonblocking {
        flags | O_NONBLOCK
    } else {
        flags & !O_NONBLOCK
    };
    if unsafe { fcntl(fd, F_SETFL, next) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Shared memory buffer backed by Linux `memfd_create`.
#[derive(Debug)]
pub struct ShmMemfd {
    fd: OwnedFd,
    len: usize,
}

impl ShmMemfd {
    pub fn create(len: usize) -> io::Result<Self> {
        if len == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "shared memory buffer length must be non-zero",
            ));
        }
        let name = b"aether-shm\0";
        let raw = unsafe { memfd_create(name.as_ptr(), MFD_CLOEXEC | MFD_ALLOW_SEALING) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        if unsafe { ftruncate(fd.as_raw_fd(), len as i64) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { fd, len })
    }

    /// Wraps a received fd and validates its size via `lseek(SEEK_END)`.
    pub fn from_owned_fd(fd: OwnedFd, expected_min_len: usize) -> io::Result<Self> {
        let end = unsafe { lseek(fd.as_raw_fd(), 0, SEEK_END) };
        if end < 0 {
            return Err(io::Error::last_os_error());
        }
        let _ = unsafe { lseek(fd.as_raw_fd(), 0, SEEK_SET) };
        let len = end as usize;
        if len < expected_min_len || len == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "received memfd smaller than declared buffer size",
            ));
        }
        Ok(Self { fd, len })
    }

    /// Wraps an external DMA-BUF fd without requiring `lseek(SEEK_END)` to succeed or match linear size.
    pub fn from_dmabuf_fd(fd: OwnedFd, declared_len: usize) -> Self {
        let end = unsafe { lseek(fd.as_raw_fd(), 0, SEEK_END) };
        if end > 0 {
            let _ = unsafe { lseek(fd.as_raw_fd(), 0, SEEK_SET) };
            Self {
                fd,
                len: (end as usize).max(declared_len),
            }
        } else {
            Self {
                fd,
                len: declared_len.max(1),
            }
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn map_mut(&self) -> io::Result<MmapMut> {
        let ptr = unsafe {
            mmap(
                ptr::null_mut(),
                self.len,
                PROT_READ | PROT_WRITE,
                MAP_SHARED,
                self.fd.as_raw_fd(),
                0,
            )
        };
        if ptr as usize == usize::MAX {
            return Err(io::Error::last_os_error());
        }
        Ok(MmapMut {
            ptr: ptr.cast::<u8>(),
            len: self.len,
        })
    }

    pub fn map_read_only(&self) -> io::Result<MmapReadOnly> {
        let ptr = unsafe {
            mmap(
                ptr::null_mut(),
                self.len,
                PROT_READ,
                MAP_SHARED,
                self.fd.as_raw_fd(),
                0,
            )
        };
        if ptr as usize == usize::MAX {
            return Err(io::Error::last_os_error());
        }
        Ok(MmapReadOnly {
            ptr: ptr.cast::<u8>(),
            len: self.len,
        })
    }
}

impl AsFd for ShmMemfd {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

pub struct MmapMut {
    ptr: *mut u8,
    len: usize,
}

impl MmapMut {
    pub fn as_slice(&self) -> &[u8] {
        unsafe { slice::from_raw_parts(self.ptr, self.len) }
    }

    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        unsafe { slice::from_raw_parts_mut(self.ptr, self.len) }
    }
}

impl Drop for MmapMut {
    fn drop(&mut self) {
        unsafe {
            let _ = munmap(self.ptr.cast::<c_void>(), self.len);
        }
    }
}

pub struct MmapReadOnly {
    ptr: *const u8,
    len: usize,
}

impl MmapReadOnly {
    pub fn as_slice(&self) -> &[u8] {
        unsafe { slice::from_raw_parts(self.ptr, self.len) }
    }
}

impl Drop for MmapReadOnly {
    fn drop(&mut self) {
        unsafe {
            let _ = munmap(self.ptr as *mut c_void, self.len);
        }
    }
}

/// Explicit synchronization fence backed by `eventfd`.
///
/// Invariant: eventfd counter > 0 denotes signaled state; readers check readiness
/// via `poll(POLLIN)` without draining so signal observation is idempotent across observers.
pub struct SyncFence {
    fd: OwnedFd,
}

impl SyncFence {
    pub fn create() -> io::Result<Self> {
        let raw = unsafe { eventfd(0, EFD_CLOEXEC | EFD_NONBLOCK) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            fd: unsafe { OwnedFd::from_raw_fd(raw) },
        })
    }

    pub fn from_owned_fd(fd: OwnedFd) -> Self {
        Self { fd }
    }

    pub fn signal(&self) -> io::Result<()> {
        let val: u64 = 1;
        let rc = unsafe {
            write(
                self.fd.as_raw_fd(),
                (&val as *const u64).cast::<c_void>(),
                size_of::<u64>(),
            )
        };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn is_signaled(&self) -> io::Result<bool> {
        let mut pfd = PollFd {
            fd: self.fd.as_raw_fd(),
            events: POLLIN,
            revents: 0,
        };
        let rc = unsafe { poll(&mut pfd, 1, 0) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(rc > 0 && (pfd.revents & POLLIN) != 0)
    }

    /// Drains and returns the non-blocking `eventfd` counter (`Ok(0)` on `WouldBlock`).
    pub fn drain(&self) -> io::Result<u64> {
        let mut val: u64 = 0;
        let rc = unsafe {
            read(
                self.fd.as_raw_fd(),
                (&mut val as *mut u64).cast::<c_void>(),
                size_of::<u64>(),
            )
        };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::WouldBlock {
                return Ok(0);
            }
            return Err(err);
        }
        Ok(val)
    }
}

impl AsFd for SyncFence {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

/// Linux `epoll` instance for event-driven daemon loops (`EPOLL_CLOEXEC`).
pub struct Epoll {
    fd: OwnedFd,
    registered: Vec<RawFd>,
}

impl Epoll {
    pub fn create() -> io::Result<Self> {
        let raw = unsafe { epoll_create1(EPOLL_CLOEXEC) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            fd: unsafe { OwnedFd::from_raw_fd(raw) },
            registered: Vec::new(),
        })
    }

    /// Synchronizes the watched fd set (`EPOLLIN`) against the current active fds.
    pub fn sync_fds(&mut self, fds: &[BorrowedFd<'_>]) -> io::Result<()> {
        let desired: Vec<RawFd> = fds.iter().map(|f| f.as_raw_fd()).collect();

        // Remove stale fds (ignore EBADF/ENOENT if kernel already auto-removed closed fd).
        self.registered.retain(|&raw| {
            if desired.contains(&raw) {
                true
            } else {
                unsafe {
                    let _ = epoll_ctl(self.fd.as_raw_fd(), EPOLL_CTL_DEL, raw, ptr::null_mut());
                }
                false
            }
        });

        for &raw in &desired {
            if !self.registered.contains(&raw) {
                let mut ev = EpollEvent {
                    events: EPOLLIN,
                    data: raw as u64,
                };
                let rc = unsafe { epoll_ctl(self.fd.as_raw_fd(), EPOLL_CTL_ADD, raw, &mut ev) };
                if rc < 0 {
                    let err = io::Error::last_os_error();
                    if err.raw_os_error() != Some(17) {
                        // EEXIST
                        return Err(err);
                    }
                }
                self.registered.push(raw);
            }
        }
        Ok(())
    }

    /// Blocks until at least one fd is readable, timeout expires, or EINTR occurs.
    /// Returns the number of ready events (0 on timeout or EINTR).
    pub fn wait(&self, timeout_ms: i32) -> io::Result<usize> {
        let mut events = [EpollEvent { events: 0, data: 0 }; 32];
        let rc = unsafe {
            epoll_wait(
                self.fd.as_raw_fd(),
                events.as_mut_ptr(),
                events.len() as i32,
                timeout_ms,
            )
        };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                return Ok(0);
            }
            return Err(err);
        }
        Ok(rc as usize)
    }
}

static TERMINATE_FLAG: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

extern "C" fn handle_termination_signal(_sig: i32) {
    TERMINATE_FLAG.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// Installs async-signal-safe SIGINT/SIGTERM handlers setting a process-wide shutdown flag.
pub fn install_termination_handler() -> &'static std::sync::atomic::AtomicBool {
    TERMINATE_FLAG.store(false, std::sync::atomic::Ordering::SeqCst);
    unsafe {
        let _ = signal(SIGINT, handle_termination_signal);
        let _ = signal(SIGTERM, handle_termination_signal);
    }
    &TERMINATE_FLAG
}

/// Sends SIGTERM to a child daemon process for graceful shutdown testing.
pub fn send_sigterm(pid: u32) -> io::Result<()> {
    let rc = unsafe { kill(pid as i32, SIGTERM) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Event-driven Linux kernel uevent monitor (`NETLINK_KOBJECT_UEVENT`, multicast group 1)
/// for zero-overhead DRM display hotplug / power-cycle detection via `epoll`.
pub struct UeventMonitor {
    fd: OwnedFd,
}

impl UeventMonitor {
    pub fn open() -> io::Result<Self> {
        let raw = unsafe {
            socket(
                AF_NETLINK,
                SOCK_DGRAM | SOCK_CLOEXEC | SOCK_NONBLOCK,
                NETLINK_KOBJECT_UEVENT,
            )
        };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let addr = SockAddrNl {
            nl_family: AF_NETLINK as u16,
            nl_pad: 0,
            nl_pid: 0,
            nl_groups: 1,
        };
        let rc = unsafe {
            bind(
                fd.as_raw_fd(),
                (&addr as *const SockAddrNl).cast::<c_void>(),
                size_of::<SockAddrNl>() as u32,
            )
        };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { fd })
    }

    /// Drains all pending kernel uevents and returns `true` if any `SUBSYSTEM=drm` hotplug
    /// or connector-change event was observed.
    pub fn poll_drm_hotplug(&self) -> bool {
        let mut buf = [0u8; 4096];
        let mut saw_drm = false;
        loop {
            let n = unsafe {
                read(
                    self.fd.as_raw_fd(),
                    buf.as_mut_ptr().cast::<c_void>(),
                    buf.len(),
                )
            };
            if n <= 0 {
                break;
            }
            let pkt = &buf[..n as usize];
            let mut is_drm = false;
            let mut is_hotplug = false;
            for field in pkt.split(|&b| b == 0) {
                if field == b"SUBSYSTEM=drm" {
                    is_drm = true;
                } else if field == b"HOTPLUG=1" {
                    is_hotplug = true;
                }
            }
            if is_drm && is_hotplug {
                saw_drm = true;
            }
        }
        saw_drm
    }
}

impl AsFd for UeventMonitor {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

/// Acquires or releases exclusive Linux `evdev` grab (`EVIOCGRAB`) on an input device fd.
///
/// While grabbed, kernel VT line disciplines do not receive keystrokes (preventing Ctrl+C
/// or typed text from leaking to the underlying console). Automatically released on fd close.
pub fn evdev_set_grab(fd: BorrowedFd<'_>, grab: bool) -> io::Result<()> {
    let arg: usize = if grab { 1 } else { 0 };
    let rc = unsafe { ioctl(fd.as_raw_fd(), EVIOCGRAB, arg) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Queries live kernel key-state bitmask (`EVIOCGKEY`, 768 key bits) for `SYN_DROPPED` recovery.
pub fn evdev_get_key_state(fd: BorrowedFd<'_>, out: &mut [u8; 96]) -> io::Result<()> {
    out.fill(0);
    let rc = unsafe { ioctl(fd.as_raw_fd(), EVIOCGKEY_96, out.as_mut_ptr() as usize) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Returns the currently active Linux virtual terminal number (1..=63), if detectable.
pub fn active_vt() -> Option<u8> {
    // Sysfs `/sys/class/tty/tty0/active` is world-readable even without TTY device permissions.
    if let Ok(text) = std::fs::read_to_string("/sys/class/tty/tty0/active") {
        let trimmed = text.trim();
        if let Some(rest) = trimmed.strip_prefix("tty") {
            if let Ok(n) = rest.parse::<u8>() {
                if (1..=63).contains(&n) {
                    return Some(n);
                }
            }
        }
    }
    let mut st = VtStat {
        v_active: 0,
        v_signal: 0,
        v_state: 0,
    };
    for path in [b"/dev/tty\0".as_slice(), b"/dev/tty0\0".as_slice()] {
        let raw = unsafe { open(path.as_ptr().cast::<i8>(), O_RDWR | O_CLOEXEC) };
        if raw >= 0 {
            let fd = unsafe { OwnedFd::from_raw_fd(raw) };
            let rc = unsafe { ioctl(fd.as_raw_fd(), VT_GETSTATE, &mut st as *mut VtStat) };
            if rc == 0 && st.v_active > 0 && st.v_active <= 63 {
                return Some(st.v_active as u8);
            }
        }
    }
    if unsafe { ioctl(0, VT_GETSTATE, &mut st as *mut VtStat) } == 0
        && st.v_active > 0
        && st.v_active <= 63
    {
        return Some(st.v_active as u8);
    }
    None
}

/// Switches the active Linux virtual terminal (`VT_ACTIVATE`, with `systemd-logind` D-Bus and `chvt` fallbacks).
pub fn switch_vt(vt: u8) -> io::Result<()> {
    if vt == 0 || vt > 63 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "VT number out of range",
        ));
    }
    for path in [
        b"/dev/tty\0".as_slice(),
        b"/dev/tty0\0".as_slice(),
        b"/dev/console\0".as_slice(),
    ] {
        let raw = unsafe { open(path.as_ptr().cast::<i8>(), O_RDWR | O_CLOEXEC) };
        if raw >= 0 {
            let fd = unsafe { OwnedFd::from_raw_fd(raw) };
            let rc = unsafe { ioctl(fd.as_raw_fd(), VT_ACTIVATE, vt as i32) };
            if rc == 0 {
                return Ok(());
            }
        }
    }
    if unsafe { ioctl(0, VT_ACTIVATE, vt as i32) } == 0 {
        return Ok(());
    }
    let last_err = io::Error::last_os_error();

    // Unprivileged fallback via systemd-logind (`org.freedesktop.login1.Seat.SwitchTo`).
    let vt_str = vt.to_string();
    if let Ok(status) = std::process::Command::new("busctl")
        .args([
            "call",
            "org.freedesktop.login1",
            "/org/freedesktop/login1/seat/seat0",
            "org.freedesktop.login1.Seat",
            "SwitchTo",
            "u",
            &vt_str,
        ])
        .status()
    {
        if status.success() {
            return Ok(());
        }
    }
    if let Ok(status) = std::process::Command::new("chvt").arg(&vt_str).status() {
        if status.success() {
            return Ok(());
        }
    }
    Err(last_err)
}

/// `AF_UNIX` `SOCK_STREAM` listener with `SCM_RIGHTS` support (used by the Wayland bridge).
pub struct UnixStreamListener {
    fd: OwnedFd,
}

impl UnixStreamListener {
    pub fn bind(path: &Path) -> io::Result<Self> {
        let _ = std::fs::remove_file(path);
        let raw = unsafe { socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let (addr, len) = make_sockaddr_un(path)?;
        if unsafe { bind(fd.as_raw_fd(), (&addr as *const SockAddrUn).cast::<c_void>(), len) } < 0 {
            return Err(io::Error::last_os_error());
        }
        if unsafe { listen(fd.as_raw_fd(), 64) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { fd })
    }

    pub fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        set_fd_nonblocking(self.fd.as_raw_fd(), nonblocking)
    }

    pub fn accept(&self) -> io::Result<UnixStreamFd> {
        let raw = unsafe {
            accept4(
                self.fd.as_raw_fd(),
                ptr::null_mut(),
                ptr::null_mut(),
                SOCK_CLOEXEC,
            )
        };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(UnixStreamFd {
            fd: unsafe { OwnedFd::from_raw_fd(raw) },
        })
    }
}

impl AsFd for UnixStreamListener {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

/// `AF_UNIX` `SOCK_STREAM` socket supporting `sendmsg`/`recvmsg` `SCM_RIGHTS` fd passing.
pub struct UnixStreamFd {
    fd: OwnedFd,
}

impl UnixStreamFd {
    pub fn connect(path: &Path) -> io::Result<Self> {
        let raw = unsafe { socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let (addr, len) = make_sockaddr_un(path)?;
        if unsafe { connect(fd.as_raw_fd(), &addr, len) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { fd })
    }

    pub fn pair() -> io::Result<(Self, Self)> {
        let mut sv = [-1i32; 2];
        if unsafe { socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0, sv.as_mut_ptr()) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((
            Self {
                fd: unsafe { OwnedFd::from_raw_fd(sv[0]) },
            },
            Self {
                fd: unsafe { OwnedFd::from_raw_fd(sv[1]) },
            },
        ))
    }

    /// Creates an `AF_UNIX` `SOCK_STREAM` pair where the first end has `FD_CLOEXEC` set and
    /// the second end is inheritable across `exec` (for `Xwayland -wm <fd>`).
    pub fn pair_inheritable() -> io::Result<(Self, OwnedFd)> {
        let mut sv = [-1i32; 2];
        if unsafe { socketpair(AF_UNIX, SOCK_STREAM, 0, sv.as_mut_ptr()) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let parent_fd = unsafe { OwnedFd::from_raw_fd(sv[0]) };
        let child_fd = unsafe { OwnedFd::from_raw_fd(sv[1]) };
        if unsafe { fcntl(parent_fd.as_raw_fd(), F_SETFD, FD_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((Self { fd: parent_fd }, child_fd))
    }

    pub fn raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    pub fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        set_fd_nonblocking(self.fd.as_raw_fd(), nonblocking)
    }

    pub fn peer_cred(&self) -> io::Result<PeerCred> {
        let mut cred = PeerCred {
            pid: 0,
            uid: 0,
            gid: 0,
        };
        let mut len = size_of::<PeerCred>() as u32;
        let rc = unsafe {
            getsockopt(
                self.fd.as_raw_fd(),
                SOL_SOCKET,
                SO_PEERCRED,
                (&mut cred as *mut PeerCred).cast::<c_void>(),
                &mut len,
            )
        };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(cred)
    }

    pub fn send_bytes(&self, payload: &[u8], fds: &[BorrowedFd<'_>]) -> io::Result<usize> {
        if fds.len() > crate::MAX_FDS_PER_MSG {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "too many file descriptors",
            ));
        }
        let mut iov = IoVec {
            iov_base: payload.as_ptr() as *mut c_void,
            iov_len: payload.len(),
        };
        const CMSG_WORDS: usize =
            cmsg_space(crate::MAX_FDS_PER_MSG * size_of::<RawFd>()) / size_of::<usize>() + 1;
        let mut cmsg_buf = [0usize; CMSG_WORDS];
        let mut msg: MsgHdr = unsafe { zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        if !fds.is_empty() {
            let fds_bytes = fds.len() * size_of::<RawFd>();
            msg.msg_control = cmsg_buf.as_mut_ptr().cast::<c_void>();
            msg.msg_controllen = cmsg_space(fds_bytes);
            let hdr = msg.msg_control.cast::<CmsgHdr>();
            unsafe {
                (*hdr).cmsg_level = SOL_SOCKET;
                (*hdr).cmsg_type = SCM_RIGHTS;
                (*hdr).cmsg_len = cmsg_len(fds_bytes);
                let data = (msg.msg_control.cast::<u8>())
                    .add(cmsg_align(size_of::<CmsgHdr>()))
                    .cast::<RawFd>();
                for (i, fd) in fds.iter().enumerate() {
                    ptr::write_unaligned(data.add(i), fd.as_raw_fd());
                }
            }
        }
        loop {
            let n = unsafe { sendmsg(self.fd.as_raw_fd(), &msg, MSG_NOSIGNAL) };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            return Ok(n as usize);
        }
    }

    pub fn recv_bytes(&self, buf: &mut [u8], fds_out: &mut Vec<OwnedFd>) -> io::Result<usize> {
        let mut iov = IoVec {
            iov_base: buf.as_mut_ptr().cast::<c_void>(),
            iov_len: buf.len(),
        };
        const CMSG_WORDS: usize =
            cmsg_space(crate::MAX_FDS_PER_MSG * size_of::<RawFd>()) / size_of::<usize>() + 1;
        let mut cmsg_buf = [0usize; CMSG_WORDS];
        let mut msg: MsgHdr = unsafe { zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cmsg_buf.as_mut_ptr().cast::<c_void>();
        msg.msg_controllen = size_of::<[usize; CMSG_WORDS]>();

        let n = loop {
            let n = unsafe { recvmsg(self.fd.as_raw_fd(), &mut msg, MSG_CMSG_CLOEXEC) };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            break n as usize;
        };

        if msg.msg_controllen >= size_of::<CmsgHdr>() {
            let base = cmsg_buf.as_ptr().cast::<u8>();
            let mut offset = 0usize;
            while offset + size_of::<CmsgHdr>() <= msg.msg_controllen {
                let hdr = unsafe { &*base.add(offset).cast::<CmsgHdr>() };
                if hdr.cmsg_len < size_of::<CmsgHdr>() || offset + hdr.cmsg_len > msg.msg_controllen
                {
                    break;
                }
                if hdr.cmsg_level == SOL_SOCKET && hdr.cmsg_type == SCM_RIGHTS {
                    let data_off = cmsg_align(size_of::<CmsgHdr>());
                    let data_len = hdr.cmsg_len.saturating_sub(data_off);
                    let fd_count = data_len / size_of::<RawFd>();
                    let data_ptr = unsafe { base.add(offset + data_off).cast::<RawFd>() };
                    for i in 0..fd_count {
                        let raw = unsafe { ptr::read_unaligned(data_ptr.add(i)) };
                        if raw >= 0 {
                            fds_out.push(unsafe { OwnedFd::from_raw_fd(raw) });
                        }
                    }
                }
                let step = cmsg_align(hdr.cmsg_len);
                if step == 0 {
                    break;
                }
                offset += step;
            }
        }
        Ok(n)
    }
}

impl AsFd for UnixStreamFd {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seqpacket_passes_memfd_and_sync_fence() {
        let (a, b) = SeqPacketStream::pair().expect("socketpair");
        let cred = a.peer_cred().expect("peer_cred");
        assert!(cred.pid > 0);

        let shm = ShmMemfd::create(4096).expect("memfd");
        {
            let mut map = shm.map_mut().expect("map_mut");
            map.as_mut_slice()[..4].copy_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
        }

        let fence = SyncFence::create().expect("eventfd");
        assert!(!fence.is_signaled().expect("poll"));

        let payload = b"hello-aether";
        a.send_packet(payload, &[shm.as_fd(), fence.as_fd()])
            .expect("send_packet");

        let mut buf = [0u8; 64];
        let mut fds = Vec::new();
        let n = b.recv_packet(&mut buf, &mut fds).expect("recv_packet");
        assert_eq!(&buf[..n], payload);
        assert_eq!(fds.len(), 2);

        let rx_fence = SyncFence::from_owned_fd(fds.pop().unwrap());
        let rx_shm = ShmMemfd::from_owned_fd(fds.pop().unwrap(), 4096).expect("rx memfd");
        assert_eq!(&rx_shm.map_read_only().unwrap().as_slice()[..4], &[0xDE, 0xAD, 0xBE, 0xEF]);
        assert!(!rx_fence.is_signaled().unwrap());
        fence.signal().unwrap();
        assert!(rx_fence.is_signaled().unwrap());
        // Idempotent readiness check.
        assert!(rx_fence.is_signaled().unwrap());
    }

    #[test]
    fn epoll_wakes_on_seqpacket_readable() {
        let (a, b) = SeqPacketStream::pair().unwrap();
        let mut ep = Epoll::create().unwrap();
        ep.sync_fds(&[b.as_fd()]).unwrap();
        assert_eq!(ep.wait(0).unwrap(), 0);
        a.send_packet(b"wake", &[]).unwrap();
        assert_eq!(ep.wait(50).unwrap(), 1);
    }

    #[test]
    fn uevent_monitor_opens_and_polls_nonblocking() {
        let mon = UeventMonitor::open().unwrap();
        let _ = mon.poll_drm_hotplug();
    }
}
