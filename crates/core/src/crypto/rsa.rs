//! RSA key generation and RSASSA-PKCS#1 v1.5 (SHA-256) signing — backed by the
//! audited RustCrypto [`rsa`] crate (constant-time modular exponentiation with
//! base blinding), wrapped in the engine's [`RsaPrivateKey`] facade so the PDF
//! signing / PKCS#12 glue stays implementation-agnostic.
//!
//! Used for engine-managed (self-signed) and imported (PKCS#12) PDF signatures.
//! Key generation is seeded from host-supplied randomness; signing draws its
//! blinding entropy from the platform RNG (the wasm host's
//! `crypto.getRandomValues`, via getrandom).

use rand::rngs::StdRng;
use rand::SeedableRng;
use rsa::pkcs1::DecodeRsaPrivateKey;
use rsa::pkcs1v15::SigningKey;
use rsa::signature::{RandomizedSigner, SignatureEncoding};
use rsa::traits::PublicKeyParts;
use rsa::{BoxedUint, PrivateKey as RustRsaPrivateKey};
use sha2::Sha256;

/// An RSA private key. The public modulus/exponent are exposed as big-endian
/// bytes for the certificate / `SignerInfo` encoders; the underlying audited key
/// is reachable via [`RsaPrivateKey::inner`] for the `x509-cert` / `cms` builders.
#[derive(Debug, Clone)]
pub struct RsaPrivateKey {
    inner: RustRsaPrivateKey,
    /// Modulus size in bytes.
    pub modulus_len: usize,
}

impl RsaPrivateKey {
    /// Generate a `bits`-bit RSA key, seeding a CSPRNG from host `rand` (needs
    /// ≥ 32 bytes). `None` if `rand` is too short or generation fails.
    pub fn generate(bits: usize, rand: &[u8]) -> Option<RsaPrivateKey> {
        if rand.len() < 32 {
            return None;
        }
        let mut seed = [0u8; 32];
        seed.copy_from_slice(&rand[..32]);
        let mut rng = StdRng::from_seed(seed);
        let inner = RustRsaPrivateKey::new(&mut rng, bits).ok()?;
        let modulus_len = inner.size();
        Some(RsaPrivateKey { inner, modulus_len })
    }

    /// Rebuild a key from a PKCS#1 `RSAPrivateKey` DER (the key bytes recovered
    /// from a `.p12`). Keeps the CRT factors for correct, fast signing.
    pub fn from_pkcs1_der(der: &[u8]) -> Option<RsaPrivateKey> {
        let inner = RustRsaPrivateKey::from_pkcs1_der(der).ok()?;
        let modulus_len = inner.size();
        Some(RsaPrivateKey { inner, modulus_len })
    }

    /// Encode the key as a PKCS#1 `RSAPrivateKey` DER (the inverse of
    /// [`from_pkcs1_der`](Self::from_pkcs1_der)).
    pub fn to_pkcs1_der(&self) -> Option<Vec<u8>> {
        use rsa::pkcs1::EncodeRsaPrivateKey;
        self.inner
            .to_pkcs1_der()
            .ok()
            .map(|d| d.as_bytes().to_vec())
    }

    /// Rebuild from `(n, e, d)` big-endian magnitudes, recovering the CRT
    /// factors. `None` if the components are inconsistent.
    pub fn from_components(n_be: &[u8], e_be: &[u8], d_be: &[u8]) -> Option<RsaPrivateKey> {
        let n = BoxedUint::from_be_slice_vartime(n_be);
        let e = BoxedUint::from_be_slice_vartime(e_be);
        let d = BoxedUint::from_be_slice(d_be, (d_be.len() * 8) as u32).ok()?;
        let inner = RustRsaPrivateKey::from_components(n, e, d, Vec::new()).ok()?;
        let modulus_len = inner.size();
        Some(RsaPrivateKey { inner, modulus_len })
    }

    /// Public modulus `n` as big-endian bytes.
    pub fn n_bytes_be(&self) -> Vec<u8> {
        self.inner.n().to_be_bytes_trimmed_vartime().into_vec()
    }

