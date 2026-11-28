//! X25519 (RFC 7748) for the noise handshake. `ring` offers X25519 only as a single-use
//! ephemeral agreement, but Noise XX uses each side's ephemeral key in two DH operations, so
//! the scalar multiplication is written here: radix-2^51 field arithmetic and the RFC's
//! constant-time Montgomery ladder, checked against the RFC's test vectors.

type Fe = [u64; 5];

const MASK: u64 = (1 << 51) - 1;

fn carry(mut t: [u128; 5]) -> Fe {
    let mask = MASK as u128;
    t[1] += t[0] >> 51;
    t[0] &= mask;
    t[2] += t[1] >> 51;
    t[1] &= mask;
    t[3] += t[2] >> 51;
    t[2] &= mask;
    t[4] += t[3] >> 51;
    t[3] &= mask;
    t[0] += 19 * (t[4] >> 51);
    t[4] &= mask;
    t[1] += t[0] >> 51;
    t[0] &= mask;
    [t[0] as u64, t[1] as u64, t[2] as u64, t[3] as u64, t[4] as u64]
}

fn add(a: &Fe, b: &Fe) -> Fe {
    carry(core::array::from_fn(|i| (a[i] + b[i]) as u128))
}

fn sub(a: &Fe, b: &Fe) -> Fe {
    // a + 2p - b keeps every limb positive (b's limbs are below 2^52 after a carry).
    const TWO_P: Fe = [
        0xF_FFFF_FFFF_FFDA,
        0xF_FFFF_FFFF_FFFE,
        0xF_FFFF_FFFF_FFFE,
        0xF_FFFF_FFFF_FFFE,
        0xF_FFFF_FFFF_FFFE,
    ];
    carry(core::array::from_fn(|i| (a[i] + TWO_P[i] - b[i]) as u128))
}

fn mul(a: &Fe, b: &Fe) -> Fe {
    let m = |x: u64, y: u64| x as u128 * y as u128;
    let b19: [u64; 5] = core::array::from_fn(|i| b[i] * 19);
    carry([
        m(a[0], b[0]) + m(a[1], b19[4]) + m(a[2], b19[3]) + m(a[3], b19[2]) + m(a[4], b19[1]),
        m(a[0], b[1]) + m(a[1], b[0]) + m(a[2], b19[4]) + m(a[3], b19[3]) + m(a[4], b19[2]),
        m(a[0], b[2]) + m(a[1], b[1]) + m(a[2], b[0]) + m(a[3], b19[4]) + m(a[4], b19[3]),
        m(a[0], b[3]) + m(a[1], b[2]) + m(a[2], b[1]) + m(a[3], b[0]) + m(a[4], b19[4]),
        m(a[0], b[4]) + m(a[1], b[3]) + m(a[2], b[2]) + m(a[3], b[1]) + m(a[4], b[0]),
    ])
}

fn square(a: &Fe) -> Fe {
    mul(a, a)
}

fn mul_small(a: &Fe, k: u64) -> Fe {
    carry(core::array::from_fn(|i| a[i] as u128 * k as u128))
}

/// a^(p-2) = a^-1 (0 for 0).
fn invert(a: &Fe) -> Fe {
    // p - 2 = 2^255 - 21: square-and-multiply over its bits, high to low. Not secret-dependent
    // in timing: the exponent is public.
    let mut result: Fe = [1, 0, 0, 0, 0];
    for bit in (0..255).rev() {
        result = square(&result);
        // 2^255 - 21 = 0b0111...1101011: every bit is 1 except bits 2 and 4.
        if bit != 2 && bit != 4 {
            result = mul(&result, a);
        }
    }
    result
}

fn from_bytes(bytes: &[u8; 32]) -> Fe {
    let load = |i: usize| u64::from_le_bytes(bytes[i..i + 8].try_into().unwrap());
    [
        load(0) & MASK,
        (load(6) >> 3) & MASK,
        (load(12) >> 6) & MASK,
        (load(19) >> 1) & MASK,
        (load(24) >> 12) & MASK, // the top bit (bit 255) is masked off, as RFC 7748 asks
    ]
}

fn to_bytes(a: &Fe) -> [u8; 32] {
    let mut h = carry(core::array::from_fn(|i| a[i] as u128));
    // Subtract p once if h >= p: q is 1 exactly then.
    let mut q = (h[0] + 19) >> 51;
    for limb in &h[1..] {
        q = (limb + q) >> 51;
    }
    h[0] += 19 * q;
    for i in 0..4 {
        h[i + 1] += h[i] >> 51;
        h[i] &= MASK;
    }
    h[4] &= MASK;
    let mut out = [0u8; 32];
    let packed = [
        h[0] | h[1] << 51,
        h[1] >> 13 | h[2] << 38,
        h[2] >> 26 | h[3] << 25,
        h[3] >> 39 | h[4] << 12,
    ];
    for (i, word) in packed.iter().enumerate() {
        out[8 * i..8 * i + 8].copy_from_slice(&word.to_le_bytes());
    }
    out
}

