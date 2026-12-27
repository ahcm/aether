//! Profile D: Spatial/XR `drm-lease` HMD session management, 6DoF pose prediction,
//! and compositor-coordinated reprojection timing hooks.

use std::collections::{HashMap, VecDeque};
use std::io;

use aether_kms::{DrmLease, KmsBackend};
use aether_wire::IdentityId;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PoseSample {
    pub timestamp_ns: u64,
    pub position: [f32; 3],
    /// Unit quaternion `(x, y, z, w)`.
    pub orientation: [f32; 4],
    pub linear_velocity: [f32; 3],
    /// Angular velocity in rad/s around `(x, y, z)`.
    pub angular_velocity: [f32; 3],
}

/// Bounded ring of 6DoF tracking samples with clamped motion extrapolation.
pub struct PosePredictor {
    samples: VecDeque<PoseSample>,
    max_samples: usize,
    max_extrapolation_ns: u64,
}

impl PosePredictor {
    pub fn new(max_samples: usize, max_extrapolation_ns: u64) -> Self {
        Self {
            samples: VecDeque::with_capacity(max_samples.max(1)),
            max_samples: max_samples.max(1),
            max_extrapolation_ns,
        }
    }

    pub fn push_sample(&mut self, sample: PoseSample) {
        if self.samples.len() >= self.max_samples {
            self.samples.pop_front();
        }
        self.samples.push_back(sample);
    }

    /// Predicts HMD pose at `target_photon_ns` using linear + quaternion exponential integration.
    pub fn predict_pose(&self, target_photon_ns: u64) -> Option<PoseSample> {
        let latest = *self.samples.back()?;
        let dt_ns = target_photon_ns
            .saturating_sub(latest.timestamp_ns)
            .min(self.max_extrapolation_ns);
        let dt = dt_ns as f32 * 1e-9;

        let position = [
            latest.position[0] + latest.linear_velocity[0] * dt,
            latest.position[1] + latest.linear_velocity[1] * dt,
            latest.position[2] + latest.linear_velocity[2] * dt,
        ];

        let wx = latest.angular_velocity[0];
        let wy = latest.angular_velocity[1];
        let wz = latest.angular_velocity[2];
        let speed = (wx * wx + wy * wy + wz * wz).sqrt();
        let orientation = if speed > 1e-6 && dt > 0.0 {
            let half_angle = 0.5 * speed * dt;
            let (s, c) = half_angle.sin_cos();
            let inv = s / speed;
            let dq = [wx * inv, wy * inv, wz * inv, c];
            quat_normalize(quat_mul(dq, latest.orientation))
        } else {
            quat_normalize(latest.orientation)
        };

        Some(PoseSample {
            timestamp_ns: latest.timestamp_ns + dt_ns,
            position,
            orientation,
            linear_velocity: latest.linear_velocity,
            angular_velocity: latest.angular_velocity,
        })
    }
}

fn quat_mul(a: [f32; 4], b: [f32; 4]) -> [f32; 4] {
    [
        a[3] * b[0] + a[0] * b[3] + a[1] * b[2] - a[2] * b[1],
        a[3] * b[1] - a[0] * b[2] + a[1] * b[3] + a[2] * b[0],
        a[3] * b[2] + a[0] * b[1] - a[1] * b[0] + a[2] * b[3],
        a[3] * b[3] - a[0] * b[0] - a[1] * b[1] - a[2] * b[2],
    ]
}

