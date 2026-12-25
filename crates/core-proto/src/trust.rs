use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;
use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::error::AuthRejectCode;

/// Per-device trust record stored by the Host after pairing.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub struct TrustedDevice {
    #[zeroize(skip)]
    pub device_id: String,
    #[zeroize(skip)]
    pub client_id_pub: [u8; 32],
    pub trust_secret: [u8; 32],
    #[zeroize(skip)]
    pub device_name: String,
    #[zeroize(skip)]
    pub paired_at: u64,
    #[zeroize(skip)]
    pub revoked: bool,
}

impl fmt::Debug for TrustedDevice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TrustedDevice")
            .field("device_id", &self.device_id)
            .field("client_id_pub", &self.client_id_pub)
            .field("trust_secret", &"[REDACTED]")
            .field("device_name", &self.device_name)
            .field("paired_at", &self.paired_at)
            .field("revoked", &self.revoked)
            .finish()
    }
}

/// Host-side registry of paired client devices and revocation state.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustStore {
    devices: BTreeMap<String, TrustedDevice>,
}

impl TrustStore {
    /// Creates an empty trust store.
    pub fn new() -> Self {
        Self {
            devices: BTreeMap::new(),
        }
    }

    /// Inserts or replaces a trusted device record keyed by `device_id`.
    pub fn upsert(&mut self, device: TrustedDevice) {
        self.devices.insert(device.device_id.clone(), device);
    }

    /// Inserts a newly enrolled device or updates an existing non-revoked device ONLY when the
    /// existing record has the exact same `client_id_pub` (the caller must have already verified
    /// the client's Ed25519 signature under `device.client_id_pub`).
    ///
    /// Strictly refuses to overwrite any revoked device or any existing `device_id` bound to a
    /// different Ed25519 public key.
    pub fn enroll_verified(&mut self, device: TrustedDevice) -> Result<(), AuthRejectCode> {
        if let Some(existing) = self.devices.get(&device.device_id) {
            if existing.revoked {
                return Err(AuthRejectCode::DeviceRevoked);
            }
            if !bool::from(existing.client_id_pub.ct_eq(&device.client_id_pub)) {
                return Err(AuthRejectCode::InvalidSignature);
            }
        }
        self.devices.insert(device.device_id.clone(), device);
        Ok(())
    }

    /// Looks up an active (non-revoked) device matching both `device_id` and `client_id_pub`.
    pub fn lookup_active(
        &self,
        device_id: &str,
        client_id_pub: &[u8; 32],
    ) -> Result<&TrustedDevice, AuthRejectCode> {
        let record = self
            .devices
            .get(device_id)
            .ok_or(AuthRejectCode::UnknownDevice)?;
        if record.revoked {
            return Err(AuthRejectCode::DeviceRevoked);
        }
        if !bool::from(record.client_id_pub.ct_eq(client_id_pub)) {
            return Err(AuthRejectCode::InvalidSignature);
        }
        Ok(record)
    }

    /// Marks a device as revoked immediately. Returns `true` if the device existed.
    pub fn revoke(&mut self, device_id: &str) -> bool {
        if let Some(record) = self.devices.get_mut(device_id) {
            record.revoked = true;
            true
        } else {
            false
        }
    }

    /// Re-enables a previously revoked device. Returns `true` if the device existed.
    pub fn unrevoke(&mut self, device_id: &str) -> bool {
        if let Some(record) = self.devices.get_mut(device_id) {
            record.revoked = false;
            true
        } else {
            false
        }
    }

    /// Returns `true` iff `device_id` exists in the trust store and is marked revoked/blocked.
    pub fn is_revoked(&self, device_id: &str) -> bool {
        self.devices.get(device_id).is_some_and(|d| d.revoked)
    }

    /// Removes a device record completely from the store.
    pub fn remove(&mut self, device_id: &str) -> Option<TrustedDevice> {
        self.devices.remove(device_id)
    }

    /// Retrieves a device record regardless of revocation status.
    pub fn get(&self, device_id: &str) -> Option<&TrustedDevice> {
        self.devices.get(device_id)
    }

    /// Lists all device records in deterministic `device_id` order.
    pub fn list(&self) -> Vec<&TrustedDevice> {
        self.devices.values().collect()
    }
}
