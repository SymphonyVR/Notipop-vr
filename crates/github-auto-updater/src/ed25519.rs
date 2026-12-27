//! Strict pure-Rust RFC 8032 Ed25519 signature verifier (zero `unsafe`, zero dependencies).
//!
//! Defends against compromised release hosting / tampered `SHA256SUMS.txt` by verifying a
//! detached 64-byte Ed25519 signature against an offline maintainer public key pinned in
//! the application binary.
//!
//! Strict checks enforced (matching RFC 8032 §5.1.7):
//! - Rejects non-canonical scalar `S >= L` (eliminates signature malleability).
//! - Rejects non-canonical point encodings `y >= p` for both `A` and `R`.
//! - Rejects invalid curve points and checks exact byte equality `encode([S]B - [h]A) == R`.

use crate::sha512::Sha512;

/// Prime field element mod $p = 2^{255} - 19$ in 5 radix-$2^{51}$ limbs.
#[derive(Clone, Copy)]
struct Fe([u64; 5]);

const MASK51: u64 = (1u64 << 51) - 1;

/// Group order $L = 2^{252} + 27742317777372353535851937790883648493$ (little-endian bytes).
const L_BYTES: [u8; 32] = [
    0xed, 0xd3, 0xf5, 0x5c, 0x1a, 0x63, 0x12, 0x58,
    0xd6, 0x9c, 0xf7, 0xa2, 0xde, 0xf9, 0xde, 0x14,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10,
];

/// Group order $L$ as 4 little-endian `u64` limbs.
const L_U64: [u64; 4] = [
    0x5812_631a_5cf5_d3ed,
    0x14de_f9de_a2f7_9cd6,
    0x0000_0000_0000_0000,
    0x1000_0000_0000_0000,
];

/// $d = -121665 / 121666 \pmod p$.
const EDWARDS_D: Fe = Fe([
    0x0003_4dca_1359_78a3,
    0x0001_a828_3b15_6ebd,
    0x0005_e7a2_6001_c029,
    0x0007_39c6_63a0_3cbb,
    0x0005_2036_cee2_b6ff,
]);

/// $2d \pmod p$.
const EDWARDS_D2: Fe = Fe([
    0x0006_9b94_26b2_f159,
    0x0003_5050_762a_dd7a,
    0x0003_cf44_c003_8052,
    0x0006_738c_c740_7977,
    0x0002_406d_9dc5_6dff,
]);

/// $\sqrt{-1} = 2^{(p-1)/4} \pmod p$.
const SQRT_M1: Fe = Fe([
    0x0006_1b27_4a0e_a0b0,
    0x0000_d5a5_fc8f_189d,
    0x0007_ef5e_9cbd_0c60,
    0x0007_8595_a680_4c9e,
    0x0002_b832_4804_fc1d,
]);

impl Fe {
    const ZERO: Self = Self([0; 5]);
    const ONE: Self = Self([1, 0, 0, 0, 0]);

    #[inline]
    fn add(self, o: Self) -> Self {
        Self([
            self.0[0] + o.0[0],
            self.0[1] + o.0[1],
            self.0[2] + o.0[2],
            self.0[3] + o.0[3],
            self.0[4] + o.0[4],
        ])
    }

    #[inline]
    fn sub(self, o: Self) -> Self {
        // Add $4p$ before subtracting (handles unreduced inputs up to $2p$) and carry-reduce
        // back into `[0, 2^51)` per limb so chained `add`/`sub`/`neg` can never underflow.
        let p0 = 0x001f_ffff_ffff_ffb4_u64;
        let p1 = 0x001f_ffff_ffff_fffc_u64;
        let mut h = [
            (self.0[0] + p0) - o.0[0],
            (self.0[1] + p1) - o.0[1],
            (self.0[2] + p1) - o.0[2],
            (self.0[3] + p1) - o.0[3],
            (self.0[4] + p1) - o.0[4],
        ];
        for i in 0..4 {
            let c = h[i] >> 51;
            h[i] &= MASK51;
            h[i + 1] += c;
        }
        let c = h[4] >> 51;
        h[4] &= MASK51;
        h[0] += c * 19;
        Self(h)
    }

