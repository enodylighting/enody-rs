//! Bluetooth LE setup: the GATT service a host offers while its setup window
//! is open, and the manufacturer data it advertises.
//!
//! The two characteristics carry the same byte stream as the WiFi API's TCP
//! socket: frames of a big-endian `u16` length and a postcard
//! [`wifi::Request`](crate::wifi::Request) or
//! [`wifi::Response`](crate::wifi::Response). A frame may span writes, and a
//! write may hold the end of one frame and the start of the next.

use crate::Identifier;

/// The setup service, advertised in every window.
pub const BLE_SERVICE: Identifier = Identifier::from_u128(0x43f788c6_af89_4aac_83eb_deb9211a20d9);
/// Client to host bytes, written with response.
pub const BLE_RX: Identifier = Identifier::from_u128(0x520fc165_f3d9_4ad2_8173_7f4a2a19ff81);
/// Host to client bytes, notified.
pub const BLE_TX: Identifier = Identifier::from_u128(0x8ae77f35_110b_4183_9568_3acee7d6d005);
/// The Bluetooth SIG's test company ID, until Enody holds its own.
pub const BLE_COMPANY_ID: u16 = 0xFFFF;
/// Manufacturer data version this module reads and writes.
pub const BLE_ADVERTISEMENT_VERSION: u8 = 1;
/// Length of the manufacturer data after the company ID.
pub const BLE_ADVERTISEMENT_LEN: usize = 4;

const UNPROVISIONED: u8 = 1;

/// What a host says about itself before any session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BleAdvertisement {
    /// The host has no WiFi credentials.
    pub unprovisioned: bool,
    /// The first two bytes of the host's identifier, enough to tell nearby
    /// hosts apart and not enough to name one.
    pub host: [u8; 2],
}

impl BleAdvertisement {
    /// The manufacturer data after the company ID.
    pub fn to_bytes(self) -> [u8; BLE_ADVERTISEMENT_LEN] {
        let flags = if self.unprovisioned { UNPROVISIONED } else { 0 };
        [BLE_ADVERTISEMENT_VERSION, flags, self.host[0], self.host[1]]
    }

    /// Read manufacturer data after the company ID. Returns `None` for
    /// another version or length.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        match bytes {
            &[BLE_ADVERTISEMENT_VERSION, flags, a, b] => Some(Self {
                unprovisioned: flags & UNPROVISIONED != 0,
                host: [a, b],
            }),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;

    #[test]
    fn an_advertisement_reads_back() {
        let advertisement = BleAdvertisement {
            unprovisioned: true,
            host: [0xb7, 0x54],
        };
        let bytes = advertisement.to_bytes();
        assert_eq!(bytes, [1, 1, 0xb7, 0x54]);
        assert_eq!(BleAdvertisement::from_bytes(&bytes), Some(advertisement));
    }

    #[test]
    fn another_version_is_not_read() {
        assert_eq!(BleAdvertisement::from_bytes(&[2, 1, 0, 0]), None);
        assert_eq!(BleAdvertisement::from_bytes(&[1, 1, 0]), None);
    }

    #[test]
    fn the_uuids_are_the_plan_s() {
        assert_eq!(
            BLE_SERVICE.to_string(),
            "43f788c6-af89-4aac-83eb-deb9211a20d9"
        );
    }
}
