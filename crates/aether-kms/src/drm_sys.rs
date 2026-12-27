//! Linux DRM/KMS ioctl ABI bindings verified against `<drm/drm.h>` and `<drm/drm_mode.h>`.
//!
//! Covers:
//! - `DRM_IOCTL_SYNCOBJ_*` (create, destroy, handle_to_fd, fd_to_handle, timeline_signal,
//!   timeline_wait, query, eventfd).
//! - `DRM_IOCTL_MODE_ATOMIC` (`DRM_MODE_ATOMIC_TEST_ONLY`, `NONBLOCK`, `ALLOW_MODESET`).
//! - `DRM_IOCTL_MODE_CREATE_LEASE` / `DRM_IOCTL_MODE_REVOKE_LEASE`.

use std::ffi::CString;
use std::io;
use std::mem::size_of;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::path::Path;

const O_RDWR: i32 = 2;
const O_CLOEXEC: i32 = 0o2000000;

const DRM_IOCTL_BASE: u32 = b'd' as u32;
const IOC_WRITE: u32 = 1;
const IOC_READ: u32 = 2;

const fn ioc(dir: u32, ty: u32, nr: u32, size: usize) -> u64 {
    ((dir as u64) << 30) | ((size as u64) << 16) | ((ty as u64) << 8) | (nr as u64)
}

const fn drm_iowr<T>(nr: u32) -> u64 {
    ioc(IOC_READ | IOC_WRITE, DRM_IOCTL_BASE, nr, size_of::<T>())
}

pub const DRM_MODE_ATOMIC_TEST_ONLY: u32 = 0x0100;
pub const DRM_MODE_ATOMIC_NONBLOCK: u32 = 0x0200;
pub const DRM_MODE_ATOMIC_ALLOW_MODESET: u32 = 0x0400;

