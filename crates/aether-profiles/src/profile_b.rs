//! Profile B: Virtualization & multi-hop `virtio-gpu`/`vhost-user` scene transport,
//! non-transitive Boundary Broker, rate-limited side channels, and live-migration renegotiation.

use std::collections::HashMap;

use aether_wire::{
    CapabilityId, CapabilityScope, ColorMeta, ColorSpace, ProtectionFlags, Rect, Stratum,
};

pub const VIRTIO_SCENE_MAGIC: [u8; 4] = *b"AEVG";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct VmId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HopMetadata {
    pub hop_depth: u8,
    pub max_hops: u8,
    pub remaining_budget_ns: u64,
    pub direct_passthrough_preferred: bool,
}

impl HopMetadata {
    pub fn advance(&self, hop_cost_ns: u64) -> Result<Self, BoundaryError> {
        if self.hop_depth >= self.max_hops {
            return Err(BoundaryError::HopLimitExceeded);
        }
        Ok(Self {
            hop_depth: self.hop_depth + 1,
            max_hops: self.max_hops,
            remaining_budget_ns: self.remaining_budget_ns.saturating_sub(hop_cost_ns),
            direct_passthrough_preferred: self.direct_passthrough_preferred
                || self.hop_depth >= 1,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VirtioSceneFragment {
    pub vm_id: VmId,
    pub guest_surface_id: u64,
    pub resource_id: u32,
    pub acquire_point: u64,
    pub release_point: u64,
    pub rect: Rect,
    pub color: ColorMeta,
    pub protection: ProtectionFlags,
    pub hop: HopMetadata,
}

impl VirtioSceneFragment {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(80);
        out.extend_from_slice(&VIRTIO_SCENE_MAGIC);
        out.extend_from_slice(&self.vm_id.0.to_le_bytes());
        out.extend_from_slice(&self.guest_surface_id.to_le_bytes());
        out.extend_from_slice(&self.resource_id.to_le_bytes());
        out.extend_from_slice(&self.acquire_point.to_le_bytes());
        out.extend_from_slice(&self.release_point.to_le_bytes());
        out.extend_from_slice(&self.rect.x.to_le_bytes());
        out.extend_from_slice(&self.rect.y.to_le_bytes());
        out.extend_from_slice(&self.rect.width.to_le_bytes());
        out.extend_from_slice(&self.rect.height.to_le_bytes());
        out.push(self.color.color_space as u8);
        out.extend_from_slice(&self.color.max_luminance_nits.to_le_bytes());
        out.extend_from_slice(&self.color.sdr_white_nits.to_le_bytes());
        out.push(u8::from(self.protection.capture_excluded));
        out.push(u8::from(self.protection.secure_heap));
        out.push(self.hop.hop_depth);
        out.push(self.hop.max_hops);
        out.extend_from_slice(&self.hop.remaining_budget_ns.to_le_bytes());
        out.push(u8::from(self.hop.direct_passthrough_preferred));
        out
    }

    pub fn decode(b: &[u8]) -> Result<Self, BoundaryError> {
        if b.len() != 74 || b[0..4] != VIRTIO_SCENE_MAGIC {
            return Err(BoundaryError::MalformedFragment);
        }
        let color_space = ColorSpace::from_u8(b[52]).map_err(|_| BoundaryError::MalformedFragment)?;
        let width = u32::from_le_bytes(b[44..48].try_into().unwrap());
        let height = u32::from_le_bytes(b[48..52].try_into().unwrap());
        if width == 0 || height == 0 || width > 8192 || height > 8192 {
            return Err(BoundaryError::MalformedFragment);
        }
        Ok(Self {
            vm_id: VmId(u32::from_le_bytes(b[4..8].try_into().unwrap())),
            guest_surface_id: u64::from_le_bytes(b[8..16].try_into().unwrap()),
            resource_id: u32::from_le_bytes(b[16..20].try_into().unwrap()),
            acquire_point: u64::from_le_bytes(b[20..28].try_into().unwrap()),
            release_point: u64::from_le_bytes(b[28..36].try_into().unwrap()),
            rect: Rect {
                x: i32::from_le_bytes(b[36..40].try_into().unwrap()),
                y: i32::from_le_bytes(b[40..44].try_into().unwrap()),
                width,
                height,
            },
            color: ColorMeta {
                color_space,
                max_luminance_nits: u32::from_le_bytes(b[53..57].try_into().unwrap()),
                sdr_white_nits: u32::from_le_bytes(b[57..61].try_into().unwrap()),
            },
            protection: ProtectionFlags {
                capture_excluded: b[61] != 0,
                secure_heap: b[62] != 0,
            },
            hop: HopMetadata {
                hop_depth: b[63],
                max_hops: b[64],
                remaining_budget_ns: u64::from_le_bytes(b[65..73].try_into().unwrap()),
                direct_passthrough_preferred: b[73] != 0,
            },
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SideChannel {
    Audio,
    Clipboard,
    Input,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoundaryError {
    MalformedFragment,
    HopLimitExceeded,
    UnknownVm,
    NonTransitiveDenied(&'static str),
    SideChannelRateLimited(SideChannel),
}

#[derive(Debug, Clone)]
pub struct VmBoundaryPolicy {
    pub max_host_stratum: Stratum,
    pub allow_guest_self_capture: bool,
    pub allow_host_output_capture: bool,
    pub max_clipboard_bytes_per_window: u32,
    pub max_audio_bytes_per_window: u32,
    pub max_input_events_per_window: u32,
}

impl Default for VmBoundaryPolicy {
    fn default() -> Self {
        Self {
            max_host_stratum: Stratum::Normal,
            allow_guest_self_capture: true,
            allow_host_output_capture: false,
            max_clipboard_bytes_per_window: 64 * 1024,
            max_audio_bytes_per_window: 512 * 1024,
            max_input_events_per_window: 2000,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TranslatedGrant {
    pub host_cap_id: CapabilityId,
    pub host_scope: CapabilityScope,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostDisplayProfile {
    pub hdr_supported: bool,
    pub dpi_scale_fp16: u32,
    pub vrr_supported: bool,
    pub refresh_mhz: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DriftEvent {
    HdrToSdrFallback,
    DpiScaleChanged { from_fp16: u32, to_fp16: u32 },
    VrrUnavailable,
    RefreshChanged { from_mhz: u32, to_mhz: u32 },
}

#[derive(Debug, Clone)]
pub struct VmMigrationSnapshot {
    pub vm_id: VmId,
    pub surface_bindings: Vec<(u64, u64)>,
    pub source_display: HostDisplayProfile,
}

struct VmState {
    policy: VmBoundaryPolicy,
    guest_to_host_surface: HashMap<u64, u64>,
    guest_to_host_cap: HashMap<CapabilityId, TranslatedGrant>,
    guest_indicator_active: bool,
    host_indicator_active: bool,
    clipboard_bytes_used: u32,
    audio_bytes_used: u32,
    input_events_used: u32,
}

/// VMM-level Boundary Broker enforcing non-transitive guest->host capability translation,
/// independent host/guest capture indicators, rate-limited side channels, and migration rebinding.
pub struct BoundaryBroker {
    next_host_cap: u64,
    next_host_surface: u64,
    vms: HashMap<VmId, VmState>,
}

impl BoundaryBroker {
    pub fn new() -> Self {
        Self {
            next_host_cap: 10_000,
            next_host_surface: 1_000,
            vms: HashMap::new(),
        }
    }

    pub fn register_vm(&mut self, vm_id: VmId, policy: VmBoundaryPolicy) {
        self.vms.insert(
            vm_id,
            VmState {
                policy,
                guest_to_host_surface: HashMap::new(),
                guest_to_host_cap: HashMap::new(),
                guest_indicator_active: false,
                host_indicator_active: false,
                clipboard_bytes_used: 0,
                audio_bytes_used: 0,
                input_events_used: 0,
            },
        );
    }

    pub fn bind_guest_surface(&mut self, vm_id: VmId, guest_surface_id: u64) -> Result<u64, BoundaryError> {
        let vm = self.vms.get_mut(&vm_id).ok_or(BoundaryError::UnknownVm)?;
        if let Some(&existing) = vm.guest_to_host_surface.get(&guest_surface_id) {
            return Ok(existing);
        }
        let host_sid = self.next_host_surface;
        self.next_host_surface += 1;
        vm.guest_to_host_surface.insert(guest_surface_id, host_sid);
        Ok(host_sid)
    }

    /// Translates a guest capability request into an attenuated host grant.
    /// Guest tokens never carry transitive host authority.
    pub fn translate_guest_capability(
        &mut self,
        vm_id: VmId,
        guest_cap_id: CapabilityId,
        requested: CapabilityScope,
    ) -> Result<TranslatedGrant, BoundaryError> {
        let vm = self.vms.get_mut(&vm_id).ok_or(BoundaryError::UnknownVm)?;
        let host_scope = match requested {
            CapabilityScope::CreateSurface { max_stratum } => {
                // Clamp stratum to VM policy ceiling; guests never obtain host security strata.
                if max_stratum >= Stratum::SecurePrompt {
                    return Err(BoundaryError::NonTransitiveDenied(
                        "guest cannot claim host security strata",
                    ));
                }
                let clamped = max_stratum.min(vm.policy.max_host_stratum);
                CapabilityScope::CreateSurface {
                    max_stratum: clamped,
                }
            }
            CapabilityScope::CaptureOutput => {
                if !vm.policy.allow_host_output_capture {
                    return Err(BoundaryError::NonTransitiveDenied(
                        "guest capture of host output forbidden",
                    ));
                }
                vm.guest_indicator_active = true;
                CapabilityScope::CaptureOutput
            }
            CapabilityScope::CaptureSurface { target_surface_id } => {
                if !vm.policy.allow_guest_self_capture {
                    return Err(BoundaryError::NonTransitiveDenied(
                        "guest capture disabled by host policy",
                    ));
                }
                // Guest may only capture surfaces belonging to its own VM mapping.
                let &host_sid = vm
                    .guest_to_host_surface
                    .get(&target_surface_id)
                    .ok_or(BoundaryError::NonTransitiveDenied(
                        "target surface outside guest VM trust domain",
                    ))?;
                vm.guest_indicator_active = true;
                CapabilityScope::CaptureSurface {
                    target_surface_id: host_sid,
                }
            }
            CapabilityScope::LayoutControl
            | CapabilityScope::ReadSemantics
            | CapabilityScope::RegisterHotkey { .. }
            | CapabilityScope::InjectInput { .. }
            | CapabilityScope::ClipboardRead
            | CapabilityScope::ClipboardWrite => {
                return Err(BoundaryError::NonTransitiveDenied(
                    "host session control scope is non-transitive across VM boundary",
                ));
            }
        };

        let host_cap_id = CapabilityId(self.next_host_cap);
        self.next_host_cap += 1;
        let grant = TranslatedGrant {
            host_cap_id,
            host_scope,
        };
        vm.guest_to_host_cap.insert(guest_cap_id, grant);
        Ok(grant)
    }

    pub fn set_host_capture_indicator(&mut self, vm_id: VmId, active: bool) -> Result<(), BoundaryError> {
        let vm = self.vms.get_mut(&vm_id).ok_or(BoundaryError::UnknownVm)?;
        vm.host_indicator_active = active;
        Ok(())
    }

    /// Returns `(host_indicator, guest_indicator)` so both domains display tamper-evident badges independently.
    pub fn indicators(&self, vm_id: VmId) -> Result<(bool, bool), BoundaryError> {
        let vm = self.vms.get(&vm_id).ok_or(BoundaryError::UnknownVm)?;
        Ok((vm.host_indicator_active, vm.guest_indicator_active))
    }

    pub fn revoke_guest_capability(&mut self, vm_id: VmId, guest_cap_id: CapabilityId) -> Result<Option<CapabilityId>, BoundaryError> {
        let vm = self.vms.get_mut(&vm_id).ok_or(BoundaryError::UnknownVm)?;
        let removed = vm.guest_to_host_cap.remove(&guest_cap_id);
        vm.guest_indicator_active = vm
            .guest_to_host_cap
            .values()
            .any(|g| g.host_scope.requires_capture_indicator());
        Ok(removed.map(|g| g.host_cap_id))
    }

    /// Enforces isolated per-channel side-channel rate budgets.
    pub fn admit_side_channel(
        &mut self,
        vm_id: VmId,
        channel: SideChannel,
        amount: u32,
    ) -> Result<(), BoundaryError> {
        let vm = self.vms.get_mut(&vm_id).ok_or(BoundaryError::UnknownVm)?;
        match channel {
            SideChannel::Clipboard => {
                if vm.clipboard_bytes_used.saturating_add(amount) > vm.policy.max_clipboard_bytes_per_window {
                    return Err(BoundaryError::SideChannelRateLimited(channel));
                }
                vm.clipboard_bytes_used += amount;
            }
            SideChannel::Audio => {
                if vm.audio_bytes_used.saturating_add(amount) > vm.policy.max_audio_bytes_per_window {
                    return Err(BoundaryError::SideChannelRateLimited(channel));
                }
                vm.audio_bytes_used += amount;
            }
            SideChannel::Input => {
                if vm.input_events_used.saturating_add(amount) > vm.policy.max_input_events_per_window {
                    return Err(BoundaryError::SideChannelRateLimited(channel));
                }
                vm.input_events_used += amount;
            }
        }
        Ok(())
    }

    pub fn reset_side_channel_windows(&mut self, vm_id: VmId) {
        if let Some(vm) = self.vms.get_mut(&vm_id) {
            vm.clipboard_bytes_used = 0;
            vm.audio_bytes_used = 0;
            vm.input_events_used = 0;
        }
    }

    pub fn snapshot_vm(
        &self,
        vm_id: VmId,
        source_display: HostDisplayProfile,
    ) -> Result<VmMigrationSnapshot, BoundaryError> {
        let vm = self.vms.get(&vm_id).ok_or(BoundaryError::UnknownVm)?;
        let mut bindings: Vec<(u64, u64)> = vm
            .guest_to_host_surface
            .iter()
            .map(|(&g, &h)| (g, h))
            .collect();
        bindings.sort_unstable();
        Ok(VmMigrationSnapshot {
            vm_id,
            surface_bindings: bindings,
            source_display,
        })
    }

    /// Rebinds guest surfaces onto fresh host IDs after live migration and reports hardware drift.
    pub fn resume_and_renegotiate(
        &mut self,
        snapshot: &VmMigrationSnapshot,
        new_display: HostDisplayProfile,
    ) -> Result<(Vec<(u64, u64)>, Vec<DriftEvent>), BoundaryError> {
        let vm = self
            .vms
            .get_mut(&snapshot.vm_id)
            .ok_or(BoundaryError::UnknownVm)?;
        vm.guest_to_host_surface.clear();
        let mut rebound = Vec::with_capacity(snapshot.surface_bindings.len());
        for &(guest_sid, _) in &snapshot.surface_bindings {
            let fresh_host_sid = self.next_host_surface;
            self.next_host_surface += 1;
            vm.guest_to_host_surface.insert(guest_sid, fresh_host_sid);
            rebound.push((guest_sid, fresh_host_sid));
        }

        let mut drift = Vec::new();
        if snapshot.source_display.hdr_supported && !new_display.hdr_supported {
            drift.push(DriftEvent::HdrToSdrFallback);
        }
        if snapshot.source_display.dpi_scale_fp16 != new_display.dpi_scale_fp16 {
            drift.push(DriftEvent::DpiScaleChanged {
                from_fp16: snapshot.source_display.dpi_scale_fp16,
                to_fp16: new_display.dpi_scale_fp16,
            });
        }
        if snapshot.source_display.vrr_supported && !new_display.vrr_supported {
            drift.push(DriftEvent::VrrUnavailable);
        }
        if snapshot.source_display.refresh_mhz != new_display.refresh_mhz {
            drift.push(DriftEvent::RefreshChanged {
                from_mhz: snapshot.source_display.refresh_mhz,
                to_mhz: new_display.refresh_mhz,
            });
        }
        Ok((rebound, drift))
    }
}

impl Default for BoundaryBroker {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_transitive_translation_hop_metadata_and_live_migration_drift() {
        let mut bb = BoundaryBroker::new();
        let vm = VmId(7);
        bb.register_vm(vm, VmBoundaryPolicy::default());
        let host_sid = bb.bind_guest_surface(vm, 10).unwrap();

        // Guest cannot capture host output, claim SecurePrompt, or capture foreign surfaces.
        assert!(matches!(
            bb.translate_guest_capability(vm, CapabilityId(1), CapabilityScope::CaptureOutput),
            Err(BoundaryError::NonTransitiveDenied(_))
        ));
        assert!(matches!(
            bb.translate_guest_capability(
                vm,
                CapabilityId(2),
                CapabilityScope::CreateSurface {
                    max_stratum: Stratum::SecurePrompt
                }
            ),
            Err(BoundaryError::NonTransitiveDenied(_))
        ));
        assert!(matches!(
            bb.translate_guest_capability(
                vm,
                CapabilityId(3),
                CapabilityScope::CaptureSurface {
                    target_surface_id: 999
                }
            ),
            Err(BoundaryError::NonTransitiveDenied(_))
        ));

        // Guest self-capture translates strictly to its own mapped host surface and tracks indicators separately.
        let grant = bb
            .translate_guest_capability(
                vm,
                CapabilityId(4),
                CapabilityScope::CaptureSurface {
                    target_surface_id: 10,
                },
            )
            .unwrap();
        assert_eq!(
            grant.host_scope,
            CapabilityScope::CaptureSurface {
                target_surface_id: host_sid
            }
        );
        assert_eq!(bb.indicators(vm).unwrap(), (false, true));
        bb.set_host_capture_indicator(vm, true).unwrap();
        assert_eq!(bb.indicators(vm).unwrap(), (true, true));
        bb.revoke_guest_capability(vm, CapabilityId(4)).unwrap();
        assert_eq!(bb.indicators(vm).unwrap(), (true, false));

        // Side-channel isolation: exhausting clipboard does not block input.
        bb.admit_side_channel(vm, SideChannel::Clipboard, 64 * 1024)
            .unwrap();
        assert_eq!(
            bb.admit_side_channel(vm, SideChannel::Clipboard, 1),
            Err(BoundaryError::SideChannelRateLimited(SideChannel::Clipboard))
        );
        bb.admit_side_channel(vm, SideChannel::Input, 10).unwrap();

        // Virtio scene fragment roundtrip + hop depth limit.
        let frag = VirtioSceneFragment {
            vm_id: vm,
            guest_surface_id: 10,
            resource_id: 42,
            acquire_point: 3,
            release_point: 4,
            rect: Rect {
                x: 0,
                y: 0,
                width: 1280,
                height: 720,
            },
            color: ColorMeta::default(),
            protection: ProtectionFlags::default(),
            hop: HopMetadata {
                hop_depth: 0,
                max_hops: 2,
                remaining_budget_ns: 16_000_000,
                direct_passthrough_preferred: false,
            },
        };
        let decoded = VirtioSceneFragment::decode(&frag.encode()).unwrap();
        assert_eq!(decoded, frag);
        let h1 = frag.hop.advance(2_000_000).unwrap();
        let h2 = h1.advance(2_000_000).unwrap();
        assert!(h2.direct_passthrough_preferred);
        assert_eq!(h2.advance(1), Err(BoundaryError::HopLimitExceeded));

        // Live migration rebinding + HDR->SDR & DPI drift negotiation.
        let src_disp = HostDisplayProfile {
            hdr_supported: true,
            dpi_scale_fp16: 131_072,
            vrr_supported: true,
            refresh_mhz: 120_000,
        };
        let snap = bb.snapshot_vm(vm, src_disp).unwrap();
        let dst_disp = HostDisplayProfile {
            hdr_supported: false,
            dpi_scale_fp16: 65_536,
            vrr_supported: false,
            refresh_mhz: 60_000,
        };
        let (rebound, drift) = bb.resume_and_renegotiate(&snap, dst_disp).unwrap();
        assert_eq!(rebound.len(), 1);
        assert_ne!(rebound[0].1, host_sid);
        assert!(drift.contains(&DriftEvent::HdrToSdrFallback));
        assert!(drift.contains(&DriftEvent::VrrUnavailable));
    }
}