    #[inline]
    fn neg(self) -> Self {
        Self::ZERO.sub(self)
    }

    fn mul(self, o: Self) -> Self {
        let (a0, a1, a2, a3, a4) = (
            u128::from(self.0[0]),
            u128::from(self.0[1]),
            u128::from(self.0[2]),
            u128::from(self.0[3]),
            u128::from(self.0[4]),
        );
        let (b0, b1, b2, b3, b4) = (
            u128::from(o.0[0]),
            u128::from(o.0[1]),
            u128::from(o.0[2]),
            u128::from(o.0[3]),
            u128::from(o.0[4]),
        );
        let b1_19 = b1 * 19;
        let b2_19 = b2 * 19;
        let b3_19 = b3 * 19;
        let b4_19 = b4 * 19;

        let mut c0 = a0 * b0 + a1 * b4_19 + a2 * b3_19 + a3 * b2_19 + a4 * b1_19;
        let mut c1 = a0 * b1 + a1 * b0 + a2 * b4_19 + a3 * b3_19 + a4 * b2_19;
        let mut c2 = a0 * b2 + a1 * b1 + a2 * b0 + a3 * b4_19 + a4 * b3_19;
        let mut c3 = a0 * b3 + a1 * b2 + a2 * b1 + a3 * b0 + a4 * b4_19;
        let mut c4 = a0 * b4 + a1 * b3 + a2 * b2 + a3 * b1 + a4 * b0;

        let mask = u128::from(MASK51);
        c1 += c0 >> 51;
        c0 &= mask;
        c2 += c1 >> 51;
        c1 &= mask;
        c3 += c2 >> 51;
        c2 &= mask;
        c4 += c3 >> 51;
        c3 &= mask;
        c0 += (c4 >> 51) * 19;
        c4 &= mask;
        c1 += c0 >> 51;
        c0 &= mask;

        Self([c0 as u64, c1 as u64, c2 as u64, c3 as u64, c4 as u64])
    }

    #[inline]
    fn square(self) -> Self {
        self.mul(self)
    }

    /// Compute $self^{2^n}$.
    fn pow2k(mut self, n: u32) -> Self {
        for _ in 0..n {
            self = self.square();
        }
        self
    }

    /// Compute $self^{(p-5)/8} = self^{2^{252}-3}$ (used for inverse square root in point decoding).
    fn pow_p58(self) -> Self {
        let b2 = self.square().mul(self);
        let b4 = b2.pow2k(2).mul(b2);
        let b5 = b4.square().mul(self);
        let b10 = b5.pow2k(5).mul(b5);
        let b20 = b10.pow2k(10).mul(b10);
        let b40 = b20.pow2k(20).mul(b20);
        let b50 = b40.pow2k(10).mul(b10);
        let b100 = b50.pow2k(50).mul(b50);
        let b200 = b100.pow2k(100).mul(b100);
        let b250 = b200.pow2k(50).mul(b50);
        b250.pow2k(2).mul(self)
    }

    /// Multiplicative inverse mod $p$: $self^{p-2} = self^{2^{255}-21}$.
    fn invert(self) -> Self {
        let t2 = self.square();
        let b2 = t2.mul(self); // 2^2 - 1 = 3
        let b3 = b2.square().mul(self); // 2^3 - 1 = 7
        let b6 = b3.pow2k(3).mul(b3);
        let b12 = b6.pow2k(6).mul(b6);
        let b24 = b12.pow2k(12).mul(b12);
        let b25 = b24.square().mul(self);
        let b50 = b25.pow2k(25).mul(b25);
        let b100 = b50.pow2k(50).mul(b50);
        let b200 = b100.pow2k(100).mul(b100);
        let b250 = b200.pow2k(50).mul(b50);
        let e11 = b2.mul(t2).square().mul(self); // (3 + 2)*2 + 1 = 11
        b250.pow2k(5).mul(e11) // 32*(2^250 - 1) + 11 = 2^255 - 21 = p - 2
    }

