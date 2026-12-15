//! The live pointing configuration: what each pad does, per layer.
//!
//! Modes are not compiled into a board. The device holds one
//! [`PointingConfig`], a host reads and replaces it over Rynk, and it is
//! restored from storage at boot. Everything that changes a pad's behavior
//! goes through here, so there is one answer to "why is this pad
//! scrolling?" rather than one per call site.

use core::cell::RefCell;

use embassy_sync::blocking_mutex::Mutex as BlockingMutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::mutex::Mutex;
use rmk_macro::{event, processor};
use rmk_types::pointing::PointingMode;
use rmk_types::protocol::rynk::{
    POINTING_DEVICE_CAPACITY, POINTING_LAYER_OVERRIDE_CAPACITY, PointingConfig, RynkError, SetPointingConfigRequest,
};

use crate::event::{LayerChangeEvent, PointingProcessorEvent, publish_event};
#[cfg(feature = "storage")]
use crate::storage::{StorageItem, store};

/// Requests that pointing processors refresh their runtime configuration.
#[event(channel_size = 1, pubs = 1, subs = 4)]
#[derive(Clone, Copy, Debug)]
pub struct PointingConfigChangeEvent;

/// The live configuration.
static STATE: BlockingMutex<CriticalSectionRawMutex, RefCell<PointingConfig>> =
    BlockingMutex::new(RefCell::new(PointingConfig {
        revision: 0,
        device_count: 0,
        devices: [EMPTY_DEVICE; rmk_types::protocol::rynk::POINTING_DEVICE_CAPACITY],
        override_count: 0,
        overrides: [EMPTY_OVERRIDE; rmk_types::protocol::rynk::POINTING_LAYER_OVERRIDE_CAPACITY],
    }));

/// Serializes `replace` across flash persistence so concurrent writes cannot race on revision.
static REPLACE_LOCK: Mutex<crate::RawMutex, ()> = Mutex::new(());

// `Default` is not const, and a static needs one.
const EMPTY_DEVICE: rmk_types::protocol::rynk::PointingDeviceConfig = rmk_types::protocol::rynk::PointingDeviceConfig {
    device_id: 0,
    mode: rmk_types::pointing::PointingMode::Cursor(rmk_types::pointing::CursorConfig {
        multiplier_x: 1,
        multiplier_y: 1,
        divisor_x: 1,
        divisor_y: 1,
        invert_x: false,
        invert_y: false,
    }),
};

const EMPTY_OVERRIDE: rmk_types::protocol::rynk::PointingLayerOverride =
    rmk_types::protocol::rynk::PointingLayerOverride {
        layer: 0,
        device_id: 0,
        mode: EMPTY_DEVICE.mode,
    };

/// Seed the configuration from storage at boot and point the pads at it.
///
/// `stored` is `None` on a board that was never configured, which leaves
/// every pad alone rather than inventing a policy for it.
pub fn init(stored: Option<&PointingConfig>) {
    if let Some(config) = stored {
        STATE.lock(|cell| *cell.borrow_mut() = *config);
    }
    publish_event(PointingConfigChangeEvent);
}

/// The configuration as the host would read it.
pub fn get() -> PointingConfig {
    STATE.lock(|cell| *cell.borrow())
}

/// Borrow the current configuration without copying the full table onto the stack.
pub(crate) fn with_current<R>(f: impl FnOnce(&PointingConfig) -> R) -> R {
    STATE.lock(|cell| f(&cell.borrow()))
}

/// The configured mode for `device_id` on `layer`, without copying the full table.
pub fn mode_for(device_id: u8, layer: u8) -> Option<PointingMode> {
    STATE.lock(|cell| cell.borrow().mode_for(device_id, layer))
}

