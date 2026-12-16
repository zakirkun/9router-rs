//! Persistent machine ID and local CLI token derivation
//! (reference: `src/shared/utils/machineId.js`, `src/dashboardGuard.js`).

use crate::config::write_secret_file;
use sha2::{Digest, Sha256};
use std::path::Path;

pub const CLI_AUTH_SALT: &str = "9r-cli-auth";
pub const CLI_TOKEN_HEADER: &str = "x-9r-cli-token";

/// Persisted machine identity + CLI auth secret loaded at startup.
#[derive(Debug, Clone)]
pub struct MachineIdentity {
    raw_id: String,
    cli_secret: String,
    default_salt: String,
}

impl MachineIdentity {
    /// Load or create `DATA_DIR/machine-id` and `DATA_DIR/auth/cli-secret`.
    pub fn load_or_create(data_dir: &Path, default_salt: &str) -> Result<Self, std::io::Error> {
        let machine_file = data_dir.join("machine-id");
        let raw_id = read_non_empty(&machine_file).unwrap_or_else(|| {
            let id = uuid::Uuid::new_v4().to_string();
            let _ = write_secret_file(&machine_file, &id);
            id
        });

        let cli_secret_file = data_dir.join("auth").join("cli-secret");
        let cli_secret = read_non_empty(&cli_secret_file).unwrap_or_else(|| {
            let mut bytes = [0u8; 32];
            rand::RngCore::fill_bytes(&mut rand::rng(), &mut bytes);
            let s = hex::encode(bytes);
            let _ = write_secret_file(&cli_secret_file, &s);
            s
        });

        Ok(Self {
            raw_id,
            cli_secret,
            default_salt: default_salt.to_string(),
        })
    }

    /// `getConsistentMachineId(salt)`: 16-hex-char SHA-256 prefix.
    pub fn consistent_id(&self, salt: Option<&str>) -> String {
        let salt_val = salt.unwrap_or(&self.default_salt);
        let extra = if salt_val == CLI_AUTH_SALT {
            self.cli_secret.as_str()
        } else {
            ""
        };
        let mut hasher = Sha256::new();
        hasher.update(self.raw_id.as_bytes());
        hasher.update(salt_val.as_bytes());
        hasher.update(extra.as_bytes());
        let digest = hex::encode(hasher.finalize());
        digest.chars().take(16).collect()
    }

    /// Expected value of the `x-9r-cli-token` header (`getCliToken()`).
    pub fn cli_token(&self) -> String {
        self.consistent_id(Some(CLI_AUTH_SALT))
    }

    /// Constant-time comparison against the local CLI token.
    pub fn verify_cli_token(&self, candidate: &str) -> bool {
        let expected = self.cli_token();
        constant_time_eq(expected.as_bytes(), candidate.as_bytes())
    }
}

fn read_non_empty(path: &Path) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deterministic_across_reloads() {
        let dir = tempfile::tempdir().unwrap();
        let a = MachineIdentity::load_or_create(dir.path(), "endpoint-proxy-salt").unwrap();
        let b = MachineIdentity::load_or_create(dir.path(), "endpoint-proxy-salt").unwrap();
        assert_eq!(a.consistent_id(None), b.consistent_id(None));
        assert_eq!(a.consistent_id(None).len(), 16);
        assert_eq!(a.cli_token(), b.cli_token());
        assert_ne!(a.consistent_id(None), a.cli_token());
        assert!(a.verify_cli_token(&b.cli_token()));
        assert!(!a.verify_cli_token("wrong"));
    }
}