    /// Canonical little-endian 32-byte encoding (guaranteed in `[0, p)`).
    fn to_bytes(self) -> [u8; 32] {
        let mut h = self.0;
        // Carry propagate to < 2^51 per limb with small overflow in h[0].
        let mut c = h[4] >> 51;
        h[4] &= MASK51;
        h[0] += c * 19;
        for i in 0..4 {
            c = h[i] >> 51;
            h[i] &= MASK51;
            h[i + 1] += c;
        }
        c = h[4] >> 51;
        h[4] &= MASK51;
        h[0] += c * 19;

        // Compute q = (h + 19) >> 255 in constant time (1 iff h >= 2^255 - 19).
        let mut q = (h[0] + 19) >> 51;
        q = (h[1] + q) >> 51;
        q = (h[2] + q) >> 51;
        q = (h[3] + q) >> 51;
        q = (h[4] + q) >> 51;

        h[0] += 19 * q;
        c = h[0] >> 51;
        h[0] &= MASK51;
        h[1] += c;
        c = h[1] >> 51;
        h[1] &= MASK51;
        h[2] += c;
        c = h[2] >> 51;
        h[2] &= MASK51;
        h[3] += c;
        c = h[3] >> 51;
        h[3] &= MASK51;
        h[4] += c;
        h[4] &= MASK51;

        let mut out = [0u8; 32];
        let mut acc = 0u128;
        let mut bits = 0u32;
        let mut byte_idx = 0usize;
        for &limb in &h {
            acc |= u128::from(limb) << bits;
            bits += 51;
            while bits >= 8 && byte_idx < 32 {
                out[byte_idx] = acc as u8;
                acc >>= 8;
                bits -= 8;
                byte_idx += 1;
            }
        }
        if byte_idx < 32 {
            out[byte_idx] = acc as u8;
        }
        out
    }

    /// Decode canonical 255-bit little-endian integer (rejects values `>= p`).
    fn from_bytes_canonical(bytes: &[u8; 32]) -> Option<Self> {
        let mut limbs = [0u64; 5];
        let mut t = [0u64; 4];
        for (i, slot) in t.iter_mut().enumerate() {
            let o = i * 8;
            *slot = u64::from_le_bytes([
                bytes[o],
                bytes[o + 1],
                bytes[o + 2],
                bytes[o + 3],
                bytes[o + 4],
                bytes[o + 5],
                bytes[o + 6],
                bytes[o + 7],
            ]);
        }
        limbs[0] = t[0] & MASK51;
        limbs[1] = ((t[0] >> 51) | (t[1] << 13)) & MASK51;
        limbs[2] = ((t[1] >> 38) | (t[2] << 26)) & MASK51;
        limbs[3] = ((t[2] >> 25) | (t[3] << 39)) & MASK51;
        limbs[4] = (t[3] >> 12) & MASK51;

        let fe = Self(limbs);
        let round_trip = fe.to_bytes();
        // Compare against masked input (caller handles sign bit 255 separately).
        let mut masked = *bytes;
        masked[31] &= 0x7f;
        (round_trip == masked).then_some(fe)
    }
}

/// Extended twisted Edwards point $(X : Y : Z : T)$ with $XY = ZT$.
#[derive(Clone, Copy)]
struct Point {
    x: Fe,
    y: Fe,
    z: Fe,
    t: Fe,
}

impl Point {
    const IDENTITY: Self = Self {
        x: Fe::ZERO,
        y: Fe::ONE,
        z: Fe::ONE,
        t: Fe::ZERO,
    };