/// Replace the configuration from its postcard-encoded [`SetPointingConfigRequest`] bytes,
/// keeping zero copies of the 324-byte [`PointingConfig`] alive across `.await` points.
pub(crate) async fn replace_encoded(payload: &[u8], layers: usize) -> Result<(), RynkError> {
    #[inline(never)]
    fn decode_and_validate(payload: &[u8], layers: usize) -> Result<u16, RynkError> {
        let req: SetPointingConfigRequest = postcard::from_bytes(payload).map_err(|_| RynkError::Malformed)?;
        validate(&req.config, layers)?;
        Ok(req.config.revision)
    }

    #[inline(never)]
    fn decode_with_revision(payload: &[u8], revision: u16) -> PointingConfig {
        let mut config = postcard::from_bytes::<SetPointingConfigRequest>(payload)
            .expect("pointing config payload already validated")
            .config;
        config.revision = revision;
        config
    }

    let expected_revision = decode_and_validate(payload, layers)?;
    {
        let _guard = REPLACE_LOCK.lock().await;
        if expected_revision != STATE.lock(|cell| cell.borrow().revision) {
            return Err(RynkError::Invalid);
        }
        let next_revision = expected_revision.wrapping_add(1);
        #[cfg(feature = "storage")]
        store(StorageItem::PointingConfig(decode_with_revision(payload, next_revision)))
            .await
            .or(Err(RynkError::StorageFault))?;
        let committed = decode_with_revision(payload, next_revision);
        STATE.lock(|cell| *cell.borrow_mut() = committed);
    }
    publish_event(PointingConfigChangeEvent);
    Ok(())
}

/// Replace the configuration, persist it, and re-point the pads.
///
/// The write is refused unless `next.revision` matches what the device
/// holds, so a host editing a stale copy is told to re-read rather than
/// silently discarding someone else's change. A write that cannot be
/// persisted changes nothing, so the host may send it again.
pub async fn replace(mut next: PointingConfig, layers: usize) -> Result<PointingConfig, RynkError> {
    validate(&next, layers)?;
    {
        let _guard = REPLACE_LOCK.lock().await;
        if next.revision != STATE.lock(|cell| cell.borrow().revision) {
            return Err(RynkError::Invalid);
        }
        next.revision = next.revision.wrapping_add(1);
        // Flash first: a write that fails leaves the revision the host retries against.
        #[cfg(feature = "storage")]
        store(StorageItem::PointingConfig(next))
            .await
            .or(Err(RynkError::StorageFault))?;
        STATE.lock(|cell| *cell.borrow_mut() = next);
    }
    publish_event(PointingConfigChangeEvent);
    Ok(next)
}

/// Refuse a configuration the device could not honour as written: counts
/// past capacity, duplicate device or override entries, overrides for
/// undeclared devices or layers, and modes whose numbers cannot work.
fn validate(config: &PointingConfig, layers: usize) -> Result<(), RynkError> {
    if config.device_count as usize > POINTING_DEVICE_CAPACITY
        || config.override_count as usize > POINTING_LAYER_OVERRIDE_CAPACITY
    {
        return Err(RynkError::Invalid);
    }
    let devices = config.devices();
    for (i, device) in devices.iter().enumerate() {
        if devices[..i].iter().any(|d| d.device_id == device.device_id) {
            return Err(RynkError::Invalid);
        }
        validate_mode(&device.mode)?;
    }
    let overrides = config.overrides();
    for (i, entry) in overrides.iter().enumerate() {
        if entry.layer as usize >= layers
            || !devices.iter().any(|d| d.device_id == entry.device_id)
            || overrides[..i]
                .iter()
                .any(|o| o.layer == entry.layer && o.device_id == entry.device_id)
        {
            return Err(RynkError::Invalid);
        }
        validate_mode(&entry.mode)?;
    }
    Ok(())
}

fn validate_mode(mode: &PointingMode) -> Result<(), RynkError> {
    let ok = match mode {
        PointingMode::Caret(caret) => caret.threshold > 0,
        PointingMode::Keypad(keypad) => keypad.threshold_x > 0 && keypad.threshold_y > 0,
        _ => true,
    };
    if ok { Ok(()) } else { Err(RynkError::Invalid) }
}

/// Re-points the pads whenever the active layer changes.
///
/// `LayerChangeEvent` carries the topmost active layer, so releasing a
/// momentary layer key announces the layer underneath and restores the
/// pads without any separate bookkeeping.
#[processor(subscribe = [LayerChangeEvent])]
pub struct PointingLayerModes;