    /// Public exponent `e` as big-endian bytes.
    pub fn e_bytes_be(&self) -> Vec<u8> {
        self.inner.e().to_be_bytes_trimmed_vartime().into_vec()
    }

    /// The underlying RustCrypto key (for the `x509-cert` / `cms` builders).
    pub fn inner(&self) -> &RustRsaPrivateKey {
        &self.inner
    }

    /// RSASSA-PKCS#1 v1.5 (SHA-256) signature — `modulus_len` big-endian bytes,
    /// blinded against timing side-channels via the platform RNG.
    pub fn sign_sha256(&self, message: &[u8]) -> Vec<u8> {
        let signing_key = SigningKey::<Sha256>::new(self.inner.clone());
        signing_key
            .sign_with_rng(&mut rand::rng(), message)
            .to_vec()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsa::pkcs1v15::{Signature, VerifyingKey};
    use rsa::signature::Verifier;
    use rsa::traits::PrivateKeyParts;

    #[test]
    fn small_key_signs_and_verifies() {
        // 512-bit keeps the test fast while exercising keygen + blinded signing.
        let rand: Vec<u8> = (0..64).map(|i| (i * 37 + 11) as u8).collect();
        let key = RsaPrivateKey::generate(1024, &rand).expect("key");
        let msg = b"GigaPDF self-signed";
        let sig = key.sign_sha256(msg);
        assert_eq!(sig.len(), key.modulus_len);

        let vk = VerifyingKey::<Sha256>::new(key.inner.to_public_key());
        let signature = Signature::try_from(sig.as_slice()).expect("sig parses");
        vk.verify(msg, &signature)
            .expect("RustCrypto verifies our signature");
    }

    #[test]
    fn rejects_short_randomness() {
        assert!(RsaPrivateKey::generate(1024, &[0u8; 8]).is_none());
    }

    #[test]
    fn pkcs1_der_round_trips() {
        let rand: Vec<u8> = (0..64).map(|i| (i * 13 + 7) as u8).collect();
        let key = RsaPrivateKey::generate(1024, &rand).expect("key");
        let der = key.to_pkcs1_der().expect("encode");
        let back = RsaPrivateKey::from_pkcs1_der(&der).expect("decode");
        // Same modulus length and same public components.
        assert_eq!(back.modulus_len, key.modulus_len);
        assert_eq!(back.n_bytes_be(), key.n_bytes_be());
        assert_eq!(back.e_bytes_be(), key.e_bytes_be());
        // Garbage DER is rejected.
        assert!(RsaPrivateKey::from_pkcs1_der(&[0, 1, 2, 3]).is_none());
    }

    #[test]
    fn from_components_rebuilds_a_working_key() {
        let rand: Vec<u8> = (0..64).map(|i| (i * 29 + 3) as u8).collect();
        let key = RsaPrivateKey::generate(1024, &rand).expect("key");
        let n = key.n_bytes_be();
        let e = key.e_bytes_be();
        let d = key.inner().d().to_be_bytes_trimmed_vartime().into_vec();
        let rebuilt = RsaPrivateKey::from_components(&n, &e, &d).expect("rebuild");
        assert_eq!(rebuilt.n_bytes_be(), n);
        assert_eq!(rebuilt.e_bytes_be(), e);
        // The rebuilt key still produces verifiable signatures.
        let msg = b"rebuilt key signs";
        let sig = rebuilt.sign_sha256(msg);
        let vk = VerifyingKey::<Sha256>::new(rebuilt.inner.to_public_key());
        let signature = Signature::try_from(sig.as_slice()).expect("sig parses");
        vk.verify(msg, &signature).expect("verifies");
        // Inconsistent components fail gracefully.
        assert!(RsaPrivateKey::from_components(&[0], &[0], &[0]).is_none());
    }

    #[test]
    fn generate_with_unusable_bit_size_returns_none() {
        // 0-bit modulus is impossible → RustCrypto keygen errors and the
        // `.ok()?` short-circuits to None (the `Err` path of `generate`).
        let rand: Vec<u8> = (0..64).map(|i| (i * 7 + 1) as u8).collect();
        assert!(RsaPrivateKey::generate(0, &rand).is_none());
    }
}