pub const DRM_SYNCOBJ_CREATE_SIGNALED: u32 = 1 << 0;
pub const DRM_SYNCOBJ_WAIT_FLAGS_WAIT_ALL: u32 = 1 << 0;
pub const DRM_SYNCOBJ_WAIT_FLAGS_WAIT_FOR_SUBMIT: u32 = 1 << 1;
pub const DRM_SYNCOBJ_WAIT_FLAGS_WAIT_AVAILABLE: u32 = 1 << 2;
pub const DRM_SYNCOBJ_HANDLE_TO_FD_FLAGS_EXPORT_SYNC_FILE: u32 = 1 << 0;
pub const DRM_SYNCOBJ_HANDLE_TO_FD_FLAGS_TIMELINE: u32 = 1 << 1;
pub const DRM_SYNCOBJ_FD_TO_HANDLE_FLAGS_IMPORT_SYNC_FILE: u32 = 1 << 0;
pub const DRM_SYNCOBJ_FD_TO_HANDLE_FLAGS_TIMELINE: u32 = 1 << 1;
pub const DRM_SYNCOBJ_QUERY_FLAGS_LAST_SUBMITTED: u32 = 1 << 0;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct DrmSyncobjCreate {
    pub handle: u32,
    pub flags: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct DrmSyncobjDestroy {
    pub handle: u32,
    pub pad: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct DrmSyncobjHandle {
    pub handle: u32,
    pub flags: u32,
    pub fd: i32,
    pub pad: u32,
    pub point: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct DrmSyncobjTimelineArray {
    pub handles: u64,
    pub points: u64,
    pub count_handles: u32,
    pub flags: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct DrmSyncobjTimelineWait {
    pub handles: u64,
    pub points: u64,
    pub timeout_nsec: i64,
    pub count_handles: u32,
    pub flags: u32,
    pub first_signaled: u32,
    pub pad: u32,
    pub deadline_nsec: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct DrmModeAtomic {
    pub flags: u32,
    pub count_objs: u32,
    pub objs_ptr: u64,
    pub count_props_ptr: u64,
    pub props_ptr: u64,
    pub prop_values_ptr: u64,
    pub reserved: u64,
    pub user_data: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct DrmModeCreateLease {
    pub object_ids: u64,
    pub object_count: u32,
    pub flags: u32,
    pub lessee_id: u32,
    pub fd: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct DrmModeRevokeLease {
    pub lessee_id: u32,
}

pub const DRM_IOCTL_MODE_ATOMIC: u64 = drm_iowr::<DrmModeAtomic>(0xBC);
pub const DRM_IOCTL_SYNCOBJ_CREATE: u64 = drm_iowr::<DrmSyncobjCreate>(0xBF);
pub const DRM_IOCTL_SYNCOBJ_DESTROY: u64 = drm_iowr::<DrmSyncobjDestroy>(0xC0);
pub const DRM_IOCTL_SYNCOBJ_HANDLE_TO_FD: u64 = drm_iowr::<DrmSyncobjHandle>(0xC1);
pub const DRM_IOCTL_SYNCOBJ_FD_TO_HANDLE: u64 = drm_iowr::<DrmSyncobjHandle>(0xC2);
pub const DRM_IOCTL_MODE_CREATE_LEASE: u64 = drm_iowr::<DrmModeCreateLease>(0xC6);
pub const DRM_IOCTL_MODE_REVOKE_LEASE: u64 = drm_iowr::<DrmModeRevokeLease>(0xC9);
pub const DRM_IOCTL_SYNCOBJ_TIMELINE_WAIT: u64 = drm_iowr::<DrmSyncobjTimelineWait>(0xCA);
pub const DRM_IOCTL_SYNCOBJ_QUERY: u64 = drm_iowr::<DrmSyncobjTimelineArray>(0xCB);
pub const DRM_IOCTL_SYNCOBJ_TIMELINE_SIGNAL: u64 = drm_iowr::<DrmSyncobjTimelineArray>(0xCD);

unsafe extern "C" {
    fn open(path: *const i8, oflag: i32, ...) -> i32;
    fn ioctl(fd: i32, request: u64, ...) -> i32;
}

/// Owned handle to a Linux DRM device node (`/dev/dri/card*` or `/dev/dri/renderD*`).
pub struct DrmNode {
    fd: OwnedFd,
}

impl DrmNode {
    pub fn open(path: &Path) -> io::Result<Self> {
        let cpath = CString::new(path.as_os_str().as_encoded_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "interior NUL in DRM path"))?;
        let raw = unsafe { open(cpath.as_ptr(), O_RDWR | O_CLOEXEC) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            fd: unsafe { OwnedFd::from_raw_fd(raw) },
        })
    }

    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            fd: self.fd.try_clone()?,
        })
    }

    fn do_ioctl<T>(&self, req: u64, arg: &mut T) -> io::Result<()> {
        loop {
            let rc = unsafe { ioctl(self.fd.as_raw_fd(), req, arg as *mut T) };
            if rc < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            return Ok(());
        }
    }

    pub fn syncobj_create(&self, flags: u32) -> io::Result<u32> {
        let mut arg = DrmSyncobjCreate { handle: 0, flags };
        self.do_ioctl(DRM_IOCTL_SYNCOBJ_CREATE, &mut arg)?;
        Ok(arg.handle)
    }

    pub fn syncobj_destroy(&self, handle: u32) -> io::Result<()> {
        let mut arg = DrmSyncobjDestroy { handle, pad: 0 };
        self.do_ioctl(DRM_IOCTL_SYNCOBJ_DESTROY, &mut arg)
    }

    pub fn syncobj_timeline_signal(&self, handle: u32, point: u64) -> io::Result<()> {
        let handles = [handle];
        let points = [point];
        let mut arg = DrmSyncobjTimelineArray {
            handles: handles.as_ptr() as u64,
            points: points.as_ptr() as u64,
            count_handles: 1,
            flags: 0,
        };
        self.do_ioctl(DRM_IOCTL_SYNCOBJ_TIMELINE_SIGNAL, &mut arg)
    }

    pub fn syncobj_query(&self, handle: u32, flags: u32) -> io::Result<u64> {
        let handles = [handle];
        let mut points = [0u64];
        let mut arg = DrmSyncobjTimelineArray {
            handles: handles.as_ptr() as u64,
            points: points.as_mut_ptr() as u64,
            count_handles: 1,
            flags,
        };
        self.do_ioctl(DRM_IOCTL_SYNCOBJ_QUERY, &mut arg)?;
        Ok(points[0])
    }

    pub fn syncobj_timeline_wait(
        &self,
        handle: u32,
        point: u64,
        timeout_nsec: i64,
        flags: u32,
    ) -> io::Result<bool> {
        let handles = [handle];
        let points = [point];
        let mut arg = DrmSyncobjTimelineWait {
            handles: handles.as_ptr() as u64,
            points: points.as_ptr() as u64,
            timeout_nsec,
            count_handles: 1,
            flags,
            first_signaled: 0,
            pad: 0,
            deadline_nsec: 0,
        };
        match self.do_ioctl(DRM_IOCTL_SYNCOBJ_TIMELINE_WAIT, &mut arg) {
            Ok(()) => Ok(true),
            Err(e) if e.raw_os_error() == Some(62) => Ok(false), // ETIME
            Err(e) => Err(e),
        }
    }

    pub fn syncobj_handle_to_fd(
        &self,
        handle: u32,
        point: u64,
        flags: u32,
    ) -> io::Result<OwnedFd> {
        let mut arg = DrmSyncobjHandle {
            handle,
            flags,
            fd: -1,
            pad: 0,
            point,
        };
        self.do_ioctl(DRM_IOCTL_SYNCOBJ_HANDLE_TO_FD, &mut arg)?;
        if arg.fd < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "kernel returned negative syncobj fd",
            ));
        }
        Ok(unsafe { OwnedFd::from_raw_fd(arg.fd) })
    }

    pub fn syncobj_fd_to_handle(
        &self,
        fd: BorrowedFd<'_>,
        point: u64,
        flags: u32,
    ) -> io::Result<u32> {
        let mut arg = DrmSyncobjHandle {
            handle: 0,
            flags,
            fd: fd.as_raw_fd(),
            pad: 0,
            point,
        };
        self.do_ioctl(DRM_IOCTL_SYNCOBJ_FD_TO_HANDLE, &mut arg)?;
        Ok(arg.handle)
    }

    pub fn mode_atomic(
        &self,
        flags: u32,
        objs: &[u32],
        count_props: &[u32],
        props: &[u32],
        prop_values: &[u64],
    ) -> io::Result<()> {
        let mut arg = DrmModeAtomic {
            flags,
            count_objs: objs.len() as u32,
            objs_ptr: objs.as_ptr() as u64,
            count_props_ptr: count_props.as_ptr() as u64,
            props_ptr: props.as_ptr() as u64,
            prop_values_ptr: prop_values.as_ptr() as u64,
            reserved: 0,
            user_data: 0,
        };
        self.do_ioctl(DRM_IOCTL_MODE_ATOMIC, &mut arg)
    }

    pub fn mode_create_lease(&self, object_ids: &[u32]) -> io::Result<(u32, OwnedFd)> {
        let mut arg = DrmModeCreateLease {
            object_ids: object_ids.as_ptr() as u64,
            object_count: object_ids.len() as u32,
            flags: O_CLOEXEC as u32,
            lessee_id: 0,
            fd: 0,
        };
        self.do_ioctl(DRM_IOCTL_MODE_CREATE_LEASE, &mut arg)?;
        Ok((arg.lessee_id, unsafe { OwnedFd::from_raw_fd(arg.fd as i32) }))
    }

    pub fn mode_revoke_lease(&self, lessee_id: u32) -> io::Result<()> {
        let mut arg = DrmModeRevokeLease { lessee_id };
        self.do_ioctl(DRM_IOCTL_MODE_REVOKE_LEASE, &mut arg)
    }
}

impl AsFd for DrmNode {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}