impl PointingLayerModes {
    async fn on_layer_change_event(&mut self, LayerChangeEvent(layer): LayerChangeEvent) {
        STATE.lock(|cell| {
            let config = cell.borrow();
            for device in config.devices() {
                if let Some(mode) = config.mode_for(device.device_id, layer) {
                    publish_event(PointingProcessorEvent {
                        device_id: device.device_id,
                        mode,
                    });
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use rmk_types::pointing::CaretConfig;
    use rmk_types::protocol::rynk::{PointingDeviceConfig, PointingLayerOverride};

    use super::*;

    fn configured(device_count: u8, override_count: u8) -> PointingConfig {
        let mut config = PointingConfig {
            device_count,
            override_count,
            ..Default::default()
        };
        for (i, device) in config.devices.iter_mut().enumerate() {
            device.device_id = i as u8;
        }
        for (i, entry) in config.overrides.iter_mut().enumerate() {
            *entry = PointingLayerOverride {
                layer: (i % 2) as u8,
                device_id: (i / 2) as u8,
                mode: PointingMode::default(),
            };
        }
        config
    }

    #[test]
    fn accepts_a_consistent_configuration() {
        assert_eq!(validate(&configured(2, 4), 2), Ok(()));
    }

    #[test]
    fn rejects_counts_past_capacity() {
        let mut config = configured(1, 0);
        config.device_count = POINTING_DEVICE_CAPACITY as u8 + 1;
        assert_eq!(validate(&config, 2), Err(RynkError::Invalid));
        let mut config = configured(1, 0);
        config.override_count = POINTING_LAYER_OVERRIDE_CAPACITY as u8 + 1;
        assert_eq!(validate(&config, 2), Err(RynkError::Invalid));
    }

    #[test]
    fn rejects_duplicate_devices_and_overrides() {
        let mut config = configured(2, 0);
        config.devices[1].device_id = 0;
        assert_eq!(validate(&config, 2), Err(RynkError::Invalid));
        let mut config = configured(1, 2);
        config.overrides[1] = config.overrides[0];
        assert_eq!(validate(&config, 2), Err(RynkError::Invalid));
    }

    #[test]
    fn rejects_overrides_for_unknown_devices_or_layers() {
        let mut config = configured(1, 1);
        config.overrides[0].device_id = 3;
        assert_eq!(validate(&config, 2), Err(RynkError::Invalid));
        let mut config = configured(1, 1);
        config.overrides[0].layer = 2;
        assert_eq!(validate(&config, 2), Err(RynkError::Invalid));
    }

    #[test]
    fn rejects_non_positive_thresholds() {
        let mut config = configured(1, 0);
        config.devices[0] = PointingDeviceConfig {
            device_id: 0,
            mode: PointingMode::Caret(CaretConfig {
                threshold: 0,
                ..Default::default()
            }),
        };
        assert_eq!(validate(&config, 2), Err(RynkError::Invalid));
    }

    #[test]
    fn rejected_writes_keep_the_revision() {
        crate::test_support::test_block_on(async {
            let before = get();
            let mut config = configured(2, 0);
            config.revision = before.revision;
            config.devices[1].device_id = 0;
            assert_eq!(replace(config, 2).await, Err(RynkError::Invalid));
            assert_eq!(get().revision, before.revision);
        });
    }

    #[test]
    fn replace_encoded_rejects_malformed_and_commits_valid() {
        let mut buf = [0u8; 512];
        let run = async {
            assert_eq!(replace_encoded(&[0xFF; 4], 2).await, Err(RynkError::Malformed));

            let before = with_current(|cfg| *cfg);
            let mut config = configured(1, 0);
            config.revision = before.revision;
            let bytes = postcard::to_slice(&SetPointingConfigRequest { config }, &mut buf).unwrap();
            replace_encoded(bytes, 2).await.unwrap();
            let after = with_current(|cfg| *cfg);
            assert_eq!(after.revision, before.revision.wrapping_add(1));
            assert_eq!(after.device_count, 1);

            // Replaying the same encoded payload now fails the revision check.
            assert_eq!(replace_encoded(bytes, 2).await, Err(RynkError::Invalid));
        };
        #[cfg(feature = "storage")]
        with_storage_task(Flash::new(), run);
        #[cfg(not(feature = "storage"))]
        crate::test_support::test_block_on(run);
    }

    #[cfg(feature = "storage")]
    type Flash = crate::test_support::InMemoryFlash<16_384, 4_096, 1>;

    /// Run `body` against a live storage task over `flash`.
    #[cfg(feature = "storage")]
    fn with_storage_task<T>(flash: Flash, body: impl Future<Output = T>) -> T {
        use embassy_futures::select::{Either, select};

        use crate::core_traits::Runnable;
        use crate::storage::{Storage, async_flash_wrapper};

        crate::test_support::clear_flash_channel();
        crate::test_support::test_block_on(async {
            let mut storage = Box::pin(Storage::new(async_flash_wrapper(flash), &Default::default())).await;
            match select(storage.run(), body).await {
                Either::First(never) => never,
                Either::Second(out) => out,
            }
        })
    }

    /// The largest configuration a host may send goes through the live write
    /// path and comes back at the next boot.
    #[cfg(feature = "storage")]
    #[test]
    fn largest_configuration_survives_a_reboot() {
        use postcard::experimental::max_size::MaxSize;
        use rmk_types::action::KeyAction;
        use rmk_types::keycode::HidKeyCode;
        use rmk_types::pointing::KeypadConfig;

        use crate::keymap::{KeyMap, KeymapData};
        use crate::storage::{Storage, async_flash_wrapper};

        // Every field at its longest encoding, the revision included once it is bumped.
        let mode = PointingMode::Keypad(KeypadConfig {
            threshold_x: i16::MAX,
            threshold_y: i16::MAX,
            keycode_up: HidKeyCode::RGui,
            keycode_down: HidKeyCode::RGui,
            keycode_left: HidKeyCode::RGui,
            keycode_right: HidKeyCode::RGui,
            keycode_tap: HidKeyCode::RGui,
            ..Default::default()
        });
        let largest = PointingConfig {
            revision: u16::MAX - 1,
            device_count: POINTING_DEVICE_CAPACITY as u8,
            devices: core::array::from_fn(|i| PointingDeviceConfig {
                device_id: i as u8,
                mode,
            }),
            override_count: POINTING_LAYER_OVERRIDE_CAPACITY as u8,
            overrides: core::array::from_fn(|i| PointingLayerOverride {
                layer: (i / POINTING_DEVICE_CAPACITY) as u8,
                device_id: (i % POINTING_DEVICE_CAPACITY) as u8,
                mode,
            }),
        };

        let flash = Flash::new();
        let stored = with_storage_task(flash.clone(), async {
            init(Some(&PointingConfig {
                revision: largest.revision,
                ..Default::default()
            }));
            replace(largest, 4).await.unwrap()
        });
        assert_eq!(
            postcard::experimental::serialized_size(&stored).unwrap(),
            PointingConfig::POSTCARD_MAX_SIZE
        );

        crate::test_support::test_block_on(async {
            init(Some(&PointingConfig::default()));
            let mut storage = Box::pin(Storage::new(async_flash_wrapper(flash), &Default::default())).await;
            let mut data = KeymapData::new([[[KeyAction::No]]]);
            let mut behavior = crate::config::BehaviorConfig::default();
            let positional = crate::config::PositionalConfig::<1, 1>::default();
            let _keymap = KeyMap::new_from_storage(&mut data, Some(&mut storage), &mut behavior, &positional).await;
            assert_eq!(get(), stored);
        });
    }

    /// A configuration that never reached flash is not the live one: nothing
    /// is announced, and the host's retry at the same revision lands.
    #[cfg(feature = "storage")]
    #[test]
    fn failed_save_changes_nothing_and_can_be_retried() {
        use crate::event::SubscribableEvent;
        use crate::storage::{StorageKey, StorageValue, read};

        let flash = Flash::new();
        with_storage_task(flash.clone(), async {
            let before = get();
            let next = PointingConfig {
                device_count: 1,
                ..before
            };
            let mut changes = PointingConfigChangeEvent::subscriber();

            flash.fail_writes(true);
            assert_eq!(replace(next, 1).await, Err(RynkError::StorageFault));
            assert_eq!(get(), before);
            assert!(changes.try_next_message_pure().is_none());

            flash.fail_writes(false);
            let stored = replace(next, 1).await.unwrap();
            assert_eq!(stored.revision, before.revision.wrapping_add(1));
            assert!(matches!(
                read(StorageKey::PointingConfig).await,
                Ok(Some(StorageValue::PointingConfig(config))) if config == stored
            ));
        });
    }
}
