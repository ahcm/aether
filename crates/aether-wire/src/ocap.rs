//! Object-capability handles, grant records, and per-client DoS quotas.

use std::collections::HashMap;

use crate::protocol::Stratum;

/// Broker-assigned peer identity (root process or attenuated child identity).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct IdentityId(pub u64);

/// Broker-assigned global capability grant identifier (internal control plane).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CapabilityId(pub u64);

/// Connection-local opaque object handle. Handle(0) is reserved as invalid.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Handle(pub u32);

/// 128-bit single-use activation or session authentication token.
pub type Token = [u8; 16];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapabilityScope {
    /// Permits surface creation up to `max_stratum` inclusive.
    CreateSurface { max_stratum: Stratum },
    /// Permits capturing frames of one specific surface.
    CaptureSurface { target_surface_id: u64 },
    /// Permits capturing the composited output framebuffer (respecting protection redaction).
    CaptureOutput,
    /// Permits declarative layout mutations and dry-run validation.
    LayoutControl,
    /// Permits reading the protocol-native accessibility semantic tree.
    ReadSemantics,
    /// Permits receiving one exact global hotkey combination (no session-wide sniffing).
    RegisterHotkey { keycode: u32, modifiers: u16 },
    /// Permits synthetic input injection into one specific surface.
    InjectInput { target_surface_id: u64 },
    /// Permits reading brokered clipboard contents (blocked during SecurePrompt/SessionLock).
    ClipboardRead,
    /// Permits writing brokered clipboard contents (blocked during SecurePrompt/SessionLock).
    ClipboardWrite,
}

impl CapabilityScope {
    /// Returns true if this scope triggers a mandatory Indicator-stratum badge.
    pub fn requires_capture_indicator(&self) -> bool {
        matches!(
            self,
            CapabilityScope::CaptureSurface { .. }
                | CapabilityScope::CaptureOutput
                | CapabilityScope::InjectInput { .. }
        )
    }

    /// Returns true if `requested` is equal to or narrower than `self`.
    pub fn permits(&self, requested: &CapabilityScope) -> bool {
        match (self, requested) {
            (
                CapabilityScope::CreateSurface { max_stratum: max },
                CapabilityScope::CreateSurface { max_stratum: req },
            ) => *req <= *max,
            (a, b) => a == b,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilityGrant {
    pub cap_id: CapabilityId,
    pub identity: IdentityId,
    pub scope: CapabilityScope,
    /// 0 means non-expiring; otherwise expires when compositor frame_seq >= expires_at_frame.
    pub expires_at_frame: u64,
    pub activation_token: Token,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClientQuotas {
    pub max_handles: u32,
    pub max_surfaces: u32,
    pub max_pending_commits: u32,
    pub max_semantic_nodes: u32,
}

impl Default for ClientQuotas {
    fn default() -> Self {
        Self {
            max_handles: 256,
            max_surfaces: 64,
            max_pending_commits: 16,
            max_semantic_nodes: 128,
        }
    }
}

/// Per-connection object-capability handle table with hard entry quota.
///
/// Invariant: handle IDs are strictly monotonic non-zero u32 values within a connection;
/// freed IDs are never reused, preventing stale-handle aliasing after revocation.
#[derive(Debug)]
pub struct HandleTable<T> {
    next_id: u32,
    max_entries: u32,
    entries: HashMap<Handle, T>,
}

impl<T> HandleTable<T> {
    pub fn new(max_entries: u32) -> Self {
        Self {
            next_id: 1,
            max_entries,
            entries: HashMap::new(),
        }
    }

    pub fn insert(&mut self, value: T) -> Result<Handle, ()> {
        if self.entries.len() >= self.max_entries as usize || self.next_id == u32::MAX {
            return Err(());
        }
        let h = Handle(self.next_id);
        self.next_id += 1;
        self.entries.insert(h, value);
        Ok(h)
    }

    pub fn get(&self, handle: Handle) -> Option<&T> {
        self.entries.get(&handle)
    }

    pub fn get_mut(&mut self, handle: Handle) -> Option<&mut T> {
        self.entries.get_mut(&handle)
    }

    pub fn remove(&mut self, handle: Handle) -> Option<T> {
        self.entries.remove(&handle)
    }

    pub fn retain<F: FnMut(&Handle, &mut T) -> bool>(&mut self, f: F) {
        self.entries.retain(f);
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handle_table_enforces_quota_and_no_reuse() {
        let mut table = HandleTable::new(2);
        let h1 = table.insert("a").unwrap();
        let h2 = table.insert("b").unwrap();
        assert!(table.insert("c").is_err());
        assert_eq!(table.remove(h1), Some("a"));
        let h3 = table.insert("c").unwrap();
        assert_ne!(h1, h3);
        assert_ne!(h2, h3);
        assert_eq!(table.get(h1), None);
    }
}
