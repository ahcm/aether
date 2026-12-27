//! Trait-backed explicit timeline synchronization (`drm-syncobj` + headless `eventfd`).

use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::sync::atomic::{AtomicU64, Ordering};

use aether_wire::SyncFence;

use crate::drm_sys::{
    DRM_SYNCOBJ_HANDLE_TO_FD_FLAGS_EXPORT_SYNC_FILE, DRM_SYNCOBJ_HANDLE_TO_FD_FLAGS_TIMELINE,
    DRM_SYNCOBJ_WAIT_FLAGS_WAIT_ALL, DRM_SYNCOBJ_WAIT_FLAGS_WAIT_FOR_SUBMIT, DrmNode,
};

/// Explicit timeline semaphore contract shared across headless and DRM/KMS backends.
pub trait TimelineSync {
    fn signal(&self, point: u64) -> io::Result<()>;
    fn is_signaled(&self, point: u64) -> io::Result<bool>;
    fn query_last_signaled(&self) -> io::Result<u64>;
    fn export_fd(&self, point: u64) -> io::Result<OwnedFd>;
}

/// Deterministic headless timeline semaphore backed by `eventfd` + atomic watermark.
pub struct EventFdTimeline {
    fence: SyncFence,
    watermark: AtomicU64,
}

impl EventFdTimeline {
    pub fn create() -> io::Result<Self> {
        Ok(Self {
            fence: SyncFence::create()?,
            watermark: AtomicU64::new(0),
        })
    }
}

impl TimelineSync for EventFdTimeline {
    fn signal(&self, point: u64) -> io::Result<()> {
        let mut cur = self.watermark.load(Ordering::Acquire);
        while point > cur {
            match self.watermark.compare_exchange_weak(
                cur,
                point,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(next) => cur = next,
            }
        }
        self.fence.signal()
    }

    fn is_signaled(&self, point: u64) -> io::Result<bool> {
        Ok(self.watermark.load(Ordering::Acquire) >= point)
    }

    fn query_last_signaled(&self) -> io::Result<u64> {
        Ok(self.watermark.load(Ordering::Acquire))
    }

    fn export_fd(&self, _point: u64) -> io::Result<OwnedFd> {
        self.fence.as_fd().try_clone_to_owned()
    }
}

/// Kernel `drm-syncobj` timeline semaphore backed by real DRM ioctls.
pub struct DrmSyncobjTimeline {
    node: DrmNode,
    handle: u32,
}

impl DrmSyncobjTimeline {
    pub fn create(node: DrmNode) -> io::Result<Self> {
        let handle = node.syncobj_create(0)?;
        Ok(Self { node, handle })
    }

    pub fn handle(&self) -> u32 {
        self.handle
    }

    pub fn export_syncobj_fd(&self) -> io::Result<OwnedFd> {
        self.node.syncobj_handle_to_fd(self.handle, 0, 0)
    }
}

impl TimelineSync for DrmSyncobjTimeline {
    fn signal(&self, point: u64) -> io::Result<()> {
        self.node.syncobj_timeline_signal(self.handle, point)
    }

    fn is_signaled(&self, point: u64) -> io::Result<bool> {
        // WAIT_FOR_SUBMIT avoids -EINVAL when no fence has been submitted for `point` yet;
        // with timeout_nsec=0 the kernel returns -ETIME (mapped to Ok(false)) until signaled.
        self.node.syncobj_timeline_wait(
            self.handle,
            point,
            0,
            DRM_SYNCOBJ_WAIT_FLAGS_WAIT_ALL | DRM_SYNCOBJ_WAIT_FLAGS_WAIT_FOR_SUBMIT,
        )
    }

    fn query_last_signaled(&self) -> io::Result<u64> {
        self.node.syncobj_query(self.handle, 0)
    }

    fn export_fd(&self, point: u64) -> io::Result<OwnedFd> {
        let flags = if point == 0 {
            DRM_SYNCOBJ_HANDLE_TO_FD_FLAGS_EXPORT_SYNC_FILE
        } else {
            DRM_SYNCOBJ_HANDLE_TO_FD_FLAGS_EXPORT_SYNC_FILE
                | DRM_SYNCOBJ_HANDLE_TO_FD_FLAGS_TIMELINE
        };
        self.node.syncobj_handle_to_fd(self.handle, point, flags)
    }
}

impl Drop for DrmSyncobjTimeline {
    fn drop(&mut self) {
        let _ = self.node.syncobj_destroy(self.handle);
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn eventfd_timeline_monotonic_progression() {
        let tl = EventFdTimeline::create().unwrap();
        assert!(!tl.is_signaled(1).unwrap());
        tl.signal(3).unwrap();
        assert!(tl.is_signaled(1).unwrap());
        assert!(tl.is_signaled(3).unwrap());
        assert!(!tl.is_signaled(4).unwrap());
        assert_eq!(tl.query_last_signaled().unwrap(), 3);
        let _fd = tl.export_fd(3).unwrap();
    }

    #[test]
    fn kernel_drm_syncobj_timeline_if_render_node_accessible() {
        let path = Path::new("/dev/dri/renderD128");
        let Ok(node) = DrmNode::open(path) else {
            return;
        };
        let tl = DrmSyncobjTimeline::create(node).expect("syncobj_create");
        assert_eq!(tl.query_last_signaled().unwrap(), 0);
        assert!(!tl.is_signaled(1).unwrap());
        tl.signal(1).expect("timeline_signal(1)");
        assert!(tl.is_signaled(1).unwrap());
        assert_eq!(tl.query_last_signaled().unwrap(), 1);
        tl.signal(5).expect("timeline_signal(5)");
        assert!(tl.is_signaled(5).unwrap());
        assert_eq!(tl.query_last_signaled().unwrap(), 5);
        let _syncobj_fd = tl.export_syncobj_fd().expect("export syncobj fd");
    }
}
