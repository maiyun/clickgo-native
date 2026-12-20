use crate::error::{NativeError, NativeResult};
use crate::manifest::validate_app_id;

/// OS keyring-backed encrypted secret storage isolated per software ID and optional `appId`.
/// Never falls back to plaintext files when the OS keyring service is unavailable.
#[derive(Clone)]
pub struct SecretManager {
    software_id: String,
}

impl SecretManager {
    pub fn new(software_id: impl Into<String>) -> Self {
        Self {
            software_id: software_id.into(),
        }
    }

    fn service_name(&self, app_id: Option<&str>) -> NativeResult<String> {
        match app_id {
            None => Ok(format!("clickgo:{}:host", self.software_id)),
            Some(id) => {
                validate_app_id(id)?;
                Ok(format!("clickgo:{}:app:{}", self.software_id, id))
            }
        }
    }

    fn entry(&self, app_id: Option<&str>, key: &str) -> NativeResult<keyring::Entry> {
        if key.trim().is_empty() {
            return Err(NativeError::InvalidParam("secret key must not be empty".into()));
        }
        let service = self.service_name(app_id)?;
        keyring::Entry::new(&service, key).map_err(|e| NativeError::Secret(e.to_string()))
    }

    /// Probe whether the OS secure credential store is reachable.
    pub fn is_available(&self) -> bool {
        let probe = match keyring::Entry::new(
            &format!("clickgo:{}:probe", self.software_id),
            "__availability_probe__",
        ) {
            Ok(e) => e,
            Err(_) => return false,
        };
        match probe.get_password() {
            Ok(_) | Err(keyring::Error::NoEntry) => true,
            Err(_) => false,
        }
    }

    pub fn get(&self, app_id: Option<&str>, key: &str) -> NativeResult<Option<String>> {
        let entry = self.entry(app_id, key)?;
        match entry.get_password() {
            Ok(v) => Ok(Some(v)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(NativeError::Secret(e.to_string())),
        }
    }

    pub fn set(&self, app_id: Option<&str>, key: &str, value: &str) -> NativeResult<()> {
        let entry = self.entry(app_id, key)?;
        entry
            .set_password(value)
            .map_err(|e| NativeError::Secret(e.to_string()))
    }

    pub fn remove(&self, app_id: Option<&str>, key: &str) -> NativeResult<bool> {
        let entry = self.entry(app_id, key)?;
        match entry.delete_credential() {
            Ok(()) => Ok(true),
            Err(keyring::Error::NoEntry) => Ok(false),
            Err(e) => Err(NativeError::Secret(e.to_string())),
        }
    }
}
