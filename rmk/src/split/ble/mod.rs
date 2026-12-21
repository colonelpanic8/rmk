pub mod central;
pub mod peripheral;

use postcard::experimental::max_size::MaxSize;
use serde::{Deserialize, Serialize};
use trouble_host::types::gatt_traits::AsGatt;

use super::SplitMessage;
use super::driver::SplitDriverError;

// A peripheral briefly prefers its remembered central before falling back to
// discoverable advertising, so a central that lost or never had the address
// can still find it by payload.
pub(super) const DIRECTED_ADVERTISING_GRACE_MS: u64 = 750;
// While a peripheral's address is known, the central keeps a connection
// request armed so the peripheral's first advertisement after power-on is
// caught immediately. Re-arming on this period picks up refreshed connection
// parameters. A bounded number of misses returns to discovery so corrupt
// storage and replacement hardware cannot strand the split link forever.
pub(super) const KNOWN_PEER_CONNECT_REARM_MS: u64 = 30_000;
pub(super) const KNOWN_PEER_CONNECT_RESCAN_ATTEMPTS: u8 = 2;

// The split service and its characteristics: served by the peripheral, discovered by the central.
pub(crate) const SPLIT_SERVICE_UUID: u128 = 0x4dd5fbaa_18e5_4b07_bf0a_353698659946;
pub(crate) const MESSAGE_TO_CENTRAL_UUID: u128 = 0x0e6313e3_bd0b_45c2_8d2e_37a2e8128bc3;
pub(crate) const MESSAGE_TO_PERIPHERAL_UUID: u128 = 0x4b3514fb_cae4_4d38_a097_3a2a3d1c3b9c;
#[cfg(feature = "custom_message")]
pub(crate) const CUSTOM_TO_CENTRAL_UUID: u128 = 0x5f2a7c14_9b3e_4a51_8d76_2c1e4b8a6f03;
#[cfg(feature = "custom_message")]
pub(crate) const CUSTOM_TO_PERIPHERAL_UUID: u128 = 0x5f2a7c15_9b3e_4a51_8d76_2c1e4b8a6f03;

#[derive(Clone, Debug, Serialize, Deserialize, MaxSize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct PeerAddress {
    pub peer_id: u8,
    pub is_valid: bool,
    pub address: [u8; 6],
}

impl PeerAddress {
    pub(crate) fn new(peer_id: u8, is_valid: bool, address: [u8; 6]) -> Self {
        Self {
            peer_id,
            is_valid,
            address,
        }
    }
}

#[derive(Clone)]
pub(crate) struct GattSplitMessage {
    buf: [u8; SplitMessage::POSTCARD_MAX_SIZE],
    len: usize,
}

impl Default for GattSplitMessage {
    fn default() -> Self {
        Self {
            buf: [0; SplitMessage::POSTCARD_MAX_SIZE],
            len: 0,
        }
    }
}

impl TryFrom<&SplitMessage> for GattSplitMessage {
    type Error = SplitDriverError;

    fn try_from(value: &SplitMessage) -> Result<Self, Self::Error> {
        let mut buf = [0; SplitMessage::POSTCARD_MAX_SIZE];
        let encoded = postcard::to_slice(value, &mut buf).map_err(|e| {
            error!("Postcard serialize split message error: {}", e);
            SplitDriverError::SerializeError
        })?;

        let len = encoded.len();

        Ok(Self { buf, len })
    }
}

impl AsGatt for GattSplitMessage {
    const MIN_SIZE: usize = 0;

    const MAX_SIZE: usize = SplitMessage::POSTCARD_MAX_SIZE;

    fn as_gatt(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}
