//! Profile C: Protected DMA-BUF heap routing and SEV/TDX attested bounce-buffer envelope.

use aether_kms::{DmaBufDesc, DmaBufHeap, FormatModifierPair, KmsOutput};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TeeKind {
    AmdSevSnp,
    IntelTdx,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttestationQuote {
    pub tee: TeeKind,
    pub measurement: [u8; 32],
    pub nonce: [u8; 16],
    pub auth_tag: [u8; 32],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileCError {
    AttestationFailed,
    NonceMismatch,
    TamperedEnvelope,
    ReplayDetected,
    UnattestedChannel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtectedRoute {
    HardwareProtectedPlane { plane_id: u32 },
    /// No protected hardware plane available; compositor MUST blackout (CPU readback forbidden).
    BlackoutRequired,
    /// Non-protected buffer eligible for normal GPU/plane composition.
    StandardComposition,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapturePolicyDecision {
    Allow,
    EnforceBlackout,
}

/// Enforces zero-CPU-readback routing for `DmaBufHeap::ProtectedSecure` buffers.
pub struct ProtectedPlaneRouter;

impl ProtectedPlaneRouter {
    pub fn route(desc: &DmaBufDesc, output: &KmsOutput) -> ProtectedRoute {
        if desc.heap != DmaBufHeap::ProtectedSecure {
            return ProtectedRoute::StandardComposition;
        }
        let pair = FormatModifierPair {
            fourcc: desc.fourcc,
            modifier: desc.modifier,
        };
        for plane in &output.planes {
            if plane.supports_protected && plane.supported_formats.contains(&pair) {
                return ProtectedRoute::HardwareProtectedPlane {
                    plane_id: plane.plane_id,
                };
            }
        }
        ProtectedRoute::BlackoutRequired
    }

    pub fn capture_decision(desc: &DmaBufDesc, attested_protected_sink: bool) -> CapturePolicyDecision {
        if desc.heap == DmaBufHeap::ProtectedSecure && !attested_protected_sink {
            CapturePolicyDecision::EnforceBlackout
        } else {
            CapturePolicyDecision::Allow
        }
    }
}

pub trait AttestationVerifier {
    fn verify(
        &self,
        quote: &AttestationQuote,
        expected_nonce: &[u8; 16],
    ) -> Result<(), ProfileCError>;
}

/// Deterministic keyed quote verifier for attested SEV-SNP / TDX measurements.
pub struct KeyedQuoteVerifier {
    expected_tee: TeeKind,
    expected_measurement: [u8; 32],
    attestation_key: [u8; 32],
}

impl KeyedQuoteVerifier {
    pub fn new(
        expected_tee: TeeKind,
        expected_measurement: [u8; 32],
        attestation_key: [u8; 32],
    ) -> Self {
        Self {
            expected_tee,
            expected_measurement,
            attestation_key,
        }
    }

    pub fn sign_quote(
        tee: TeeKind,
        measurement: [u8; 32],
        nonce: [u8; 16],
        attestation_key: &[u8; 32],
    ) -> AttestationQuote {
        let auth_tag = compute_mac_256(attestation_key, tee as u8, &measurement, &nonce, &[]);
        AttestationQuote {
            tee,
            measurement,
            nonce,
            auth_tag,
        }
    }
}

impl AttestationVerifier for KeyedQuoteVerifier {
    fn verify(
        &self,
        quote: &AttestationQuote,
        expected_nonce: &[u8; 16],
    ) -> Result<(), ProfileCError> {
        if quote.tee != self.expected_tee {
            return Err(ProfileCError::AttestationFailed);
        }
        if !ct_eq(&quote.nonce, expected_nonce) {
            return Err(ProfileCError::NonceMismatch);
        }
        if !ct_eq(&quote.measurement, &self.expected_measurement) {
            return Err(ProfileCError::AttestationFailed);
        }
        let expected_tag = compute_mac_256(
            &self.attestation_key,
            quote.tee as u8,
            &quote.measurement,
            &quote.nonce,
            &[],
        );
        if !ct_eq(&quote.auth_tag, &expected_tag) {
            return Err(ProfileCError::AttestationFailed);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BounceEnvelope {
    pub frame_seq: u64,
    pub ciphertext: Vec<u8>,
    pub mac_tag: [u8; 32],
}

/// Attested encrypted bounce-buffer transport for SEV-SNP / TDX confidential display frames.
///
/// Invariant: `open()` rejects unattested sessions, out-of-order/replayed `frame_seq`,
/// and any ciphertext/header tampering before exposing decrypted pixels.
pub struct ConfidentialBounceChannel {
    session_key: [u8; 32],
    attested: bool,
    last_rx_seq: u64,
    next_tx_seq: u64,
}

impl ConfidentialBounceChannel {
    pub fn new(session_key: [u8; 32]) -> Self {
        Self {
            session_key,
            attested: false,
            last_rx_seq: 0,
            next_tx_seq: 1,
        }
    }

    pub fn attest<V: AttestationVerifier>(
        &mut self,
        verifier: &V,
        quote: &AttestationQuote,
        expected_nonce: &[u8; 16],
    ) -> Result<(), ProfileCError> {
        verifier.verify(quote, expected_nonce)?;
        self.attested = true;
        Ok(())
    }

    pub fn is_attested(&self) -> bool {
        self.attested
    }

    pub fn seal(&mut self, plaintext: &[u8]) -> Result<BounceEnvelope, ProfileCError> {
        if !self.attested {
            return Err(ProfileCError::UnattestedChannel);
        }
        let seq = self.next_tx_seq;
        self.next_tx_seq += 1;
        let mut ciphertext = plaintext.to_vec();
        apply_keystream(&self.session_key, seq, &mut ciphertext);
        let mac_tag = compute_frame_mac(&self.session_key, seq, &ciphertext);
        Ok(BounceEnvelope {
            frame_seq: seq,
            ciphertext,
            mac_tag,
        })
    }

    pub fn open(&mut self, env: &BounceEnvelope) -> Result<Vec<u8>, ProfileCError> {
        if !self.attested {
            return Err(ProfileCError::UnattestedChannel);
        }
        if env.frame_seq <= self.last_rx_seq {
            return Err(ProfileCError::ReplayDetected);
        }
        let expected = compute_frame_mac(&self.session_key, env.frame_seq, &env.ciphertext);
        if !ct_eq(&env.mac_tag, &expected) {
            return Err(ProfileCError::TamperedEnvelope);
        }
        let mut plaintext = env.ciphertext.clone();
        apply_keystream(&self.session_key, env.frame_seq, &mut plaintext);
        self.last_rx_seq = env.frame_seq;
        Ok(plaintext)
    }
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

// 20-round ARX quarter-round stream generator (protocol envelope primitive; swappable with HW AES-GCM).
#[inline]
fn quarter_round(s: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
    s[a] = s[a].wrapping_add(s[b]);
    s[d] ^= s[a];
    s[d] = s[d].rotate_left(16);
    s[c] = s[c].wrapping_add(s[d]);
    s[b] ^= s[c];
    s[b] = s[b].rotate_left(12);
    s[a] = s[a].wrapping_add(s[b]);
    s[d] ^= s[a];
    s[d] = s[d].rotate_left(8);
    s[c] = s[c].wrapping_add(s[d]);
    s[b] ^= s[c];
    s[b] = s[b].rotate_left(7);
}

fn arx_block(key: &[u8; 32], seq: u64, counter: u64) -> [u8; 64] {
    let mut init = [0u32; 16];
    init[0] = 0x6170_7865;
    init[1] = 0x3320_646e;
    init[2] = 0x7962_2d32;
    init[3] = 0x6b20_6574;
    for i in 0..8 {
        init[4 + i] = u32::from_le_bytes(key[i * 4..i * 4 + 4].try_into().unwrap());
    }
    init[12] = counter as u32;
    init[13] = (counter >> 32) as u32;
    init[14] = seq as u32;
    init[15] = (seq >> 32) as u32;

    let mut x = init;
    for _ in 0..10 {
        quarter_round(&mut x, 0, 4, 8, 12);
        quarter_round(&mut x, 1, 5, 9, 13);
        quarter_round(&mut x, 2, 6, 10, 14);
        quarter_round(&mut x, 3, 7, 11, 15);
        quarter_round(&mut x, 0, 5, 10, 15);
        quarter_round(&mut x, 1, 6, 11, 12);
        quarter_round(&mut x, 2, 7, 8, 13);
        quarter_round(&mut x, 3, 4, 9, 14);
    }
    let mut out = [0u8; 64];
    for i in 0..16 {
        let w = x[i].wrapping_add(init[i]);
        out[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
    }
    out
}

fn apply_keystream(key: &[u8; 32], seq: u64, buf: &mut [u8]) {
    for (block_idx, chunk) in buf.chunks_mut(64).enumerate() {
        let ks = arx_block(key, seq, block_idx as u64);
        for (b, &k) in chunk.iter_mut().zip(ks.iter()) {
            *b ^= k;
        }
    }
}

fn compute_mac_256(
    key: &[u8; 32],
    domain: u8,
    a: &[u8],
    b: &[u8],
    c: &[u8],
) -> [u8; 32] {
    let mut acc = [0x9E37_79B9_7F4A_7C15u64; 4];
    for i in 0..4 {
        acc[i] ^= u64::from_le_bytes(key[i * 8..i * 8 + 8].try_into().unwrap());
    }
    acc[0] = acc[0].wrapping_add(u64::from(domain)).rotate_left(13);
    for slice in [a, b, c] {
        acc[1] ^= slice.len() as u64;
        for chunk in slice.chunks(8) {
            let mut w = 0u64;
            for (i, &byte) in chunk.iter().enumerate() {
                w |= u64::from(byte) << (i * 8);
            }
            acc[0] = acc[0].wrapping_add(w).rotate_left(17) ^ acc[3];
            acc[1] = acc[1].wrapping_add(acc[0]).rotate_left(29);
            acc[2] = acc[2].wrapping_add(acc[1] ^ w).rotate_left(41);
            acc[3] = acc[3].wrapping_add(acc[2]).rotate_left(53);
        }
    }
    let mut out = [0u8; 32];
    for i in 0..4 {
        out[i * 8..i * 8 + 8].copy_from_slice(&acc[i].to_le_bytes());
    }
    out
}

fn compute_frame_mac(key: &[u8; 32], seq: u64, ciphertext: &[u8]) -> [u8; 32] {
    compute_mac_256(key, 0xCC, &seq.to_le_bytes(), ciphertext, &[])
}

#[cfg(test)]
mod tests {
    use aether_kms::{DmaBufPlane, KmsPlane, PlaneType, fourcc, modifier};
    use aether_wire::IdentityId;

    use super::*;

    #[test]
    fn protected_heap_routing_and_attested_bounce_envelope() {
        let fmt = FormatModifierPair {
            fourcc: fourcc::XRGB8888,
            modifier: modifier::LINEAR,
        };
        let output_with_prot = KmsOutput {
            crtc_id: 1,
            connector_id: 2,
            width: 1920,
            height: 1080,
            refresh_mhz: 60_000,
            vrr_capable: false,
            planes: vec![
                KmsPlane {
                    plane_id: 10,
                    kind: PlaneType::Primary,
                    supported_formats: vec![fmt],
                    supports_protected: false,
                    supports_scaling: false,
                },
                KmsPlane {
                    plane_id: 11,
                    kind: PlaneType::Overlay,
                    supported_formats: vec![fmt],
                    supports_protected: true,
                    supports_scaling: true,
                },
            ],
        };
        let mut output_no_prot = output_with_prot.clone();
        output_no_prot.planes.pop();

        let prot_buf = DmaBufDesc {
            fourcc: fourcc::XRGB8888,
            modifier: modifier::LINEAR,
            width: 1920,
            height: 1080,
            planes: vec![DmaBufPlane {
                offset: 0,
                stride: 1920 * 4,
                size_bytes: 1920 * 1080 * 4,
            }],
            heap: DmaBufHeap::ProtectedSecure,
            provenance_identity: IdentityId(1),
        };

        assert_eq!(
            ProtectedPlaneRouter::route(&prot_buf, &output_with_prot),
            ProtectedRoute::HardwareProtectedPlane { plane_id: 11 }
        );
        assert_eq!(
            ProtectedPlaneRouter::route(&prot_buf, &output_no_prot),
            ProtectedRoute::BlackoutRequired
        );
        assert_eq!(
            ProtectedPlaneRouter::capture_decision(&prot_buf, false),
            CapturePolicyDecision::EnforceBlackout
        );

        // Attested SEV-SNP bounce buffer flow.
        let meas = [0x42u8; 32];
        let att_key = [0x77u8; 32];
        let sess_key = [0x99u8; 32];
        let nonce = [0x11u8; 16];
        let verifier = KeyedQuoteVerifier::new(TeeKind::AmdSevSnp, meas, att_key);
        let quote = KeyedQuoteVerifier::sign_quote(TeeKind::AmdSevSnp, meas, nonce, &att_key);

        let mut tx = ConfidentialBounceChannel::new(sess_key);
        let mut rx = ConfidentialBounceChannel::new(sess_key);
        assert_eq!(tx.seal(b"secret"), Err(ProfileCError::UnattestedChannel));

        tx.attest(&verifier, &quote, &nonce).unwrap();
        rx.attest(&verifier, &quote, &nonce).unwrap();

        let env = tx.seal(b"protected-frame-pixels").unwrap();
        assert_ne!(env.ciphertext.as_slice(), b"protected-frame-pixels");
        let plain = rx.open(&env).unwrap();
        assert_eq!(plain.as_slice(), b"protected-frame-pixels");

        // Replay rejected; tampering rejected.
        assert_eq!(rx.open(&env), Err(ProfileCError::ReplayDetected));
        let mut tampered = tx.seal(b"frame-2").unwrap();
        tampered.ciphertext[0] ^= 0xFF;
        assert_eq!(rx.open(&tampered), Err(ProfileCError::TamperedEnvelope));
    }
}
