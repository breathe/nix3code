//! Software P-256 device key persisted in the Linux client's state directory (`0600`).
//! Provides [`nc_client::DeviceKey`] until TPM-backed device keys are wired.

use std::path::{Path, PathBuf};

use nc_client::DeviceKey;
use p256::ecdsa::signature::Signer as _;
use p256::ecdsa::{Signature, SigningKey};

/// File-backed P-256 signing key for Linux clients.
pub struct FileDeviceKey {
    signing: SigningKey,
    public_sec1: Vec<u8>,
}

impl FileDeviceKey {
    /// Load an existing key from `state_dir/device.key` or generate and persist a new one.
    pub fn load_or_create(state_dir: &Path) -> std::io::Result<Self> {
        std::fs::create_dir_all(state_dir)?;
        let path: PathBuf = state_dir.join("device.key");
        let signing = if path.exists() {
            let bytes = std::fs::read(&path)?;
            SigningKey::from_slice(&bytes).map_err(|e| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("invalid device key in {}: {e}", path.display()),
                )
            })?
        } else {
            let key = SigningKey::random(&mut p256::elliptic_curve::rand_core::OsRng);
            let tmp = path.with_extension("key.tmp");
            std::fs::write(&tmp, key.to_bytes())?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
            }
            std::fs::rename(&tmp, &path)?;
            key
        };
        let public_sec1 = signing
            .verifying_key()
            .to_encoded_point(true)
            .as_bytes()
            .to_vec();
        Ok(Self {
            signing,
            public_sec1,
        })
    }

    /// Ephemeral in-memory key (for tests and previews).
    pub fn ephemeral() -> Self {
        let signing = SigningKey::random(&mut p256::elliptic_curve::rand_core::OsRng);
        let public_sec1 = signing
            .verifying_key()
            .to_encoded_point(true)
            .as_bytes()
            .to_vec();
        Self {
            signing,
            public_sec1,
        }
    }
}

impl DeviceKey for FileDeviceKey {
    fn public_key(&self) -> Vec<u8> {
        self.public_sec1.clone()
    }

    fn sign(&self, message: &[u8]) -> Vec<u8> {
        let sig: Signature = self.signing.sign(message);
        sig.to_der().as_bytes().to_vec()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use p256::ecdsa::signature::Verifier as _;
    use p256::ecdsa::{DerSignature, VerifyingKey};

    #[test]
    fn roundtrip_persist_and_verify() {
        let dir = std::env::temp_dir().join(format!("nc-linux-key-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let k1 = FileDeviceKey::load_or_create(&dir).expect("create key");
        let k2 = FileDeviceKey::load_or_create(&dir).expect("reload key");
        assert_eq!(k1.public_key(), k2.public_key());

        let msg = b"nix3code-linux-device-proof";
        let der = k2.sign(msg);
        let vk = VerifyingKey::from_sec1_bytes(&k1.public_key()).expect("valid sec1");
        let sig = DerSignature::from_bytes(&der).expect("valid der");
        vk.verify(msg, &sig).expect("signature verifies");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