fn quat_normalize(q: [f32; 4]) -> [f32; 4] {
    let norm = (q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3]).sqrt();
    if norm <= 1e-7 {
        [0.0, 0.0, 0.0, 1.0]
    } else {
        [q[0] / norm, q[1] / norm, q[2] / norm, q[3] / norm]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReprojectionTiming {
    pub next_vsync_ns: u64,
    pub app_submit_deadline_ns: u64,
    pub late_latch_reproject_ns: u64,
    pub predicted_display_ns: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReprojectionAction {
    DirectPresent,
    AsyncTimewarp,
}

/// Coordinates XR HMD frame pacing, app submit deadlines, and asynchronous timewarp fallback.
pub struct ReprojectionScheduler {
    pub vsync_period_ns: u64,
    pub reprojection_margin_ns: u64,
    pub display_photon_offset_ns: u64,
}

impl ReprojectionScheduler {
    pub fn new(refresh_hz: u32, reprojection_margin_ns: u64, display_photon_offset_ns: u64) -> Self {
        let period = 1_000_000_000u64 / u64::from(refresh_hz.max(1));
        Self {
            vsync_period_ns: period,
            reprojection_margin_ns,
            display_photon_offset_ns,
        }
    }

    pub fn plan_next_frame(&self, last_vsync_ns: u64) -> ReprojectionTiming {
        let next_vsync_ns = last_vsync_ns + self.vsync_period_ns;
        let late_latch_reproject_ns = next_vsync_ns.saturating_sub(self.reprojection_margin_ns);
        let app_submit_deadline_ns = late_latch_reproject_ns.saturating_sub(self.reprojection_margin_ns);
        let predicted_display_ns = next_vsync_ns + self.display_photon_offset_ns;
        ReprojectionTiming {
            next_vsync_ns,
            app_submit_deadline_ns,
            late_latch_reproject_ns,
            predicted_display_ns,
        }
    }

    pub fn decide_action(&self, timing: ReprojectionTiming, client_ready_ns: Option<u64>) -> ReprojectionAction {
        match client_ready_ns {
            Some(ts) if ts <= timing.app_submit_deadline_ns => ReprojectionAction::DirectPresent,
            _ => ReprojectionAction::AsyncTimewarp,
        }
    }
}

pub struct XrSession {
    pub owner: IdentityId,
    pub lease: DrmLease,
}

/// Manages exclusive `drm-lease` HMD sessions across a `KmsBackend`.
pub struct XrLeaseManager {
    sessions: HashMap<u32, XrSession>,
}

impl XrLeaseManager {
    pub fn new() -> Self {
        Self {
            sessions: HashMap::new(),
        }
    }

    pub fn acquire_hmd_lease<B: KmsBackend>(
        &mut self,
        backend: &mut B,
        owner: IdentityId,
        crtc_id: u32,
        connector_id: u32,
        plane_id: u32,
    ) -> io::Result<u32> {
        let lease = backend.create_lease(&[crtc_id, connector_id, plane_id])?;
        let lessee_id = lease.lessee_id;
        self.sessions.insert(lessee_id, XrSession { owner, lease });
        Ok(lessee_id)
    }

    pub fn release_hmd_lease<B: KmsBackend>(
        &mut self,
        backend: &mut B,
        lessee_id: u32,
    ) -> io::Result<()> {
        if self.sessions.remove(&lessee_id).is_none() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "unknown XR lease session",
            ));
        }
        backend.revoke_lease(lessee_id)
    }

    pub fn active_session_count(&self) -> usize {
        self.sessions.len()
    }
}

impl Default for XrLeaseManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use std::f32::consts::FRAC_PI_2;

    use aether_kms::MockKmsBackend;

    use super::*;

    #[test]
    fn xr_lease_pose_prediction_and_reprojection_deadline() {
        let mut backend = MockKmsBackend::new(4);
        let mut mgr = XrLeaseManager::new();

        let id = mgr
            .acquire_hmd_lease(&mut backend, IdentityId(5), 30, 40, 10)
            .unwrap();
        assert_eq!(mgr.active_session_count(), 1);
        assert!(backend.is_object_leased(30));
        // Duplicate lease of same HMD display fails cleanly.
        assert!(
            mgr.acquire_hmd_lease(&mut backend, IdentityId(6), 30, 40, 10)
                .is_err()
        );
        mgr.release_hmd_lease(&mut backend, id).unwrap();
        assert!(!backend.is_object_leased(30));

        // 6DoF pose prediction: 90 deg/s yaw over 25 ms + 2 m/s X motion.
        let mut pred = PosePredictor::new(8, 50_000_000);
        pred.push_sample(PoseSample {
            timestamp_ns: 1_000_000_000,
            position: [0.0, 1.6, 0.0],
            orientation: [0.0, 0.0, 0.0, 1.0],
            linear_velocity: [2.0, 0.0, 0.0],
            angular_velocity: [0.0, FRAC_PI_2, 0.0],
        });
        let p = pred.predict_pose(1_025_000_000).unwrap();
        assert!((p.position[0] - 0.05).abs() < 1e-4);
        let q_len = (p.orientation[0].powi(2)
            + p.orientation[1].powi(2)
            + p.orientation[2].powi(2)
            + p.orientation[3].powi(2))
        .sqrt();
        assert!((q_len - 1.0).abs() < 1e-5);
        assert!(p.orientation[1] > 0.01);

        // Reprojection scheduler at 90 Hz (11.11 ms period).
        let sched = ReprojectionScheduler::new(90, 1_500_000, 3_000_000);
        let timing = sched.plan_next_frame(1_000_000_000);
        assert_eq!(
            sched.decide_action(timing, Some(timing.app_submit_deadline_ns - 100_000)),
            ReprojectionAction::DirectPresent
        );
        assert_eq!(
            sched.decide_action(timing, Some(timing.app_submit_deadline_ns + 500_000)),
            ReprojectionAction::AsyncTimewarp
        );
    }
}