    /// RFC 8032 base point $B$ with $y = 4/5 \pmod p$ and even $x$.
    fn basepoint() -> Self {
        let four = Fe([4, 0, 0, 0, 0]);
        let five = Fe([5, 0, 0, 0, 0]);
        let y = four.mul(five.invert());
        let mut y_bytes = y.to_bytes();
        y_bytes[31] &= 0x7f; // x is even (sign bit 0)
        Self::from_bytes(&y_bytes).expect("valid RFC 8032 basepoint")
    }

    fn from_bytes(bytes: &[u8; 32]) -> Option<Self> {
        let sign = (bytes[31] >> 7) & 1;
        let y = Fe::from_bytes_canonical(bytes)?;
        let y2 = y.square();
        let u = y2.sub(Fe::ONE);
        let v = EDWARDS_D.mul(y2).add(Fe::ONE);
        let v3 = v.square().mul(v);
        let v7 = v3.square().mul(v);
        let mut x = u.mul(v3).mul(u.mul(v7).pow_p58());

        let vxx = v.mul(x.square());
        if vxx.to_bytes() == u.to_bytes() {
            // x is valid
        } else if vxx.to_bytes() == u.neg().to_bytes() {
            x = x.mul(SQRT_M1);
        } else {
            return None;
        }

        let x_bytes = x.to_bytes();
        if x_bytes == [0u8; 32] && sign == 1 {
            // Negative zero is non-canonical per RFC 8032 §5.1.3.
            return None;
        }
        if (x_bytes[0] & 1) != sign {
            x = x.neg();
        }
        Some(Self {
            x,
            y,
            z: Fe::ONE,
            t: x.mul(y),
        })
    }

    fn to_bytes(self) -> [u8; 32] {
        let z_inv = self.z.invert();
        let x = self.x.mul(z_inv);
        let y = self.y.mul(z_inv);
        let mut out = y.to_bytes();
        out[31] |= (x.to_bytes()[0] & 1) << 7;
        out
    }

    fn neg(self) -> Self {
        Self {
            x: self.x.neg(),
            y: self.y,
            z: self.z,
            t: self.t.neg(),
        }
    }

    /// Unified complete extended Edwards point addition ($a = -1$).
    fn add(self, o: Self) -> Self {
        let a = self.y.sub(self.x).mul(o.y.sub(o.x));
        let b = self.y.add(self.x).mul(o.y.add(o.x));
        let c = self.t.mul(EDWARDS_D2).mul(o.t);
        let d = self.z.add(self.z).mul(o.z);
        let e = b.sub(a);
        let f = d.sub(c);
        let g = d.add(c);
        let h = b.add(a);
        Self {
            x: e.mul(f),
            y: g.mul(h),
            z: f.mul(g),
            t: e.mul(h),
        }
    }

    fn double(self) -> Self {
        self.add(self)
    }

    fn scalar_mul(self, scalar_le: &[u8; 32]) -> Self {
        let mut acc = Self::IDENTITY;
        for i in (0..256).rev() {
            acc = acc.double();
            let bit = (scalar_le[i / 8] >> (i % 8)) & 1;
            if bit == 1 {
                acc = acc.add(self);
            }
        }
        acc
    }
}

/// Check strictly whether a 32-byte little-endian integer is `< L`.
fn is_canonical_scalar(s: &[u8; 32]) -> bool {
    for i in (0..32).rev() {
        if s[i] < L_BYTES[i] {
            return true;
        }
        if s[i] > L_BYTES[i] {
            return false;
        }
    }
    false // equal to L is non-canonical
}

