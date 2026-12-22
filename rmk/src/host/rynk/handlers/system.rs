//! System handlers — handshake, device identity, reboot, bootloader jump, storage reset.

use rmk_types::constants;
use rmk_types::protocol::rynk::command::{
    BootloaderJump, GetBuildInfo, GetCapabilities, GetDeviceDataDescriptor, GetDeviceDataRecord, GetDeviceInfo,
    GetLockStatus, GetMaintenanceMode, GetVersion, Lock, PeripheralBootloaderJump, Reboot, StorageReset, UnlockPoll,
};
use rmk_types::protocol::rynk::{
    BuildInfo, DeviceCapabilities, DeviceDataDescriptor, DeviceDataRecord, DeviceInfo, LockStatus, MAX_BULK_ITEMS,
    MAX_BULK_KEYS, MaintenanceMode, ProtocolVersion, RYNK_MAX_PAYLOAD_SIZE, RynkError, StorageResetMode,
};

use super::super::{RMK_VERSION, RynkService, truncated};
use super::{Handle, HandleSync};

impl HandleSync<GetVersion> for RynkService<'_> {
    fn handle_sync(&self, _: ()) -> Result<ProtocolVersion, RynkError> {
        Ok(ProtocolVersion::CURRENT)
    }
}

impl HandleSync<GetCapabilities> for RynkService<'_> {
    fn handle_sync(&self, _: ()) -> Result<DeviceCapabilities, RynkError> {
        let (rows, cols, num_layers) = self.ctx.keymap_dimensions();
        Ok(DeviceCapabilities {
            // Layout (live, from the configured keymap)
            num_layers: num_layers as u8,
            num_rows: rows as u8,
            num_cols: cols as u8,

            // Input device limits (compile-time from keyboard.toml)
            num_encoders: self.ctx.num_encoders() as u8,
            max_combos: constants::MAX_COMBOS as u8,
            max_combo_keys: constants::MAX_COMBO_KEYS as u8,
            max_macros: constants::MAX_MACROS as u8,
            macro_space_size: constants::MACRO_SPACE_SIZE as u16,
            macros_writable: cfg!(feature = "storage"),
            max_morses: constants::MAX_MORSES as u8,
            max_patterns_per_key: constants::MAX_PATTERNS_PER_KEY as u8,
            max_forks: constants::MAX_FORKS as u8,

            // Feature flags
            storage_enabled: cfg!(feature = "storage"),
            #[cfg(feature = "lighting")]
            lighting_enabled: self.lighting.is_some(),
            #[cfg(not(feature = "lighting"))]
            lighting_enabled: false,

            // Connectivity
            is_split: cfg!(feature = "split"),
            num_split_peripherals: constants::NUM_SPLIT_PERIPHERALS as u8,
            ble_enabled: cfg!(feature = "_ble"),
            num_ble_profiles: if cfg!(feature = "_ble") {
                constants::NUM_BLE_PROFILES as u8
            } else {
                0
            },
            max_connections: constants::NUM_HOST_LINKS as u8,
            #[cfg(all(feature = "_ble", feature = "dongle"))]
            dongle_profile: Some(crate::ble::profile::DONGLE_PROFILE),
            #[cfg(not(all(feature = "_ble", feature = "dongle")))]
            dongle_profile: None,

            // Protocol limits
            max_payload_size: RYNK_MAX_PAYLOAD_SIZE as u16,
            max_bulk_keys: MAX_BULK_KEYS as u8,
            max_bulk_items: MAX_BULK_ITEMS as u8,
            bulk_transfer_supported: true,
        })
    }
}

impl HandleSync<Reboot> for RynkService<'_> {
    fn handle_sync(&self, _: ()) -> Result<(), RynkError> {
        // Fire-and-forget: synchronous reset never returns on real hardware.
        crate::boot::reboot_keyboard();
        Ok(())
    }
}

impl HandleSync<BootloaderJump> for RynkService<'_> {
    fn handle_sync(&self, _: ()) -> Result<(), RynkError> {
        // Fire-and-forget, same reasoning as `Reboot`.
        crate::boot::jump_to_bootloader();
        Ok(())
    }
}

impl HandleSync<PeripheralBootloaderJump> for RynkService<'_> {
    fn handle_sync(&self, slot: u8) -> Result<(), RynkError> {
        self.peripheral_bootloader.ok_or(RynkError::Unimplemented)?(slot)
    }
}

impl HandleSync<GetMaintenanceMode> for RynkService<'_> {
    fn handle_sync(&self, _: ()) -> Result<MaintenanceMode, RynkError> {
        Ok(MaintenanceMode {
            enabled: crate::state::maintenance_mode_enabled(),
            default_enabled: crate::state::maintenance_mode_default(),
        })
    }
}

impl Handle<StorageReset> for RynkService<'_> {
    async fn handle(&self, mode: StorageResetMode) -> Result<(), RynkError> {
        if mode != StorageResetMode::Full {
            // TODO: Reset required storage range
            return Err(RynkError::Unimplemented);
        }
        self.ctx.reset_storage().await;
        Ok(())
    }
}

fn disabled_lock_status() -> LockStatus {
    LockStatus {
        locked: false,
        unlocking: false,
        remaining_keys: 0,
        key_positions: heapless::Vec::new(),
    }
}

impl HandleSync<GetLockStatus> for RynkService<'_> {
    fn handle_sync(&self, _: ()) -> Result<LockStatus, RynkError> {
        Ok(disabled_lock_status())
    }
}

impl HandleSync<UnlockPoll> for RynkService<'_> {
    fn handle_sync(&self, _: ()) -> Result<LockStatus, RynkError> {
        Ok(disabled_lock_status())
    }
}

impl HandleSync<Lock> for RynkService<'_> {
    fn handle_sync(&self, _: ()) -> Result<(), RynkError> {
        Ok(())
    }
}

impl HandleSync<GetDeviceInfo> for RynkService<'_> {
    fn handle_sync(&self, _: ()) -> Result<DeviceInfo, RynkError> {
        Ok(DeviceInfo {
            rmk_version: RMK_VERSION,
            vendor_id: self.device.vid,
            product_id: self.device.pid,
            manufacturer: truncated(self.device.manufacturer),
            product_name: truncated(self.device.product_name),
            serial_number: self.device.serial_number.clone(),
        })
    }
}

impl HandleSync<GetDeviceDataDescriptor> for RynkService<'_> {
    fn handle_sync(&self, _: ()) -> Result<DeviceDataDescriptor, RynkError> {
        self.device_data
            .as_ref()
            .map(|(descriptor, _)| descriptor.clone())
            .ok_or(RynkError::Unimplemented)
    }
}

impl HandleSync<GetDeviceDataRecord> for RynkService<'_> {
    fn handle_sync(&self, index: u8) -> Result<DeviceDataRecord, RynkError> {
        let (descriptor, record) = self.device_data.as_ref().ok_or(RynkError::Unimplemented)?;
        if index >= descriptor.record_count {
            return Err(RynkError::Invalid);
        }
        record(index).ok_or(RynkError::Invalid)
    }
}

impl HandleSync<GetBuildInfo> for RynkService<'_> {
    fn handle_sync(&self, _: ()) -> Result<BuildInfo, RynkError> {
        Ok(self.build_info.clone())
    }
}