fn cswap(swap: u64, a: &mut Fe, b: &mut Fe) {
    let mask = swap.wrapping_neg();
    for i in 0..5 {
        let t = mask & (a[i] ^ b[i]);
        a[i] ^= t;
        b[i] ^= t;
    }
}

/// X25519(scalar, u): the u-coordinate of `scalar` (clamped) times the point `u`.
pub(super) fn x25519(scalar: &[u8; 32], u: &[u8; 32]) -> [u8; 32] {
    let mut k = *scalar;
    k[0] &= 248;
    k[31] &= 127;
    k[31] |= 64;
    let x1 = from_bytes(u);
    let (mut x2, mut z2, mut x3, mut z3): (Fe, Fe, Fe, Fe) =
        ([1, 0, 0, 0, 0], [0; 5], x1, [1, 0, 0, 0, 0]);
    let mut swap = 0u64;
    for t in (0..255).rev() {
        let bit = ((k[t / 8] >> (t % 8)) & 1) as u64;
        swap ^= bit;
        cswap(swap, &mut x2, &mut x3);
        cswap(swap, &mut z2, &mut z3);
        swap = bit;
        let a = add(&x2, &z2);
        let aa = square(&a);
        let b = sub(&x2, &z2);
        let bb = square(&b);
        let e = sub(&aa, &bb);
        let c = add(&x3, &z3);
        let d = sub(&x3, &z3);
        let da = mul(&d, &a);
        let cb = mul(&c, &b);
        x3 = square(&add(&da, &cb));
        z3 = mul(&x1, &square(&sub(&da, &cb)));
        x2 = mul(&aa, &bb);
        z2 = mul(&e, &add(&aa, &mul_small(&e, 121_665)));
    }
    cswap(swap, &mut x2, &mut x3);
    cswap(swap, &mut z2, &mut z3);
    to_bytes(&mul(&x2, &invert(&z2)))
}

/// The public key of `scalar`: X25519 with the base point 9.
pub(super) fn public_key(scalar: &[u8; 32]) -> [u8; 32] {
    let mut base = [0u8; 32];
    base[0] = 9;
    x25519(scalar, &base)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(s: &str) -> [u8; 32] {
        let mut out = [0u8; 32];
        for i in 0..32 {
            out[i] = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap();
        }
        out
    }

    #[test]
    fn rfc7748_vectors() {
        // Section 5.2.
        assert_eq!(
            x25519(
                &h("a546e36bf0527c9d3b16154b82465edd62144c0ac1fc5a18506a2244ba449ac4"),
                &h("e6db6867583030db3594c1a424b15f7c726624ec26b3353b10a903a6d0ab1c4c")
            ),
            h("c3da55379de9c6908e94ea4df28d084f32eccf03491c71f754b4075577a28552")
        );
        // The second vector's u has its top bit set, which must be ignored.
        assert_eq!(
            x25519(
                &h("4b66e9d4d1b4673c5ad22691957d6af5c11b6421e0ea01d42ca4169e7918ba0d"),
                &h("e5210f12786811d3f4b7959d0538ae2c31dbe7106fc03c3efc4cd549c715a493")
            ),
            h("95cbde9476e8907d7aade45cb4b873f88b595a68799fa152e6f8f7647aac7957")
        );
        // The iterated vector, 1 and 1,000 iterations.
        let mut k = h("0900000000000000000000000000000000000000000000000000000000000000");
        let mut u = k;
        for i in 1..=1000 {
            let next = x25519(&k, &u);
            u = k;
            k = next;
            if i == 1 {
                assert_eq!(
                    k,
                    h("422c8e7a6227d7bca1350b3e2bb7279f7897b87bb6854b783c60e80311ae3079")
                );
            }
        }
        assert_eq!(k, h("684cf59ba83309552800ef566f2f4d3c1c3887c49360e3875f2eb94d99532c51"));
        // Section 6.1: Diffie-Hellman.
        let alice = h("77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a");
        let bob = h("5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb");
        assert_eq!(
            public_key(&alice),
            h("8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a")
        );
        assert_eq!(
            public_key(&bob),
            h("de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f")
        );
        let shared = h("4a5d9d5ba4ce2de1728e3bf480350f25e07e21c947d19e3376f09b3c1e161742");
        assert_eq!(x25519(&alice, &public_key(&bob)), shared);
        assert_eq!(x25519(&bob, &public_key(&alice)), shared);
    }

    #[test]
    fn reduces_non_canonical_inputs() {
        // u = p + 9 is the base point in non-canonical form.
        let mut u = h("f6ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f");
        u[0] = 0xed + 9;
        let scalar = [3u8; 32];
        assert_eq!(x25519(&scalar, &u), public_key(&scalar));
    }
}