/// Exact little-endian 512-bit integer modulo $L$ via binary long reduction (zero overflow risk).
fn reduce_512_mod_l(hash: &[u8; 64]) -> [u8; 32] {
    let mut rem = [0u64; 4];
    for bit_idx in (0..512).rev() {
        // rem = (rem << 1) | bit
        let bit = u64::from((hash[bit_idx / 8] >> (bit_idx % 8)) & 1);
        let c0 = rem[0] >> 63;
        let c1 = rem[1] >> 63;
        let c2 = rem[2] >> 63;
        let c3 = rem[3] >> 63;
        rem[0] = (rem[0] << 1) | bit;
        rem[1] = (rem[1] << 1) | c0;
        rem[2] = (rem[2] << 1) | c1;
        rem[3] = (rem[3] << 1) | c2;

        // If (c3, rem) >= L, subtract L.
        let ge = c3 != 0 || ge_u256(rem, L_U64);
        if ge {
            sub_u256_assign(&mut rem, L_U64);
        }
    }

    let mut out = [0u8; 32];
    for (i, &word) in rem.iter().enumerate() {
        out[i * 8..i * 8 + 8].copy_from_slice(&word.to_le_bytes());
    }
    out
}

#[inline]
fn ge_u256(a: [u64; 4], b: [u64; 4]) -> bool {
    for i in (0..4).rev() {
        if a[i] != b[i] {
            return a[i] > b[i];
        }
    }
    true
}

#[inline]
fn sub_u256_assign(a: &mut [u64; 4], b: [u64; 4]) {
    let mut borrow = 0u128;
    for i in 0..4 {
        let diff = u128::from(a[i]).wrapping_sub(u128::from(b[i])).wrapping_sub(borrow);
        a[i] = diff as u64;
        borrow = (diff >> 127) & 1;
    }
}

/// Strictly verify an RFC 8032 Ed25519 signature (`64` bytes) over `message` against `public_key` (`32` bytes).
pub fn verify_ed25519(public_key: &[u8; 32], message: &[u8], signature: &[u8; 64]) -> bool {
    let mut r_bytes = [0u8; 32];
    let mut s_bytes = [0u8; 32];
    r_bytes.copy_from_slice(&signature[..32]);
    s_bytes.copy_from_slice(&signature[32..]);

    // 1. Reject non-canonical S >= L.
    if !is_canonical_scalar(&s_bytes) {
        return false;
    }
    // 2. Decode R and A strictly (reject non-canonical y >= p, negative zero, off-curve points).
    if Point::from_bytes(&r_bytes).is_none() {
        return false;
    }
    let Some(a_point) = Point::from_bytes(public_key) else {
        return false;
    };

    // 3. h = SHA-512(R || A || M) mod L.
    let mut hasher = Sha512::new();
    hasher.update(&r_bytes);
    hasher.update(public_key);
    hasher.update(message);
    let h = reduce_512_mod_l(&hasher.finalize());

    // 4. Verify [S]B - [h]A == R (exact canonical byte equality).
    let sb = Point::basepoint().scalar_mul(&s_bytes);
    let ha = a_point.scalar_mul(&h);
    let check = sb.add(ha.neg()).to_bytes();
    ct_eq_32(&check, &r_bytes)
}

/// Parse either a raw 64-byte Ed25519 signature file or a 128-character hex signature file.
pub fn parse_signature_bytes(raw: &[u8]) -> Option<[u8; 64]> {
    if raw.len() == 64 {
        let mut sig = [0u8; 64];
        sig.copy_from_slice(raw);
        return Some(sig);
    }
    let text = std::str::from_utf8(raw).ok()?.trim();
    if text.len() != 128 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut sig = [0u8; 64];
    for i in 0..64 {
        sig[i] = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(sig)
}

/// Decode a 64-char hex Ed25519 public key string into `[u8; 32]`.
pub fn parse_pubkey_hex(hex: &str) -> Option<[u8; 32]> {
    let text = hex.trim();
    if text.len() != 64 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut pk = [0u8; 32];
    for i in 0..32 {
        pk[i] = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(pk)
}

fn ct_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex_to_vec(s: &str) -> Vec<u8> {
        let clean: String = s.chars().filter(|c| !c.is_whitespace()).collect();
        (0..clean.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&clean[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn verifies_rfc8032_section_7_1_vectors_and_rejects_tampering() {
        // TEST 1 (empty message)
        let pk1: [u8; 32] = hex_to_vec("d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a")
            .try_into()
            .unwrap();
        let sig1: [u8; 64] = hex_to_vec(
            "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e06522490155\
             5fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b",
        )
        .try_into()
        .unwrap();
        assert!(is_canonical_scalar(&sig1[32..64].try_into().unwrap()), "S1 canonical");
        assert!(Point::from_bytes(&sig1[..32].try_into().unwrap()).is_some(), "R1 decodes");
        assert!(Point::from_bytes(&pk1).is_some(), "A1 decodes");
        let five = Fe([5, 0, 0, 0, 0]);
        assert_eq!(five.mul(five.invert()).to_bytes(), Fe::ONE.to_bytes(), "invert works");
        let b = Point::basepoint();
        let b_check = b.to_bytes();
        assert_eq!(
            b_check,
            hex_to_vec("5866666666666666666666666666666666666666666666666666666666666666")
                .as_slice(),
            "basepoint matches RFC 8032"
        );
        assert!(verify_ed25519(&pk1, b"", &sig1));
        assert!(!verify_ed25519(&pk1, b"x", &sig1));

        // Flip one bit in signature -> rejected.
        let mut bad_sig = sig1;
        bad_sig[0] ^= 0x01;
        assert!(!verify_ed25519(&pk1, b"", &bad_sig));

        // Non-canonical S == L -> rejected.
        let mut malleated = sig1;
        malleated[32..64].copy_from_slice(&L_BYTES);
        assert!(!verify_ed25519(&pk1, b"", &malleated));

        // TEST 2 (1-byte message 0x72)
        let pk2: [u8; 32] = hex_to_vec("3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c")
            .try_into()
            .unwrap();
        let sig2: [u8; 64] = hex_to_vec(
            "92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da\
             085ac1e43e15996e458f3613d0f11d8c387b2eaeb4302aeeb00d291612bb0c00",
        )
        .try_into()
        .unwrap();
        let mut pk_bytes = [0u8; 32];
        assert!(verify_ed25519(&pk2, &[0x72], &sig2));
        assert!(!verify_ed25519(&pk1, &[0x72], &sig2));
        pk_bytes.copy_from_slice(&pk1);
        assert!(Point::from_bytes(&pk_bytes).is_some());

        // Reject non-canonical y >= p, negative zero (x=0, sign=1), and verify invert round-trip.
        let mut y_ge_p = [0xffu8; 32];
        y_ge_p[31] = 0x7f;
        assert!(Point::from_bytes(&y_ge_p).is_none());
        let mut neg_zero = [0u8; 32];
        neg_zero[0] = 1; // y = 1 => x = 0
        neg_zero[31] = 0x80; // negative sign bit on x = 0 is non-canonical
        assert!(Point::from_bytes(&neg_zero).is_none());
        let mut id_bytes = [0u8; 32];
        id_bytes[0] = 1; // canonical identity point (0, 1)
        assert_eq!(Point::IDENTITY.to_bytes(), id_bytes);
        let five = Fe([5, 0, 0, 0, 0]);
        assert_eq!(five.mul(five.invert()).to_bytes(), Fe::ONE.to_bytes());
    }

    #[test]
    fn parses_raw_and_hex_signatures() {
        let hex = "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e06522490155\
                   5fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b\n";
        let parsed = parse_signature_bytes(hex.as_bytes()).expect("hex sig");
        assert_eq!(parsed[0], 0xe5);
        assert_eq!(parsed[63], 0x0b);
        assert_eq!(parse_signature_bytes(&parsed), Some(parsed));
        assert!(parse_signature_bytes(b"short").is_none());
    }
}
