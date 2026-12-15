#[cfg(feature = "rynk")]
use core::cell::RefCell;
use core::fmt::Debug;
use core::future::{Future, poll_fn};

use embassy_embedded_hal::adapter::BlockingAsync;
#[cfg(feature = "rynk")]
use embassy_sync::blocking_mutex::Mutex as BlockingMutex;
use embassy_sync::channel::{Channel, TrySendError};
use embassy_sync::mutex::Mutex;
use embassy_sync::signal::Signal;
use embedded_storage::nor_flash::{NorFlash, NorFlashError, NorFlashErrorKind};
use embedded_storage_async::nor_flash::NorFlash as AsyncNorFlash;
#[cfg(feature = "host")]
use rmk_types::auto_mouse::AutoMouseLayerConfig as RuntimeAutoMouseLayerConfig;
#[cfg(feature = "_ble")]
use rmk_types::ble::BleName;
use rmk_types::connection::ConnectionType;
use rmk_types::morse::MorseProfile;
#[cfg(feature = "host")]
use rmk_types::morse::MorseProfileName;
#[cfg(feature = "rynk")]
use rmk_types::protocol::rynk::BehaviorOptions;
#[cfg(feature = "rynk")]
use rmk_types::protocol::rynk::LayerMetadata;
#[cfg(feature = "rynk")]
use rmk_types::protocol::rynk::PointingConfig;
#[cfg(all(feature = "lighting", feature = "rynk"))]
use rmk_types::protocol::rynk::{
    LIGHTING_ADVANCED_CONDITIONAL_SCENE_CHUNK_SIZE, LIGHTING_CONDITIONAL_SCENE_CHUNK_SIZE,
    LIGHTING_EXTENSION_PARAM_CHUNK, LIGHTING_SCENE_CHUNK_SIZE, LightingAdvancedConditionalSceneCell,
    LightingConditionalSceneCell, LightingLayerPolicy, LightingRule, LightingSceneCell,
};
#[cfg(all(feature = "lighting", feature = "rynk"))]
use rmk_types::protocol::rynk::{LIGHTING_EXTENDED_CONDITIONAL_SCENE_CHUNK_SIZE, LightingExtendedConditionalSceneCell};
use rmk_types::unicode::UnicodeMode;
use sequential_storage::Error as SSError;
use sequential_storage::cache::Cache;
use sequential_storage::cache::key_pointers::ArrayKeyPointers;
use sequential_storage::cache::page_pointers::ArrayPagePointers;
use sequential_storage::cache::page_states::CalculatedPageStates;
use sequential_storage::map::{
    Key as MapKey, MapConfig, MapStorage, PostcardValue, SerializationError, Value as MapValue,
};
#[cfg(feature = "host")]
use {
    crate::config::HoldTriggerPositions,
    crate::keyboard::combo::{ComboConfig, PositionComboConfig},
    rmk_types::action::{EncoderAction, KeyAction},
    rmk_types::constants::{KEYMAP_SEGMENT_KEYS, MACRO_CHUNK_SIZE},
    rmk_types::fork::Fork,
    rmk_types::morse::Morse,
};

#[cfg(feature = "_ble")]
use crate::ble::profile::ProfileInfo;
use crate::boot::reboot_keyboard;
use crate::config;
use crate::config::StorageConfig;
#[cfg(all(feature = "_ble", feature = "split"))]
use crate::split::ble::PeerAddress;

#[cfg(all(feature = "lighting", feature = "rynk"))]
pub const LIGHTING_RULE_SHARD_BYTES: usize = 192;

/// An operation request to the `Storage` task.
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub(crate) enum FlashOperationMessage {
    /// Save a [`StorageItem`] to the storage.
    Store(StorageItem),
    /// Save the staged [`PointingConfig`] without carrying 324 bytes in [`FLASH_CHANNEL`].
    #[cfg(feature = "rynk")]
    StorePointingConfig,
    /// Read a stored value by [`StorageKey`].
    Read(StorageKey),
    /// Fully erase and reset the storage.
    Reset,
    /// One shard of the lighting scene table, in wire (stable LED id) form.
    /// Index 0 starts a new generation.
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingSceneShard {
        index: u8,
        cells: heapless::Vec<LightingSceneCell, LIGHTING_SCENE_CHUNK_SIZE>,
    },
    /// Commit the lighting scene table written by the preceding shards:
    /// authoritative cell count and layer policy.
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingSceneCommit { len: u16, policy: LightingLayerPolicy },
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingRuntimeConditionalSceneCommit { len: u16 },
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingRuleShard {
        index: u8,
        rules: heapless::Vec<u8, LIGHTING_RULE_SHARD_BYTES>,
    },
    /// Animated extension-band selection and the selected effect's parameters.
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingExtensionState(LightingExtensionRecord),
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingExtensionOverlay(LightingExtensionOverlayRecord),
    /// Layers that temporarily wake otherwise-disabled lighting.
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingWakeLayers(u64),
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingOutputMode(LightingOutputRecord),
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingExtensionParams(LightingExtensionParamsRecord),
}

// Requests to the storage task, handled in order (FIFO). Each carries the id `REPLY` answers it
// under, `None` when nobody waits. Send through `store`/`store_unchecked`/`read`/`reset`.
static FLASH_CHANNEL: Channel<crate::RawMutex, (FlashOperationMessage, Option<u8>), { crate::FLASH_CHANNEL_SIZE }> =
    Channel::new();
/// The in-flight request's id: the lock hands it out and holds it until the reply arrives,
/// so only one request waits on `REPLY` at a time.
static REQUEST_ID: Mutex<crate::RawMutex, u8> = Mutex::new(0);
/// Storage's reply of a request, `(request id, reply)`.
static REPLY: Signal<crate::RawMutex, (u8, Result<Option<ReadValue>, ()>)> = Signal::new();

/// Staged pointing configuration waiting for `Storage::run` to write it, kept out of
/// [`FLASH_CHANNEL`] so every channel slot does not grow to 324 bytes.
#[cfg(feature = "rynk")]
static STAGED_POINTING_CONFIG: BlockingMutex<crate::RawMutex, RefCell<Option<PointingConfig>>> =
    BlockingMutex::new(RefCell::new(None));
#[cfg(feature = "rynk")]
static POINTING_CONFIG_CONSUMED: Signal<crate::RawMutex, ()> = Signal::new();

/// Send `message` to the storage task and wait for its reply.
/// Not an `async fn`, and no `send` future: either would hold a second copy of `message`.
#[allow(clippy::manual_async_fn)]
fn request(mut message: FlashOperationMessage) -> impl Future<Output = Result<Option<ReadValue>, ()>> {
    async move {
        let mut id = REQUEST_ID.lock().await;
        *id = id.wrapping_add(1);
        loop {
            poll_fn(|cx| FLASH_CHANNEL.poll_ready_to_send(cx)).await;
            match FLASH_CHANNEL.try_send((message, Some(*id))) {
                Ok(()) => break,
                Err(TrySendError::Full((rejected, _))) => message = rejected,
            }
        }
        // A predecessor cancelled after sending leaves its reply in the slot first: skip it by id.
        loop {
            let (replied, reply) = REPLY.wait().await;
            if replied == *id {
                return reply;
            }
        }
    }
}

/// Write `item`, resolving once it has landed on flash.
/// Uses `FutureExt::map` instead of an `async move` wrapper so the inner
/// `request` future is not duplicated in the state machine.
pub(crate) fn store(item: StorageItem) -> impl Future<Output = Result<(), ()>> {
    futures::FutureExt::map(request(FlashOperationMessage::Store(item)), |result| result.map(|_| ()))
}

/// Write `config` via the dedicated staged slot, keeping [`PointingConfig`] out of [`FLASH_CHANNEL`].
#[cfg(feature = "rynk")]
pub(crate) async fn store_pointing_config(config: &PointingConfig) -> Result<(), ()> {
    store_pointing_config_with(|| *config).await
}

/// Write a [`PointingConfig`] produced by `stage` only when ready to enqueue, so callers
/// that can materialize it on demand (e.g. from the Rynk request buffer) keep zero copies
/// of the 324-byte table across `.await` points.
#[cfg(feature = "rynk")]
pub(crate) async fn store_pointing_config_with(stage: impl Fn() -> PointingConfig) -> Result<(), ()> {
    let mut id = REQUEST_ID.lock().await;
    // If a prior caller was cancelled after queuing `StorePointingConfig`, wait until the
    // storage task drains that staged config before staging ours.
    while STAGED_POINTING_CONFIG.lock(|cell| cell.borrow().is_some()) {
        POINTING_CONFIG_CONSUMED.wait().await;
    }
    *id = id.wrapping_add(1);
    loop {
        poll_fn(|cx| FLASH_CHANNEL.poll_ready_to_send(cx)).await;
        POINTING_CONFIG_CONSUMED.reset();
        STAGED_POINTING_CONFIG.lock(|cell| *cell.borrow_mut() = Some(stage()));
        match FLASH_CHANNEL.try_send((FlashOperationMessage::StorePointingConfig, Some(*id))) {
            Ok(()) => break,
            Err(TrySendError::Full(_)) => {
                STAGED_POINTING_CONFIG.lock(|cell| *cell.borrow_mut() = None);
            }
        }
    }
    loop {
        let (replied, reply) = REPLY.wait().await;
        if replied == *id {
            return reply.map(|_| ());
        }
    }
}

/// Write `item` without waiting for the result.
pub(crate) fn store_unchecked(item: StorageItem) -> impl Future<Output = ()> {
    FLASH_CHANNEL.send((FlashOperationMessage::Store(item), None))
}

/// Write `val` by constructing its [`StorageItem`] only when the channel is ready,
/// so the returned future stores `T` across `.await` instead of a full [`StorageItem`].
pub(crate) fn store_unchecked_with<T: Clone>(val: T, build: fn(T) -> StorageItem) -> impl Future<Output = ()> {
    let mut val = Some(val);
    poll_fn(move |cx| loop {
        if FLASH_CHANNEL.poll_ready_to_send(cx).is_pending() {
            return core::task::Poll::Pending;
        }
        let next = val.take().expect("polled after completion");
        match FLASH_CHANNEL.try_send((FlashOperationMessage::Store(build(next.clone())), None)) {
            Ok(()) => return core::task::Poll::Ready(()),
            Err(TrySendError::Full(_)) => val = Some(next),
        }
    })
}

/// Read a stored item.
pub(crate) fn read(key: StorageKey) -> impl Future<Output = Result<Option<StorageValue>, ()>> {
    futures::FutureExt::map(request(FlashOperationMessage::Read(key)), |result| {
        result.map(|value| value.map(ReadValue::into_storage))
    })
}

/// Free slots in the storage task's request queue.
pub(crate) fn free_capacity() -> usize {
    FLASH_CHANNEL.free_capacity()
}

/// Erase everything and reboot. Fire and forget.
pub(crate) fn reset() -> impl Future<Output = ()> {
    FLASH_CHANNEL.send((FlashOperationMessage::Reset, None))
}

/// Queue a lighting storage operation without waiting for the result.
#[cfg(all(feature = "lighting", feature = "rynk"))]
pub(crate) fn send_unchecked(message: FlashOperationMessage) -> impl Future<Output = ()> {
    FLASH_CHANNEL.send((message, None))
}

/// The most one user slot holds. Changing it reframes stored values, but the new
/// commit also changes [`SCHEMA_HASH`], so the next boot reinitializes on its own.
pub const USER_DATA_MAX_SIZE: usize = 16;

/// Persist user-defined `bytes` in board-defined slot `slot`. RMK never looks inside one.
///
/// `Err` when `bytes` is longer than [`USER_DATA_MAX_SIZE`].
pub async fn store_user_data(slot: u8, bytes: &[u8]) -> Result<(), heapless::CapacityError> {
    let data = heapless::Vec::from_slice(bytes)?;
    store_unchecked_with((slot, data), |(slot, data)| StorageItem::UserData { slot, data }).await;
    Ok(())
}

/// Read back slot `slot`, `None` if nothing was ever stored there.
///
/// Answered by the storage task, so it only works once `Storage` is running.
pub async fn read_user_data(slot: u8) -> Option<heapless::Vec<u8, USER_DATA_MAX_SIZE>> {
    match request(FlashOperationMessage::Read(StorageKey::UserData(slot))).await {
        Ok(Some(ReadValue::UserData(data))) => Some(data),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub(crate) enum StorageKey {
    StorageConfig,
    DefaultLayer,
    LayoutOption,
    BehaviorConfig,
    ConnectionType,
    /// One `MACRO_CHUNK_SIZE`-byte piece of the macro buffer, keyed by its index.
    #[cfg(feature = "host")]
    MacroChunk(u8),
    /// The cells of one keymap row from `col`, a multiple of [`KEYMAP_SEGMENT_KEYS`].
    #[cfg(feature = "host")]
    KeymapSegment {
        layer: u8,
        row: u8,
        col: u8,
    },
    #[cfg(feature = "host")]
    Encoder {
        layer: u8,
        idx: u8,
    },
    #[cfg(feature = "host")]
    Combo(u8),
    #[cfg(feature = "host")]
    Fork(u8),
    #[cfg(feature = "host")]
    Morse(u8),
    #[cfg(all(feature = "_ble", feature = "split"))]
    PeerAddress(u8),
    #[cfg(feature = "_ble")]
    ActiveBleProfile,
    #[cfg(feature = "_ble")]
    BondInfo(u8),
    /// A slot the board defines, see [`store_user_data`].
    UserData(u8),
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingSceneTable,
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingSceneShard(u8),
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingRuntimeConditionalSceneTable,
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingRuntimeConditionalSceneShard(u8),
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingExtensionState,
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingExtensionOverlay,
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingRuntimeConditionalSceneTableV2,
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingRuntimeConditionalSceneShardV2(u8),
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingSceneCommit,
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingSceneShardB(u8),
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingRuntimeConditionalSceneCommit,
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingRuntimeConditionalSceneShardB(u8),
    #[cfg(feature = "host")]
    MorseHoldTriggerPositions,
    /// Stored under its own key rather than in `BehaviorConfig`, so a build that
    /// predates the mode keeps the one `keyboard.toml` configured.
    UnicodeMode,
    #[cfg(feature = "rynk")]
    PointingConfig,
    #[cfg(feature = "host")]
    MorseProfile(u8),
    #[cfg(feature = "host")]
    BehaviorOptions,
    #[cfg(feature = "host")]
    AutoMouseLayerConfigs,
    #[cfg(feature = "host")]
    MorseProfileName(u8),
    #[cfg(feature = "_ble")]
    BleName,
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingWakeLayers,
    #[cfg(feature = "rynk")]
    LayerMetadata(u8),
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingRuntimeConditionalSceneTableV3,
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingRuntimeConditionalSceneShardV3(u8),
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingOutputMode,
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingExtensionParams {
        effect: u8,
        offset: u8,
    },
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingRuleShardV4(u8),
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingRuleShardV4B(u8),
    #[cfg(feature = "_ble")]
    AutoSwitchTransport,
}

/// A Storage item is actually a storage (key, value) pair.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug)]
pub(crate) enum StorageItem {
    StorageConfig(u32),
    DefaultLayer(u8),
    LayoutOption(u32),
    BehaviorConfig(BehaviorConfig),
    ConnectionType(ConnectionType),
    #[cfg(feature = "host")]
    MacroChunk {
        idx: u8,
        bytes: [u8; MACRO_CHUNK_SIZE],
    },
    #[cfg(feature = "host")]
    KeymapSegment {
        layer: u8,
        row: u8,
        col: u8,
        actions: heapless::Vec<KeyAction, KEYMAP_SEGMENT_KEYS>,
    },
    #[cfg(feature = "host")]
    Encoder {
        layer: u8,
        idx: u8,
        action: EncoderAction,
    },
    #[cfg(feature = "host")]
    Combo {
        idx: u8,
        config: ComboConfig,
    },
    #[cfg(feature = "host")]
    PositionCombo {
        idx: u8,
        config: PositionComboConfig,
    },
    #[cfg(feature = "host")]
    Fork {
        idx: u8,
        fork: Fork,
    },
    #[cfg(feature = "host")]
    Morse {
        idx: u8,
        morse: Morse,
    },
    #[cfg(all(feature = "_ble", feature = "split"))]
    PeerAddress(PeerAddress),
    #[cfg(feature = "_ble")]
    BondInfo(ProfileInfo),
    #[cfg(feature = "_ble")]
    ActiveBleProfile(u8),
    UserData {
        slot: u8,
        data: heapless::Vec<u8, USER_DATA_MAX_SIZE>,
    },
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingSceneTable(LightingSceneTableRecord),
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingSceneShard {
        generation: LightingGeneration,
        index: u8,
        cells: heapless::Vec<LightingSceneCell, LIGHTING_SCENE_CHUNK_SIZE>,
    },
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingRuntimeConditionalSceneTable(u16),
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingExtensionState(LightingExtensionRecord),
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingExtensionOverlay(LightingExtensionOverlayRecord),
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingRuntimeConditionalSceneTableV2(u16),
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingRuntimeConditionalSceneShard {
        generation: LightingGeneration,
        index: u8,
        cells: heapless::Vec<LightingAdvancedConditionalSceneCell, LIGHTING_ADVANCED_CONDITIONAL_SCENE_CHUNK_SIZE>,
    },
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingRuntimeConditionalSceneTableV3(u16),
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingSceneCommit(LightingSceneCommitRecord),
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingRuntimeConditionalSceneCommit(LightingRuntimeConditionalSceneCommitRecord),
    #[cfg(feature = "host")]
    MorseHoldTriggerPositions(HoldTriggerPositions),
    // Input method `Action::Unicode` types codepoints through
    UnicodeMode(UnicodeMode),
    #[cfg(feature = "host")]
    MorseProfile {
        idx: u8,
        profile: MorseProfile,
    },
    #[cfg(feature = "host")]
    BehaviorOptions(StoredBehaviorOptions),
    #[cfg(feature = "host")]
    AutoMouseLayerConfigs(heapless::Vec<RuntimeAutoMouseLayerConfig, { crate::MAX_AUTO_MOUSE_LAYERS }>),
    #[cfg(feature = "host")]
    MorseProfileName {
        idx: u8,
        name: MorseProfileName,
    },
    #[cfg(feature = "_ble")]
    BleName(BleName),
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingWakeLayers(u64),
    #[cfg(feature = "rynk")]
    LayerMetadata {
        layer: u8,
        metadata: LayerMetadata,
    },
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingOutputMode(LightingOutputRecord),
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingExtensionParams(LightingExtensionParamsRecord),
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingRuleShard {
        generation: LightingGeneration,
        index: u8,
        rules: heapless::Vec<u8, LIGHTING_RULE_SHARD_BYTES>,
    },
    #[cfg(feature = "_ble")]
    AutoSwitchTransport(bool),
}

impl StorageItem {
    fn split(self) -> (StorageKey, StorageValue) {
        match self {
            Self::StorageConfig(v) => (StorageKey::StorageConfig, StorageValue::StorageConfig(v)),
            Self::DefaultLayer(v) => (StorageKey::DefaultLayer, StorageValue::DefaultLayer(v)),
            Self::LayoutOption(v) => (StorageKey::LayoutOption, StorageValue::LayoutOption(v)),
            Self::BehaviorConfig(v) => (StorageKey::BehaviorConfig, StorageValue::BehaviorConfig(v)),
            Self::ConnectionType(v) => (StorageKey::ConnectionType, StorageValue::ConnectionType(v)),
            #[cfg(feature = "host")]
            Self::MacroChunk { idx, bytes } => (StorageKey::MacroChunk(idx), StorageValue::MacroChunk(bytes)),
            #[cfg(feature = "host")]
            Self::KeymapSegment {
                layer,
                row,
                col,
                actions,
            } => (
                StorageKey::KeymapSegment { layer, row, col },
                StorageValue::KeymapSegment(actions),
            ),
            #[cfg(feature = "host")]
            Self::Encoder { layer, idx, action } => {
                (StorageKey::Encoder { layer, idx }, StorageValue::EncoderAction(action))
            }
            #[cfg(feature = "host")]
            Self::PositionCombo { idx, config } => (StorageKey::Combo(idx), StorageValue::PositionCombo(config)),
            #[cfg(feature = "host")]
            Self::Combo { idx, config } => (StorageKey::Combo(idx), StorageValue::Combo(config)),
            #[cfg(feature = "host")]
            Self::Fork { idx, fork } => (StorageKey::Fork(idx), StorageValue::Fork(fork)),
            #[cfg(feature = "host")]
            Self::Morse { idx, morse } => (StorageKey::Morse(idx), StorageValue::Morse(morse)),
            #[cfg(all(feature = "_ble", feature = "split"))]
            Self::PeerAddress(v) => (StorageKey::PeerAddress(v.peer_id), StorageValue::PeerAddress(v)),
            #[cfg(feature = "_ble")]
            Self::BondInfo(v) => (StorageKey::BondInfo(v.profile), StorageValue::BondInfo(v)),
            #[cfg(feature = "_ble")]
            Self::ActiveBleProfile(v) => (StorageKey::ActiveBleProfile, StorageValue::ActiveBleProfile(v)),
            #[cfg(feature = "_ble")]
            Self::BleName(v) => (StorageKey::BleName, StorageValue::BleName(v)),
            #[cfg(all(feature = "lighting", feature = "rynk"))]
            Self::LightingWakeLayers(v) => (StorageKey::LightingWakeLayers, StorageValue::LightingWakeLayers(v)),
            #[cfg(feature = "rynk")]
            Self::LayerMetadata { layer, metadata } => {
                (StorageKey::LayerMetadata(layer), StorageValue::LayerMetadata(metadata))
            }
            #[cfg(feature = "_ble")]
            Self::AutoSwitchTransport(v) => (StorageKey::AutoSwitchTransport, StorageValue::AutoSwitchTransport(v)),
            Self::UserData { slot, data } => (StorageKey::UserData(slot), StorageValue::UserData(data)),
            #[cfg(all(feature = "lighting", feature = "rynk"))]
            Self::LightingSceneTable(v) => (StorageKey::LightingSceneTable, StorageValue::LightingSceneTable(v)),
            #[cfg(all(feature = "lighting", feature = "rynk"))]
            Self::LightingSceneShard {
                generation,
                index,
                cells,
            } => (
                generation.scene_shard_key(index),
                StorageValue::LightingSceneShard(cells),
            ),
            #[cfg(all(feature = "lighting", feature = "rynk"))]
            Self::LightingRuntimeConditionalSceneTable(v) => (
                StorageKey::LightingRuntimeConditionalSceneTable,
                StorageValue::LightingRuntimeConditionalSceneTable(v),
            ),
            #[cfg(all(feature = "lighting", feature = "rynk"))]
            Self::LightingExtensionState(v) => (
                StorageKey::LightingExtensionState,
                StorageValue::LightingExtensionState(v),
            ),
            #[cfg(all(feature = "lighting", feature = "rynk"))]
            Self::LightingExtensionOverlay(v) => (
                StorageKey::LightingExtensionOverlay,
                StorageValue::LightingExtensionOverlay(v),
            ),
            #[cfg(all(feature = "lighting", feature = "rynk"))]
            Self::LightingRuntimeConditionalSceneTableV2(v) => (
                StorageKey::LightingRuntimeConditionalSceneTableV2,
                StorageValue::LightingRuntimeConditionalSceneTableV2(v),
            ),
            #[cfg(all(feature = "lighting", feature = "rynk"))]
            Self::LightingRuntimeConditionalSceneShard {
                generation,
                index,
                cells,
            } => (
                generation.runtime_conditional_shard_key(index),
                StorageValue::LightingRuntimeConditionalSceneShardV3(cells),
            ),
            #[cfg(all(feature = "lighting", feature = "rynk"))]
            Self::LightingRuntimeConditionalSceneTableV3(v) => (
                StorageKey::LightingRuntimeConditionalSceneTableV3,
                StorageValue::LightingRuntimeConditionalSceneTableV3(v),
            ),
            #[cfg(all(feature = "lighting", feature = "rynk"))]
            Self::LightingSceneCommit(v) => (StorageKey::LightingSceneCommit, StorageValue::LightingSceneCommit(v)),
            #[cfg(all(feature = "lighting", feature = "rynk"))]
            Self::LightingRuntimeConditionalSceneCommit(v) => (
                StorageKey::LightingRuntimeConditionalSceneCommit,
                StorageValue::LightingRuntimeConditionalSceneCommit(v),
            ),
            #[cfg(feature = "host")]
            Self::MorseHoldTriggerPositions(v) => (
                StorageKey::MorseHoldTriggerPositions,
                StorageValue::MorseHoldTriggerPositions(v),
            ),
            Self::UnicodeMode(v) => (StorageKey::UnicodeMode, StorageValue::UnicodeMode(v)),
            #[cfg(feature = "host")]
            Self::MorseProfile { idx, profile } => (StorageKey::MorseProfile(idx), StorageValue::MorseProfile(profile)),
            #[cfg(feature = "host")]
            Self::BehaviorOptions(v) => (StorageKey::BehaviorOptions, StorageValue::BehaviorOptions(v)),
            #[cfg(feature = "host")]
            Self::AutoMouseLayerConfigs(v) => (
                StorageKey::AutoMouseLayerConfigs,
                StorageValue::AutoMouseLayerConfigs(v),
            ),
            #[cfg(feature = "host")]
            Self::MorseProfileName { idx, name } => {
                (StorageKey::MorseProfileName(idx), StorageValue::MorseProfileName(name))
            }
            #[cfg(all(feature = "lighting", feature = "rynk"))]
            Self::LightingOutputMode(v) => (StorageKey::LightingOutputMode, StorageValue::LightingOutputMode(v)),
            #[cfg(all(feature = "lighting", feature = "rynk"))]
            Self::LightingExtensionParams(v) => (
                StorageKey::LightingExtensionParams {
                    effect: v.effect,
                    offset: v.offset,
                },
                StorageValue::LightingExtensionParams(v),
            ),
            #[cfg(all(feature = "lighting", feature = "rynk"))]
            Self::LightingRuleShard {
                generation,
                index,
                rules,
            } => (
                generation.rule_shard_key(index),
                StorageValue::LightingRuleShardV4(rules),
            ),
        }
    }
}

impl MapKey for StorageKey {
    fn serialize_into(&self, buffer: &mut [u8]) -> Result<usize, SerializationError> {
        postcard::to_slice(self, buffer)
            .map(|used| used.len())
            .map_err(Into::into)
    }

    fn deserialize_from(buffer: &[u8]) -> Result<(Self, usize), SerializationError> {
        let (key, rest): (Self, &[u8]) = postcard::take_from_bytes(buffer).map_err(SerializationError::from)?;
        Ok((key, buffer.len() - rest.len()))
    }

    fn get_len(buffer: &[u8]) -> Result<usize, SerializationError> {
        Self::deserialize_from(buffer).map(|(_, len)| len)
    }
}

#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) enum StorageValue {
    /// The [`SCHEMA_HASH`] of the firmware that wrote this storage.
    StorageConfig(u32),
    DefaultLayer(u8),
    LayoutOption(u32),
    BehaviorConfig(BehaviorConfig),
    ConnectionType(ConnectionType),
    #[cfg(feature = "host")]
    MacroChunk([u8; MACRO_CHUNK_SIZE]),
    #[cfg(feature = "host")]
    KeymapSegment(heapless::Vec<KeyAction, KEYMAP_SEGMENT_KEYS>),
    #[cfg(feature = "host")]
    EncoderAction(EncoderAction),
    #[cfg(feature = "host")]
    Combo(ComboConfig),
    #[cfg(feature = "host")]
    Fork(Fork),
    #[cfg(feature = "host")]
    Morse(Morse),
    #[cfg(all(feature = "_ble", feature = "split"))]
    PeerAddress(PeerAddress),
    #[cfg(feature = "_ble")]
    BondInfo(ProfileInfo),
    #[cfg(feature = "_ble")]
    ActiveBleProfile(u8),
    UserData(heapless::Vec<u8, USER_DATA_MAX_SIZE>),
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingSceneTable(LightingSceneTableRecord),
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingSceneShard(heapless::Vec<LightingSceneCell, LIGHTING_SCENE_CHUNK_SIZE>),
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingRuntimeConditionalSceneTable(u16),
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingRuntimeConditionalSceneShard(
        heapless::Vec<LightingConditionalSceneCell, LIGHTING_CONDITIONAL_SCENE_CHUNK_SIZE>,
    ),
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingExtensionState(LightingExtensionRecord),
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingExtensionOverlay(LightingExtensionOverlayRecord),
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingRuntimeConditionalSceneTableV2(u16),
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingRuntimeConditionalSceneShardV2(
        heapless::Vec<LightingExtendedConditionalSceneCell, LIGHTING_EXTENDED_CONDITIONAL_SCENE_CHUNK_SIZE>,
    ),
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingSceneCommit(LightingSceneCommitRecord),
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingRuntimeConditionalSceneCommit(LightingRuntimeConditionalSceneCommitRecord),
    #[cfg(feature = "host")]
    MorseHoldTriggerPositions(HoldTriggerPositions),
    UnicodeMode(UnicodeMode),
    #[cfg(feature = "rynk")]
    PointingConfig(PointingConfig),
    #[cfg(feature = "host")]
    MorseProfile(MorseProfile),
    #[cfg(feature = "host")]
    BehaviorOptions(StoredBehaviorOptions),
    #[cfg(feature = "host")]
    AutoMouseLayerConfigs(heapless::Vec<RuntimeAutoMouseLayerConfig, { crate::MAX_AUTO_MOUSE_LAYERS }>),
    #[cfg(feature = "host")]
    MorseProfileName(MorseProfileName),
    #[cfg(feature = "_ble")]
    BleName(BleName),
    /// Appended to preserve every existing postcard enum discriminant.
    #[cfg(feature = "host")]
    PositionCombo(PositionComboConfig),
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingWakeLayers(u64),
    #[cfg(feature = "rynk")]
    LayerMetadata(LayerMetadata),
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingRuntimeConditionalSceneTableV3(u16),
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingRuntimeConditionalSceneShardV3(
        heapless::Vec<LightingAdvancedConditionalSceneCell, LIGHTING_ADVANCED_CONDITIONAL_SCENE_CHUNK_SIZE>,
    ),
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingOutputMode(LightingOutputRecord),
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingExtensionParams(LightingExtensionParamsRecord),
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    LightingRuleShardV4(heapless::Vec<u8, LIGHTING_RULE_SHARD_BYTES>),
    #[cfg(feature = "_ble")]
    AutoSwitchTransport(bool),
}

impl<'a> PostcardValue<'a> for StorageValue {}

/// Wire-compatible proxy for `StorageValue::StorageConfig(u32)` (variant tag 0) so
/// `Storage::new` does not hold a full `StorageValue` across `.await` points.
struct SchemaConfigValue(u32);

impl<'a> MapValue<'a> for SchemaConfigValue {
    fn serialize_into(&self, buffer: &mut [u8]) -> Result<usize, SerializationError> {
        if buffer.is_empty() {
            return Err(SerializationError::BufferTooSmall);
        }
        buffer[0] = 0;
        let used = postcard::to_slice(&self.0, &mut buffer[1..])
            .map(|slice| slice.len())
            .map_err(SerializationError::from)?;
        Ok(1 + used)
    }

    fn deserialize_from(buffer: &'a [u8]) -> Result<(Self, usize), SerializationError> {
        let (&tag, rest) = buffer.split_first().ok_or(SerializationError::InvalidFormat)?;
        if tag != 0 {
            return Err(SerializationError::InvalidFormat);
        }
        let (hash, tail): (u32, &[u8]) = postcard::take_from_bytes(rest).map_err(SerializationError::from)?;
        Ok((Self(hash), buffer.len() - tail.len()))
    }
}

/// Pre-encoded storage value bytes so shard writers can store an empty legacy shard
/// without keeping a full [`StorageValue`] live across `.await` alongside the incoming shard.
#[cfg(all(feature = "lighting", feature = "rynk"))]
struct RawValueBytes<const N: usize> {
    bytes: [u8; N],
    len: u8,
}

#[cfg(all(feature = "lighting", feature = "rynk"))]
impl<const N: usize> RawValueBytes<N> {
    fn encode(value: &StorageValue) -> Self {
        let mut bytes = [0u8; N];
        let len = MapValue::serialize_into(value, &mut bytes).expect("encoded storage value fits") as u8;
        Self { bytes, len }
    }
}

#[cfg(all(feature = "lighting", feature = "rynk"))]
impl<'a, const N: usize> MapValue<'a> for RawValueBytes<N> {
    fn serialize_into(&self, buffer: &mut [u8]) -> Result<usize, SerializationError> {
        let len = usize::from(self.len);
        if buffer.len() < len {
            return Err(SerializationError::BufferTooSmall);
        }
        buffer[..len].copy_from_slice(&self.bytes[..len]);
        Ok(len)
    }

    fn deserialize_from(_buffer: &'a [u8]) -> Result<(Self, usize), SerializationError> {
        Err(SerializationError::InvalidFormat)
    }
}

#[cfg(all(feature = "lighting", feature = "rynk"))]
#[inline(never)]
fn empty_v3_conditional_shard_bytes() -> RawValueBytes<4> {
    RawValueBytes::encode(&StorageValue::LightingRuntimeConditionalSceneShardV3(
        heapless::Vec::new(),
    ))
}

#[cfg(all(feature = "lighting", feature = "rynk"))]
#[inline(never)]
fn empty_v4_rule_shard_bytes() -> RawValueBytes<4> {
    RawValueBytes::encode(&StorageValue::LightingRuleShardV4(heapless::Vec::new()))
}

/// Subset of [`StorageValue`] that tasks fetch via [`read`], keeping [`REPLY`] small in `.bss`.
#[derive(Clone, Debug)]
enum ReadValue {
    StorageConfig(u32),
    ConnectionType(ConnectionType),
    #[cfg(all(feature = "_ble", feature = "split"))]
    PeerAddress(PeerAddress),
    #[cfg(feature = "_ble")]
    BondInfo(ProfileInfo),
    #[cfg(feature = "_ble")]
    ActiveBleProfile(u8),
    #[cfg(feature = "_ble")]
    BleName(BleName),
    #[cfg(feature = "_ble")]
    AutoSwitchTransport(bool),
    UserData(heapless::Vec<u8, USER_DATA_MAX_SIZE>),
    #[cfg(feature = "rynk")]
    LayerMetadata(LayerMetadata),
}

impl ReadValue {
    fn try_from_storage(value: StorageValue) -> Option<Self> {
        match value {
            StorageValue::StorageConfig(v) => Some(Self::StorageConfig(v)),
            StorageValue::ConnectionType(v) => Some(Self::ConnectionType(v)),
            #[cfg(all(feature = "_ble", feature = "split"))]
            StorageValue::PeerAddress(v) => Some(Self::PeerAddress(v)),
            #[cfg(feature = "_ble")]
            StorageValue::BondInfo(v) => Some(Self::BondInfo(v)),
            #[cfg(feature = "_ble")]
            StorageValue::ActiveBleProfile(v) => Some(Self::ActiveBleProfile(v)),
            #[cfg(feature = "_ble")]
            StorageValue::BleName(v) => Some(Self::BleName(v)),
            #[cfg(feature = "_ble")]
            StorageValue::AutoSwitchTransport(v) => Some(Self::AutoSwitchTransport(v)),
            StorageValue::UserData(v) => Some(Self::UserData(v)),
            #[cfg(feature = "rynk")]
            StorageValue::LayerMetadata(v) => Some(Self::LayerMetadata(v)),
            _ => None,
        }
    }

    fn into_storage(self) -> StorageValue {
        match self {
            Self::StorageConfig(v) => StorageValue::StorageConfig(v),
            Self::ConnectionType(v) => StorageValue::ConnectionType(v),
            #[cfg(all(feature = "_ble", feature = "split"))]
            Self::PeerAddress(v) => StorageValue::PeerAddress(v),
            #[cfg(feature = "_ble")]
            Self::BondInfo(v) => StorageValue::BondInfo(v),
            #[cfg(feature = "_ble")]
            Self::ActiveBleProfile(v) => StorageValue::ActiveBleProfile(v),
            #[cfg(feature = "_ble")]
            Self::BleName(v) => StorageValue::BleName(v),
            #[cfg(feature = "_ble")]
            Self::AutoSwitchTransport(v) => StorageValue::AutoSwitchTransport(v),
            Self::UserData(v) => StorageValue::UserData(v),
            #[cfg(feature = "rynk")]
            Self::LayerMetadata(v) => StorageValue::LayerMetadata(v),
        }
    }
}

/// The lights' output mode, and with `lighting_persist_brightness` their output
/// brightness, as a host or a lighting key last left them.
#[cfg(all(feature = "lighting", feature = "rynk"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct LightingOutputRecord {
    pub mode: rmk_types::protocol::rynk::LightingOutputMode,
    #[cfg(feature = "lighting_persist_brightness")]
    pub brightness: u8,
}

#[cfg(all(feature = "lighting", feature = "rynk"))]
impl LightingOutputRecord {
    /// The stored brightness, `None` when this build does not persist it.
    pub const fn brightness(&self) -> Option<u8> {
        #[cfg(feature = "lighting_persist_brightness")]
        return Some(self.brightness);
        #[cfg(not(feature = "lighting_persist_brightness"))]
        None
    }
}

/// Persisted animated-extension selection, plus the parameter values of the
/// effect it names. Only the selected effect's parameters are kept: they are
/// what a reboot has to reproduce, and a fixed-size record keeps the write
/// cost of a single flash entry predictable.
///
/// Every index here is validated against the running firmware before it is
/// applied. Effect and palette lists are compiled in, so inserting one effect
/// shifts every later index; a record written by an older build would
/// otherwise resurrect a selection that now names something else.
#[cfg(all(feature = "lighting", feature = "rynk"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct LightingExtensionRecord {
    pub effect: u8,
    pub palette: u8,
    pub value: u8,
    pub speed: u8,
    /// Valid entries in `params`; the remainder is padding.
    pub param_len: u8,
    pub params: [u8; LIGHTING_EXTENSION_PARAM_CHUNK],
}

#[cfg(all(feature = "lighting", feature = "rynk"))]
impl LightingExtensionRecord {
    /// The parameter values that belong to [`Self::effect`].
    pub fn params(&self) -> &[u8] {
        &self.params[..(self.param_len as usize).min(LIGHTING_EXTENSION_PARAM_CHUNK)]
    }
}

/// One parameter page, including effects that are not currently selected.
#[cfg(all(feature = "lighting", feature = "rynk"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct LightingExtensionParamsRecord {
    pub effect: u8,
    pub offset: u8,
    pub len: u8,
    pub values: [u8; LIGHTING_EXTENSION_PARAM_CHUNK],
}

/// Persisted optional second effect and the parameter row it uses. This is a
/// separate key so the established primary-extension record remains readable
/// across firmware upgrades.
#[cfg(all(feature = "lighting", feature = "rynk"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct LightingExtensionOverlayRecord {
    pub effect: Option<u8>,
    pub param_len: u8,
    pub params: [u8; LIGHTING_EXTENSION_PARAM_CHUNK],
}

#[cfg(all(feature = "lighting", feature = "rynk"))]
impl LightingExtensionOverlayRecord {
    pub fn params(&self) -> &[u8] {
        &self.params[..(self.param_len as usize).min(LIGHTING_EXTENSION_PARAM_CHUNK)]
    }
}

/// Persisted lighting scene-table header. Shards beyond `len` are stale
/// leftovers from a larger previous table and are ignored at load.
#[cfg(all(feature = "lighting", feature = "rynk"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub(crate) struct LightingSceneTableRecord {
    pub(crate) len: u16,
    pub(crate) policy: LightingLayerPolicy,
}

/// Which of two shard key sets a lighting table generation occupies.
///
/// A rewrite lands in the generation the commit record does not name, then
/// the commit record moves. Boot reads only the committed generation, so a
/// rewrite cut short by power loss leaves the previous table intact instead
/// of a mix of old and new shards. Generation A is the original key set, so
/// tables written before commit records existed load as A.
#[cfg(all(feature = "lighting", feature = "rynk"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub(crate) enum LightingGeneration {
    A,
    B,
}

#[cfg(all(feature = "lighting", feature = "rynk"))]
impl LightingGeneration {
    const fn alternate(self) -> Self {
        match self {
            Self::A => Self::B,
            Self::B => Self::A,
        }
    }

    const fn scene_shard_key(self, index: u8) -> StorageKey {
        match self {
            Self::A => StorageKey::LightingSceneShard(index),
            Self::B => StorageKey::LightingSceneShardB(index),
        }
    }

    const fn runtime_conditional_shard_key(self, index: u8) -> StorageKey {
        match self {
            Self::A => StorageKey::LightingRuntimeConditionalSceneShardV3(index),
            Self::B => StorageKey::LightingRuntimeConditionalSceneShardB(index),
        }
    }

    const fn rule_shard_key(self, index: u8) -> StorageKey {
        match self {
            Self::A => StorageKey::LightingRuleShardV4(index),
            Self::B => StorageKey::LightingRuleShardV4B(index),
        }
    }
}

#[cfg(all(feature = "lighting", feature = "rynk"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub(crate) struct LightingSceneCommitRecord {
    pub(crate) generation: LightingGeneration,
    pub(crate) len: u16,
    pub(crate) policy: LightingLayerPolicy,
    pub(crate) digest: u32,
}

#[cfg(all(feature = "lighting", feature = "rynk"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub(crate) struct LightingRuntimeConditionalSceneCommitRecord {
    pub(crate) generation: LightingGeneration,
    pub(crate) len: u16,
    pub(crate) digest: u32,
}

/// FNV-1a over the postcard encoding of each cell, in table order. It tells a
/// committed generation's shards from a stale or torn set without buffering.
#[cfg(all(feature = "lighting", feature = "rynk"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LightingTableDigest(u32);

#[cfg(all(feature = "lighting", feature = "rynk"))]
impl LightingTableDigest {
    const fn new() -> Self {
        Self(FNV_OFFSET)
    }

    fn fold<T: serde::Serialize>(&mut self, cell: &T) {
        if let Ok(digest) = postcard::serialize_with_flavor(cell, *self) {
            *self = digest;
        }
    }

    fn fold_bytes(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.0 = (self.0 ^ *byte as u32).wrapping_mul(0x0100_0193);
        }
    }

    const fn value(self) -> u32 {
        self.0
    }
}

#[cfg(all(feature = "lighting", feature = "rynk"))]
impl postcard::ser_flavors::Flavor for LightingTableDigest {
    type Output = Self;

    fn try_push(&mut self, data: u8) -> postcard::Result<()> {
        self.0 = fnv_hash(self.0, &[data]);
        Ok(())
    }

    fn finalize(self) -> postcard::Result<Self> {
        Ok(self)
    }
}

/// One in-progress table rewrite on the storage task: the generation its
/// shards go to and the digest of the cells written so far.
#[cfg(all(feature = "lighting", feature = "rynk"))]
#[derive(Clone, Copy, Debug)]
pub(crate) struct LightingTableWrite {
    generation: Option<LightingGeneration>,
    digest: LightingTableDigest,
}

#[cfg(all(feature = "lighting", feature = "rynk"))]
impl LightingTableWrite {
    pub(crate) const fn new() -> Self {
        Self {
            generation: None,
            digest: LightingTableDigest::new(),
        }
    }

    fn begin(&mut self, generation: LightingGeneration) {
        self.generation = Some(generation);
        self.digest = LightingTableDigest::new();
    }

    fn fold<T: serde::Serialize>(&mut self, cells: &[T]) {
        for cell in cells {
            self.digest.fold(cell);
        }
    }

    fn fold_bytes(&mut self, bytes: &[u8]) {
        self.digest.fold_bytes(bytes);
    }

    fn finish(&mut self, fallback: LightingGeneration) -> (LightingGeneration, u32) {
        let generation = self.generation.take().unwrap_or(fallback);
        let digest = self.digest.value();
        self.digest = LightingTableDigest::new();
        (generation, digest)
    }
}

#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub(crate) struct BehaviorConfig {
    // Timeouts and intervals are stored as milliseconds.
    pub(crate) prior_idle_time: u16,
    pub(crate) morse_default_profile: MorseProfile,
    pub(crate) combo_timeout: u16,
    pub(crate) one_shot_timeout: u16,
    pub(crate) tap_interval: u16,
    // macOS treats capslock specially, so tapping it needs its own interval
    pub(crate) tap_capslock_interval: u16,
}

impl From<&config::BehaviorConfig> for BehaviorConfig {
    fn from(behavior: &config::BehaviorConfig) -> Self {
        // default_layer persists under its own key (restored in `read_layout`), not here.
        Self {
            prior_idle_time: behavior.morse.prior_idle_time.as_millis() as u16,
            morse_default_profile: behavior.morse.default_profile,
            combo_timeout: behavior.combo.timeout.as_millis() as u16,
            one_shot_timeout: behavior.one_shot.timeout.as_millis() as u16,
            tap_interval: behavior.tap.tap_interval,
            tap_capslock_interval: behavior.tap.tap_capslock_interval,
        }
    }
}

/// The behavior settings added after [`BehaviorConfig`], kept as their own item so that
/// one keeps its postcard layout.
#[cfg(feature = "host")]
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub(crate) struct StoredBehaviorOptions {
    pub(crate) tri_layer: Option<[u8; 3]>,
    pub(crate) combo_prior_idle_ms: Option<u16>,
    pub(crate) oneshot_activate_on_keypress: bool,
    pub(crate) oneshot_quick_release: bool,
    pub(crate) morse_enable_flow_tap: bool,
}

#[cfg(feature = "rynk")]
impl From<BehaviorOptions> for StoredBehaviorOptions {
    fn from(options: BehaviorOptions) -> Self {
        Self {
            tri_layer: options.tri_layer,
            combo_prior_idle_ms: options.combo_prior_idle_ms,
            oneshot_activate_on_keypress: options.oneshot_activate_on_keypress,
            oneshot_quick_release: options.oneshot_quick_release,
            morse_enable_flow_tap: options.morse_enable_flow_tap,
        }
    }
}

#[cfg(feature = "host")]
impl From<&config::BehaviorConfig> for StoredBehaviorOptions {
    fn from(behavior: &config::BehaviorConfig) -> Self {
        Self {
            tri_layer: behavior.tri_layer,
            combo_prior_idle_ms: behavior
                .combo
                .prior_idle_time
                .map(|duration| duration.as_millis() as u16),
            oneshot_activate_on_keypress: behavior.one_shot_modifiers.activate_on_keypress,
            oneshot_quick_release: behavior.one_shot_modifiers.quick_release,
            morse_enable_flow_tap: behavior.morse.enable_flow_tap,
        }
    }
}

/// The auto mouse layer table a host last wrote, or the compiled one until then.
#[cfg(feature = "host")]
fn auto_mouse_layer_configs(
    behavior: &config::BehaviorConfig,
) -> heapless::Vec<RuntimeAutoMouseLayerConfig, { crate::MAX_AUTO_MOUSE_LAYERS }> {
    if let Some(configs) = &behavior.runtime_auto_mouse_layer {
        return configs.clone();
    }
    behavior
        .auto_mouse_layer
        .iter()
        .map(|config| RuntimeAutoMouseLayerConfig {
            device_id: config.device_id,
            target_layer: config.target_layer,
            timeout_ms: config.timeout.as_millis() as u32,
            threshold: config.threshold,
            deactivate_on_key: config.deactivate_on_key,
            extra_mouse_keys: config.extra_mouse_keys.iter().copied().collect(),
            reset_timeout_on_key: config.reset_timeout_on_key,
        })
        .collect()
}

pub fn async_flash_wrapper<F: NorFlash>(flash: F) -> BlockingAsync<F> {
    embassy_embedded_hal::adapter::BlockingAsync::new(flash)
}

/// Storage for the firmwares that hold no keymap of their own, a split peripheral and a dongle.
#[cfg(any(feature = "split", feature = "dongle"))]
pub async fn new_storage_without_keymap<F: AsyncNorFlash>(flash: F, storage_config: StorageConfig) -> Storage<F> {
    Storage::new(flash, &storage_config).await
}

/// The FNV-1a offset basis, the seed [`SCHEMA_HASH`] folds its byte runs into.
const FNV_OFFSET: u32 = 0x811c_9dc5;

/// FNV-1a over `bytes`, continuing `hash`.
const fn fnv_hash(mut hash: u32, bytes: &[u8]) -> u32 {
    let mut i = 0;
    while i < bytes.len() {
        hash = (hash ^ bytes[i] as u32).wrapping_mul(0x0100_0193);
        i += 1;
    }
    hash
}

/// FNV-1a over everything that frames stored bytes: rmk version, commit and features.
/// A mismatch could decode an item as the wrong variant, so the storage is erased.
pub(crate) const SCHEMA_HASH: u32 = {
    let mut hash = fnv_hash(FNV_OFFSET, env!("CARGO_PKG_VERSION").as_bytes());
    hash = fnv_hash(hash, env!("RMK_COMMIT").as_bytes());
    // Features gate variants of the two enums, shifting their postcard tags.
    hash = fnv_hash(hash, env!("RMK_FEATURES").as_bytes());
    // `keyboard.toml` sizes decide how a stored value is framed.
    #[cfg(feature = "host")]
    {
        hash = fnv_hash(hash, &(crate::MACRO_SPACE_SIZE as u32).to_le_bytes());
        hash = fnv_hash(hash, &(crate::COMBO_SIZE as u32).to_le_bytes());
        hash = fnv_hash(hash, &(crate::MORSE_SIZE as u32).to_le_bytes());
        hash = fnv_hash(hash, &(crate::MAX_HOLD_TRIGGER_KEY_POSITIONS as u32).to_le_bytes());
    }
    hash
};

const STORAGE_PAGE_POINTERS: usize = 16;
#[cfg(feature = "host")]
const STORAGE_KEY_POINTERS: usize = 16;
#[cfg(not(feature = "host"))]
const STORAGE_KEY_POINTERS: usize = 8;

type StorageCache = Cache<
    CalculatedPageStates,
    ArrayPagePointers<STORAGE_PAGE_POINTERS>,
    ArrayKeyPointers<StorageKey, STORAGE_KEY_POINTERS>,
    StorageKey,
>;

pub struct Storage<F: AsyncNorFlash> {
    pub(crate) flash: MapStorage<StorageKey, F, StorageCache>,
    pub(crate) buffer: [u8; BUFFER_SIZE],
    #[cfg(feature = "host")]
    pub(crate) clear_layout: bool,
}

impl<F: AsyncNorFlash> Storage<F> {
    pub(crate) async fn fetch(&mut self, key: StorageKey) -> Result<Option<StorageValue>, ()> {
        self.flash
            .fetch_item(&mut self.buffer, &key)
            .await
            .map_err(|e| print_storage_error::<F>(e))
    }

    async fn fetch_read_value(&mut self, key: StorageKey) -> Result<Option<ReadValue>, ()> {
        match self.fetch(key).await? {
            None => Ok(None),
            Some(value) => match ReadValue::try_from_storage(value) {
                Some(v) => Ok(Some(v)),
                None => {
                    error!("storage::read does not support key {:?}", key);
                    Err(())
                }
            },
        }
    }

    #[cfg(feature = "rynk")]
    #[inline(never)]
    async fn store_staged_pointing_config(&mut self) -> Result<Option<ReadValue>, ()> {
        let config = STAGED_POINTING_CONFIG.lock(|cell| cell.borrow_mut().take());
        POINTING_CONFIG_CONSUMED.signal(());
        let Some(config) = config else {
            return Err(());
        };
        self.flash
            .store_item(
                &mut self.buffer,
                &StorageKey::PointingConfig,
                &StorageValue::PointingConfig(config),
            )
            .await
            .map(|_| None)
            .map_err(print_storage_error::<F>)
    }

    // Like `store`: split first so the future holds the pair, not the pair and `item`.
    fn put(&mut self, item: StorageItem) -> impl Future<Output = Result<(), SSError<F::Error>>> {
        let (key, value) = item.split();
        async move {
            self.flash
                .store_item(&mut self.buffer, &key, &value)
                .await
                .inspect_err(|_| error!("Failed to store {:?}", key))
        }
    }

    pub async fn new(flash: F, storage_config: &StorageConfig) -> Self {
        assert!(
            storage_config.num_sectors >= 2,
            "Number of used sector for storage must larger than 1"
        );

        // `start_addr == 0` means the last `num_sectors` sectors, except on nRF BLE builds without
        // DFU, which keep the historical 0x6_0000; with DFU rmk-boot places the partition.
        #[cfg(all(feature = "_nrf_ble", not(feature = "_dfu")))]
        let start_addr = if storage_config.start_addr == 0 {
            0x0006_0000
        } else {
            storage_config.start_addr
        };
        #[cfg(not(all(feature = "_nrf_ble", not(feature = "_dfu"))))]
        let start_addr = storage_config.start_addr;

        let storage_range = if start_addr == 0 {
            (flash.capacity() - storage_config.num_sectors as usize * F::ERASE_SIZE) as u32..flash.capacity() as u32
        } else {
            assert!(
                start_addr.is_multiple_of(F::ERASE_SIZE),
                "Storage's start addr MUST BE a multiplier of sector size"
            );
            start_addr as u32..(start_addr + storage_config.num_sectors as usize * F::ERASE_SIZE) as u32
        };
        info!(
            "Flash capacity {} KB, RMK use {} KB({} sectors) starting from 0x{:X} as storage",
            flash.capacity() / 1024,
            (F::ERASE_SIZE * storage_config.num_sectors as usize) / 1024,
            storage_config.num_sectors,
            storage_range.start,
        );

        let cache = || {
            Cache::new(
                CalculatedPageStates::new(storage_config.num_sectors as usize),
                ArrayPagePointers::new(),
                ArrayKeyPointers::new(),
            )
        };
        // Keep either `MapStorage<..., F, ...>` or the raw `F` in one enum slot so
        // `Storage::new`'s future never stores two copies of `F` across `erase().await`.
        #[allow(clippy::large_enum_variant)]
        enum FlashSlot<F: AsyncNorFlash> {
            Map(MapStorage<StorageKey, F, StorageCache>),
            Raw(F),
            Empty,
        }

        let mut buffer = [0; BUFFER_SIZE];
        let mut slot = FlashSlot::Map(MapStorage::new(flash, MapConfig::new(storage_range.clone()), cache()));
        #[cfg(feature = "host")]
        let mut clear_layout = false;

        let schema_matches = match &mut slot {
            FlashSlot::Map(map) => match map
                .fetch_item::<SchemaConfigValue>(&mut buffer, &StorageKey::StorageConfig)
                .await
            {
                Ok(Some(SchemaConfigValue(schema_hash))) => schema_hash == SCHEMA_HASH,
                // A failed read says nothing about the schema, so it must not erase valid data.
                Err(e @ SSError::Storage { .. }) => {
                    print_storage_error::<F>(e);
                    true
                }
                _ => false,
            },
            _ => unreachable!(),
        };
        if storage_config.clear_storage || !schema_matches {
            debug!("Clearing storage!");
            // An erase never invalidates the cache the probing `fetch` filled, so rebuild the map
            // with a fresh one. Nothing else is written back: reads now miss and the RAM defaults stand.
            let FlashSlot::Map(map) = core::mem::replace(&mut slot, FlashSlot::Empty) else {
                unreachable!();
            };
            let (raw, _) = map.destroy();
            slot = FlashSlot::Raw(raw);
            if let FlashSlot::Raw(raw) = &mut slot {
                let _ = raw.erase(storage_range.start, storage_range.end).await;
            }
            let FlashSlot::Raw(raw) = core::mem::replace(&mut slot, FlashSlot::Empty) else {
                unreachable!();
            };
            slot = FlashSlot::Map(MapStorage::new(raw, MapConfig::new(storage_range), cache()));
            if let FlashSlot::Map(map) = &mut slot {
                let _ = map
                    .store_item(&mut buffer, &StorageKey::StorageConfig, &SchemaConfigValue(SCHEMA_HASH))
                    .await;
            }
            // The erase already handed the compiled-in layout the win: reads miss and the RAM
            // defaults stand, so there is nothing for `clear_layout` to overwrite.
        } else {
            #[cfg(feature = "host")]
            {
                clear_layout = storage_config.clear_layout;
            }
        }

        let FlashSlot::Map(flash) = slot else {
            unreachable!();
        };
        Self {
            flash,
            buffer,
            #[cfg(feature = "host")]
            clear_layout,
        }
    }

    /// Overwrite every item the layout owns with the compiled-in defaults, so a value a host
    /// wrote earlier stops shadowing what was flashed. Only `clear_layout` reaches here.
    #[cfg(feature = "host")]
    pub(crate) async fn write_layout<
        const ROW: usize,
        const COL: usize,
        const NUM_LAYER: usize,
        const NUM_ENCODER: usize,
        const NUM_TOUCHPAD: usize,
    >(
        &mut self,
        data: &mut crate::keymap::KeymapData<ROW, COL, NUM_LAYER, NUM_ENCODER, NUM_TOUCHPAD>,
        behavior: &config::BehaviorConfig,
    ) {
        let mut put = async |item| {
            if let Err(e) = self.put(item).await {
                print_storage_error::<F>(e);
            }
        };
        put(StorageItem::BehaviorConfig(behavior.into())).await;
        put(StorageItem::MorseHoldTriggerPositions(
            behavior.morse.hold_trigger_positions.clone(),
        ))
        .await;
        put(StorageItem::BehaviorOptions(behavior.into())).await;
        put(StorageItem::AutoMouseLayerConfigs(auto_mouse_layer_configs(behavior))).await;
        put(StorageItem::DefaultLayer(0)).await;
        put(StorageItem::LayoutOption(0)).await;

        for (layer, layer_data) in data.keymap.iter().enumerate() {
            for (row, row_data) in layer_data.iter().enumerate() {
                for (segment, actions) in row_data.chunks(KEYMAP_SEGMENT_KEYS).enumerate() {
                    put(StorageItem::KeymapSegment {
                        layer: layer as u8,
                        row: row as u8,
                        col: (segment * KEYMAP_SEGMENT_KEYS) as u8,
                        actions: actions.iter().copied().collect(),
                    })
                    .await;
                }
            }
        }
        // `NUM_ENCODER == 0` leaves every inner array empty, so a keyboard without encoders
        // writes nothing here.
        for (layer, layer_data) in data.encoder_map.iter().enumerate() {
            for (idx, action) in layer_data.iter().enumerate() {
                put(StorageItem::Encoder {
                    layer: layer as u8,
                    idx: idx as u8,
                    action: *action,
                })
                .await;
            }
        }
        // An empty slot is written as an empty config, so a combo the user added over the host
        // protocol is cleared, not left behind.
        for (idx, combo) in behavior.combo.combos.iter().enumerate() {
            let definition = combo
                .as_ref()
                .map(|c| c.definition())
                .unwrap_or_else(rmk_types::combo::ComboDefinition::empty);
            put(match definition {
                rmk_types::combo::ComboDefinition::Actions(config) => StorageItem::Combo { idx: idx as u8, config },
                rmk_types::combo::ComboDefinition::Positions(config) => {
                    StorageItem::PositionCombo { idx: idx as u8, config }
                }
            })
            .await;
        }
        for (idx, fork) in behavior.fork.forks.iter().enumerate() {
            put(StorageItem::Fork {
                idx: idx as u8,
                fork: *fork,
            })
            .await;
        }
        for (idx, morse) in behavior.morse.morses.iter().enumerate() {
            put(StorageItem::Morse {
                idx: idx as u8,
                morse: morse.clone(),
            })
            .await;
        }
        // Every slot, so a profile the host wrote past the compiled table is cleared too.
        for idx in 0..crate::MAX_MORSE_PROFILES {
            let profile = behavior.morse.profiles.get(idx).copied().unwrap_or_default();
            put(StorageItem::MorseProfile {
                idx: idx as u8,
                profile,
            })
            .await;
            let name = behavior.morse.profile_names.get(idx).cloned().unwrap_or_default();
            put(StorageItem::MorseProfileName { idx: idx as u8, name }).await;
        }
        // The whole buffer, so a macro the user wrote over the host protocol is
        // replaced by its default or cleared.
        crate::keyboard::macros::encode_defaults(&mut data.macros, behavior.keyboard_macros);
        for (idx, bytes) in data.macros.as_chunks::<MACRO_CHUNK_SIZE>().0.iter().enumerate() {
            put(StorageItem::MacroChunk {
                idx: idx as u8,
                bytes: *bytes,
            })
            .await;
        }
        // Flash now has every chunk, so the next save writes only what changed, zeros included.
        data.macros_stored = true;
    }

    /// Read the persisted animated-extension selection at startup, before the
    /// storage task takes ownership. The caller validates every index against
    /// its own compiled effect/palette lists before applying it.
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    pub async fn read_lighting_extension_state(&mut self) -> Option<LightingExtensionRecord> {
        match self.fetch(StorageKey::LightingExtensionState).await {
            Ok(Some(StorageValue::LightingExtensionState(record))) => Some(record),
            _ => None,
        }
    }

    /// Read the user-selected wake-layer mask. `None` preserves the board's
    /// compiled fallback on keyboards that have never configured it.
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    pub async fn read_lighting_wake_layers(&mut self) -> Option<u64> {
        match self.fetch(StorageKey::LightingWakeLayers).await {
            Ok(Some(StorageValue::LightingWakeLayers(layers))) => Some(layers),
            _ => None,
        }
    }

    #[cfg(all(feature = "lighting", feature = "rynk"))]
    pub async fn read_lighting_extension_overlay(&mut self) -> Option<LightingExtensionOverlayRecord> {
        match self.fetch(StorageKey::LightingExtensionOverlay).await {
            Ok(Some(StorageValue::LightingExtensionOverlay(record))) => Some(record),
            _ => None,
        }
    }

    #[cfg(all(feature = "lighting", feature = "rynk"))]
    pub async fn read_lighting_output(&mut self) -> Option<LightingOutputRecord> {
        match self.fetch(StorageKey::LightingOutputMode).await {
            Ok(Some(StorageValue::LightingOutputMode(record))) => Some(record),
            _ => None,
        }
    }

    #[cfg(all(feature = "lighting", feature = "rynk"))]
    pub async fn read_lighting_extension_params(
        &mut self,
        effect: u8,
        offset: u8,
    ) -> Option<LightingExtensionParamsRecord> {
        match self.fetch(StorageKey::LightingExtensionParams { effect, offset }).await {
            Ok(Some(StorageValue::LightingExtensionParams(record)))
                if record.effect == effect
                    && record.offset == offset
                    && usize::from(record.len) <= LIGHTING_EXTENSION_PARAM_CHUNK =>
            {
                Some(record)
            }
            _ => None,
        }
    }

    /// Read the persisted lighting scene configuration at startup, before the
    /// storage task takes ownership. Returns the persisted layer policy, if
    /// any, and appends up to `CAP` stored cells to `cells`.
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    pub async fn read_lighting_scenes<const CAP: usize>(
        &mut self,
        cells: &mut heapless::Vec<LightingSceneCell, CAP>,
    ) -> Option<LightingLayerPolicy> {
        if let Ok(Some(StorageValue::LightingSceneCommit(commit))) = self.fetch(StorageKey::LightingSceneCommit).await {
            let start = cells.len();
            let mut digest = LightingTableDigest::new();
            let mut seen: u16 = 0;
            let mut index: u8 = 0;
            while seen < commit.len {
                let Ok(Some(StorageValue::LightingSceneShard(shard))) =
                    self.fetch(commit.generation.scene_shard_key(index)).await
                else {
                    break;
                };
                if shard.is_empty() {
                    break;
                }
                for cell in shard {
                    if seen == commit.len {
                        break;
                    }
                    digest.fold(&cell);
                    seen += 1;
                    let _ = cells.push(cell);
                }
                let Some(next) = index.checked_add(1) else {
                    break;
                };
                index = next;
            }
            if seen != commit.len || digest.value() != commit.digest {
                cells.truncate(start);
                return None;
            }
            return Some(commit.policy);
        }

        let Ok(Some(StorageValue::LightingSceneTable(record))) = self.fetch(StorageKey::LightingSceneTable).await
        else {
            return None;
        };
        let len = (record.len as usize).min(CAP);
        let mut index: u8 = 0;
        'shards: while cells.len() < len {
            let Ok(Some(StorageValue::LightingSceneShard(shard))) =
                self.fetch(StorageKey::LightingSceneShard(index)).await
            else {
                break;
            };
            if shard.is_empty() {
                break;
            }
            for cell in shard {
                if cells.len() == len || cells.push(cell).is_err() {
                    break 'shards;
                }
            }
            let Some(next) = index.checked_add(1) else {
                break;
            };
            index = next;
        }
        Some(record.policy)
    }

    #[cfg(all(feature = "lighting", feature = "rynk"))]
    async fn committed_lighting_scene_generation(&mut self) -> Option<LightingGeneration> {
        match self.fetch(StorageKey::LightingSceneCommit).await {
            Ok(Some(StorageValue::LightingSceneCommit(commit))) => Some(commit.generation),
            _ => None,
        }
    }

    /// Write one shard of a scene-table rewrite. Index 0 opens a generation:
    /// the one the current commit does not name, so the committed table stays
    /// readable until the rewrite commits.
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    pub(crate) async fn store_lighting_scene_shard(
        &mut self,
        write: &mut LightingTableWrite,
        index: u8,
        cells: heapless::Vec<LightingSceneCell, LIGHTING_SCENE_CHUNK_SIZE>,
    ) -> Result<(), SSError<F::Error>> {
        if index == 0 || write.generation.is_none() {
            let committed = self.committed_lighting_scene_generation().await;
            write.begin(committed.map_or(LightingGeneration::B, LightingGeneration::alternate));
        }
        let generation = write.generation.expect("begun above");
        write.fold(cells.as_slice());
        // Rewrites cover the whole table on every mutation; comparing before
        // writing keeps unchanged shards from consuming flash.
        match self.fetch(generation.scene_shard_key(index)).await {
            Ok(Some(StorageValue::LightingSceneShard(saved))) if saved == cells => Ok(()),
            _ => {
                self.put(StorageItem::LightingSceneShard {
                    generation,
                    index,
                    cells,
                })
                .await
            }
        }
    }

    /// Commit the generation the preceding shards were written to. An
    /// identical table is already committed under the other generation when
    /// the length, policy, and digest match, so nothing moves.
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    pub(crate) async fn commit_lighting_scenes(
        &mut self,
        write: &mut LightingTableWrite,
        len: u16,
        policy: LightingLayerPolicy,
    ) -> Result<(), SSError<F::Error>> {
        let committed = self.committed_lighting_scene_generation().await;
        let (generation, digest) = write.finish(committed.map_or(LightingGeneration::B, LightingGeneration::alternate));
        let record = LightingSceneCommitRecord {
            generation,
            len,
            policy,
            digest,
        };
        match self.fetch(StorageKey::LightingSceneCommit).await {
            Ok(Some(StorageValue::LightingSceneCommit(saved)))
                if (saved.len, saved.policy, saved.digest) == (record.len, record.policy, record.digest) => {}
            _ => self.put(StorageItem::LightingSceneCommit(record)).await?,
        }
        // A downgrade reads the legacy header against generation A, which
        // later rewrites overwrite in place; leave it describing no cells.
        if let Ok(Some(StorageValue::LightingSceneTable(saved))) = self.fetch(StorageKey::LightingSceneTable).await
            && saved.len != 0
        {
            self.put(StorageItem::LightingSceneTable(LightingSceneTableRecord {
                len: 0,
                ..saved
            }))
            .await?
        }
        Ok(())
    }

    #[cfg(all(feature = "lighting", feature = "rynk"))]
    async fn committed_lighting_runtime_conditional_generation(&mut self) -> Option<LightingGeneration> {
        match self.fetch(StorageKey::LightingRuntimeConditionalSceneCommit).await {
            Ok(Some(StorageValue::LightingRuntimeConditionalSceneCommit(commit))) => Some(commit.generation),
            _ => None,
        }
    }

    #[cfg(all(feature = "lighting", feature = "rynk"))]
    pub(crate) async fn store_lighting_runtime_conditional_shard(
        &mut self,
        write: &mut LightingTableWrite,
        index: u8,
        cells: heapless::Vec<LightingAdvancedConditionalSceneCell, LIGHTING_ADVANCED_CONDITIONAL_SCENE_CHUNK_SIZE>,
    ) -> Result<(), SSError<F::Error>> {
        let begins_generation = index == 0 || write.generation.is_none();
        if begins_generation {
            let committed = self.committed_lighting_runtime_conditional_generation().await;
            write.begin(committed.map_or(LightingGeneration::B, LightingGeneration::alternate));
        }
        let generation = write.generation.expect("begun above");
        if begins_generation {
            let empty = empty_v4_rule_shard_bytes();
            self.flash
                .store_item(&mut self.buffer, &generation.rule_shard_key(0), &empty)
                .await
                .inspect_err(|_| error!("Failed to clear lighting rule shard"))?;
        }
        write.fold(cells.as_slice());
        match self.fetch(generation.runtime_conditional_shard_key(index)).await {
            Ok(Some(StorageValue::LightingRuntimeConditionalSceneShardV3(saved))) if saved == cells => Ok(()),
            _ => {
                self.put(StorageItem::LightingRuntimeConditionalSceneShard {
                    generation,
                    index,
                    cells,
                })
                .await
            }
        }
    }

    #[cfg(all(feature = "lighting", feature = "rynk"))]
    pub(crate) async fn store_lighting_rule_shard(
        &mut self,
        write: &mut LightingTableWrite,
        index: u8,
        rules: heapless::Vec<u8, LIGHTING_RULE_SHARD_BYTES>,
    ) -> Result<(), SSError<F::Error>> {
        let begins_generation = index == 0 || write.generation.is_none();
        if begins_generation {
            let committed = self.committed_lighting_runtime_conditional_generation().await;
            write.begin(committed.map_or(LightingGeneration::B, LightingGeneration::alternate));
        }
        let generation = write.generation.expect("begun above");
        if begins_generation {
            let empty = empty_v3_conditional_shard_bytes();
            self.flash
                .store_item(&mut self.buffer, &generation.runtime_conditional_shard_key(0), &empty)
                .await
                .inspect_err(|_| error!("Failed to clear legacy lighting conditional shard"))?;
        }
        write.fold_bytes(&rules);
        match self.fetch(generation.rule_shard_key(index)).await {
            Ok(Some(StorageValue::LightingRuleShardV4(saved))) if saved == rules => Ok(()),
            _ => {
                self.put(StorageItem::LightingRuleShard {
                    generation,
                    index,
                    rules,
                })
                .await
            }
        }
    }

    /// Commit the runtime conditional generation, and empty every legacy
    /// header so a firmware downgrade sees no rules rather than stale cells
    /// that were edited or deleted since.
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    pub(crate) async fn commit_lighting_runtime_conditional_scenes(
        &mut self,
        write: &mut LightingTableWrite,
        len: u16,
    ) -> Result<(), SSError<F::Error>> {
        let committed = self.committed_lighting_runtime_conditional_generation().await;
        let (generation, digest) = write.finish(committed.map_or(LightingGeneration::B, LightingGeneration::alternate));
        let record = LightingRuntimeConditionalSceneCommitRecord {
            generation,
            len,
            digest,
        };
        match self.fetch(StorageKey::LightingRuntimeConditionalSceneCommit).await {
            Ok(Some(StorageValue::LightingRuntimeConditionalSceneCommit(saved)))
                if (saved.len, saved.digest) == (record.len, record.digest) => {}
            _ => {
                self.put(StorageItem::LightingRuntimeConditionalSceneCommit(record))
                    .await?
            }
        }
        if let Ok(Some(StorageValue::LightingRuntimeConditionalSceneTableV3(saved))) =
            self.fetch(StorageKey::LightingRuntimeConditionalSceneTableV3).await
            && saved != 0
        {
            self.put(StorageItem::LightingRuntimeConditionalSceneTableV3(0)).await?
        }
        if let Ok(Some(StorageValue::LightingRuntimeConditionalSceneTableV2(saved))) =
            self.fetch(StorageKey::LightingRuntimeConditionalSceneTableV2).await
            && saved != 0
        {
            self.put(StorageItem::LightingRuntimeConditionalSceneTableV2(0)).await?
        }
        if let Ok(Some(StorageValue::LightingRuntimeConditionalSceneTable(saved))) =
            self.fetch(StorageKey::LightingRuntimeConditionalSceneTable).await
            && saved != 0
        {
            self.put(StorageItem::LightingRuntimeConditionalSceneTable(0)).await?
        }
        Ok(())
    }

    /// Read the persisted ordered runtime conditional table at startup into a
    /// caller-owned buffer. Boards should prefer
    /// [`Self::stream_lighting_runtime_conditional_scenes`], which needs no
    /// table-sized buffer.
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    pub async fn read_lighting_runtime_conditional_scenes<const CAP: usize>(
        &mut self,
        cells: &mut heapless::Vec<LightingRule, CAP>,
    ) {
        let start = cells.len();
        let valid = self
            .walk_lighting_runtime_conditional_scenes(CAP - start, &mut |rule| {
                let _ = cells.push(rule);
            })
            .await;
        if !valid {
            cells.truncate(start);
        }
    }

    /// Stream the persisted ordered runtime conditional table at startup,
    /// yielding at most `capacity` rules in table order to `install` without
    /// buffering the table. A committed table is checked in full (length and
    /// digest) before the first rule is yielded, so `install` never observes a
    /// torn or corrupt table. Returns the number of rules yielded.
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    pub async fn stream_lighting_runtime_conditional_scenes(
        &mut self,
        capacity: usize,
        mut install: impl FnMut(LightingRule),
    ) -> usize {
        let mut noop = |_| {};
        if !crate::poll_separately(core::pin::pin!(
            self.walk_lighting_runtime_conditional_scenes(capacity, &mut noop)
        ))
        .await
        {
            return 0;
        }
        let mut yielded = 0;
        let mut emit = |rule| {
            install(rule);
            yielded += 1;
        };
        crate::poll_separately(core::pin::pin!(
            self.walk_lighting_runtime_conditional_scenes(capacity, &mut emit)
        ))
        .await;
        yielded
    }

    /// Walk a committed V4 rule table. Returns `None` when shard 0 is absent or
    /// empty (meaning this generation stores V3 shards instead), `Some(true)` on
    /// a valid table, and `Some(false)` on a torn or corrupt V4 table.
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    #[inline(never)]
    async fn walk_committed_v4_lighting_rules(
        &mut self,
        commit: LightingRuntimeConditionalSceneCommitRecord,
        limit: usize,
        visit: &mut dyn FnMut(LightingRule),
    ) -> Option<bool> {
        let mut digest = LightingTableDigest::new();
        let mut seen: u16 = 0;
        let mut yielded = 0_usize;
        let mut index: u8 = 0;
        while seen < commit.len {
            let Ok(Some(StorageValue::LightingRuleShardV4(bytes))) =
                self.fetch(commit.generation.rule_shard_key(index)).await
            else {
                return if index == 0 { None } else { Some(false) };
            };
            if bytes.is_empty() {
                return if index == 0 { None } else { Some(false) };
            }
            let mut remaining = bytes.as_slice();
            while seen < commit.len && !remaining.is_empty() {
                let before = remaining.len();
                let Ok((rule, rest)) = postcard::take_from_bytes::<LightingRule>(remaining) else {
                    return Some(false);
                };
                if rule.validate().is_err() {
                    return Some(false);
                }
                digest.fold_bytes(&remaining[..before - rest.len()]);
                seen += 1;
                if yielded < limit {
                    visit(rule);
                    yielded += 1;
                }
                remaining = rest;
            }
            if seen < commit.len {
                let Some(next) = index.checked_add(1) else {
                    return Some(false);
                };
                index = next;
            }
        }
        Some(digest.value() == commit.digest)
    }

    #[cfg(all(feature = "lighting", feature = "rynk"))]
    #[inline(never)]
    async fn walk_committed_v3_lighting_rules(
        &mut self,
        commit: LightingRuntimeConditionalSceneCommitRecord,
        limit: usize,
        visit: &mut dyn FnMut(LightingRule),
    ) -> bool {
        let mut digest = LightingTableDigest::new();
        let mut seen: u16 = 0;
        let mut yielded = 0_usize;
        let mut index: u8 = 0;
        while seen < commit.len {
            let Ok(Some(StorageValue::LightingRuntimeConditionalSceneShardV3(shard))) =
                self.fetch(commit.generation.runtime_conditional_shard_key(index)).await
            else {
                return false;
            };
            if shard.is_empty() {
                return false;
            }
            for cell in shard {
                if seen == commit.len {
                    break;
                }
                digest.fold(&cell);
                seen += 1;
                if yielded < limit
                    && let Ok(rule) = LightingRule::from_advanced(cell)
                {
                    visit(rule);
                    yielded += 1;
                }
            }
            let Some(next) = index.checked_add(1) else {
                return false;
            };
            index = next;
        }
        digest.value() == commit.digest
    }

    #[cfg(all(feature = "lighting", feature = "rynk"))]
    #[inline(never)]
    async fn walk_legacy_v3_lighting_rules(
        &mut self,
        saved_len: u16,
        limit: usize,
        visit: &mut dyn FnMut(LightingRule),
    ) {
        let len = (saved_len as usize).min(limit);
        let mut yielded = 0_usize;
        let mut index: u8 = 0;
        'shards: while yielded < len {
            let Ok(Some(StorageValue::LightingRuntimeConditionalSceneShardV3(shard))) = self
                .fetch(StorageKey::LightingRuntimeConditionalSceneShardV3(index))
                .await
            else {
                break;
            };
            if shard.is_empty() {
                break;
            }
            for cell in shard {
                if yielded == len {
                    break 'shards;
                }
                let Ok(rule) = LightingRule::from_advanced(cell) else {
                    break 'shards;
                };
                visit(rule);
                yielded += 1;
            }
            let Some(next) = index.checked_add(1) else {
                break;
            };
            index = next;
        }
    }

    #[cfg(all(feature = "lighting", feature = "rynk"))]
    #[inline(never)]
    async fn walk_legacy_v2_lighting_rules(
        &mut self,
        saved_len: u16,
        limit: usize,
        visit: &mut dyn FnMut(LightingRule),
    ) {
        let len = (saved_len as usize).min(limit);
        let mut yielded = 0_usize;
        let mut index: u8 = 0;
        'v2_shards: while yielded < len {
            let Ok(Some(StorageValue::LightingRuntimeConditionalSceneShardV2(shard))) = self
                .fetch(StorageKey::LightingRuntimeConditionalSceneShardV2(index))
                .await
            else {
                break;
            };
            if shard.is_empty() {
                break;
            }
            for cell in shard {
                if yielded == len {
                    break 'v2_shards;
                }
                let Ok(rule) = LightingRule::from_advanced(cell.into()) else {
                    break 'v2_shards;
                };
                visit(rule);
                yielded += 1;
            }
            let Some(next) = index.checked_add(1) else {
                break;
            };
            index = next;
        }
    }

    #[cfg(all(feature = "lighting", feature = "rynk"))]
    #[inline(never)]
    async fn walk_legacy_v1_lighting_rules(
        &mut self,
        saved_len: u16,
        limit: usize,
        visit: &mut dyn FnMut(LightingRule),
    ) {
        let len = (saved_len as usize).min(limit);
        let mut yielded = 0_usize;
        let mut index: u8 = 0;
        'legacy_shards: while yielded < len {
            let Ok(Some(StorageValue::LightingRuntimeConditionalSceneShard(shard))) = self
                .fetch(StorageKey::LightingRuntimeConditionalSceneShard(index))
                .await
            else {
                break;
            };
            if shard.is_empty() {
                break;
            }
            for cell in shard {
                if yielded == len {
                    break 'legacy_shards;
                }
                let Ok(rule) = LightingRule::from_advanced(LightingAdvancedConditionalSceneCell {
                    cell,
                    connection: None,
                    effects: None,
                    layers: None,
                    indicators: None,
                }) else {
                    break 'legacy_shards;
                };
                visit(rule);
                yielded += 1;
            }
            let Some(next) = index.checked_add(1) else {
                break;
            };
            index = next;
        }
    }

    /// Walk the persisted table in order, yielding at most `limit` rules.
    /// Returns `false` when a committed table fails its length or digest
    /// check; anything yielded before that point belongs to a torn table.
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    async fn walk_lighting_runtime_conditional_scenes(
        &mut self,
        limit: usize,
        visit: &mut dyn FnMut(LightingRule),
    ) -> bool {
        if let Ok(Some(StorageValue::LightingRuntimeConditionalSceneCommit(commit))) =
            self.fetch(StorageKey::LightingRuntimeConditionalSceneCommit).await
        {
            if commit.len == 0 {
                return true;
            }
            if let Some(valid) = self.walk_committed_v4_lighting_rules(commit, limit, visit).await {
                return valid;
            }
            return self.walk_committed_v3_lighting_rules(commit, limit, visit).await;
        }

        if let Ok(Some(StorageValue::LightingRuntimeConditionalSceneTableV3(saved_len))) =
            self.fetch(StorageKey::LightingRuntimeConditionalSceneTableV3).await
        {
            self.walk_legacy_v3_lighting_rules(saved_len, limit, visit).await;
            return true;
        }

        if let Ok(Some(StorageValue::LightingRuntimeConditionalSceneTableV2(saved_len))) =
            self.fetch(StorageKey::LightingRuntimeConditionalSceneTableV2).await
        {
            self.walk_legacy_v2_lighting_rules(saved_len, limit, visit).await;
            return true;
        }

        if let Ok(Some(StorageValue::LightingRuntimeConditionalSceneTable(saved_len))) =
            self.fetch(StorageKey::LightingRuntimeConditionalSceneTable).await
        {
            self.walk_legacy_v1_lighting_rules(saved_len, limit, visit).await;
        }
        true
    }

    #[cfg(feature = "host")]
    #[inline(never)]
    async fn store_keymap_segment(
        &mut self,
        layer: u8,
        row: u8,
        col: u8,
        actions: heapless::Vec<KeyAction, KEYMAP_SEGMENT_KEYS>,
    ) -> Result<Option<ReadValue>, ()> {
        // A host resending a row (a retry after `Busy`, Vial's whole-buffer write) leaves
        // flash alone when every cell is already stored. Cells compare by their encoding:
        // `KeyAction`'s `==` ignores the tap-hold profile, which flash must keep.
        let unchanged = matches!(
            self.fetch(StorageKey::KeymapSegment { layer, row, col }).await,
            Ok(Some(StorageValue::KeymapSegment(stored)))
                if stored.len() == actions.len()
                    && stored.iter().zip(&actions).all(|(stored, action)| {
                        let (mut a, mut b) = ([0u8; 16], [0u8; 16]);
                        matches!(
                            (postcard::to_slice(stored, &mut a), postcard::to_slice(action, &mut b)),
                            (Ok(a), Ok(b)) if a == b
                        )
                    })
        );
        if unchanged {
            return Ok(None);
        }
        self.put(StorageItem::KeymapSegment {
            layer,
            row,
            col,
            actions,
        })
        .await
        .map(|_| None)
        .map_err(print_storage_error::<F>)
    }

    #[cfg(all(feature = "lighting", feature = "rynk"))]
    #[inline(never)]
    async fn store_if_changed<T: PartialEq>(
        &mut self,
        key: StorageKey,
        value: T,
        extract: fn(&StorageValue) -> Option<&T>,
        build: fn(T) -> StorageItem,
    ) -> Result<Option<ReadValue>, ()> {
        if let Ok(Some(saved)) = self.fetch(key).await
            && extract(&saved) == Some(&value)
        {
            return Ok(None);
        }
        self.put(build(value))
            .await
            .map(|_| None)
            .map_err(print_storage_error::<F>)
    }
}

impl<F: AsyncNorFlash> crate::core_traits::Runnable for Storage<F> {
    async fn run(&mut self) -> ! {
        #[cfg(all(feature = "lighting", feature = "rynk"))]
        let mut scene_write = LightingTableWrite::new();
        #[cfg(all(feature = "lighting", feature = "rynk"))]
        let mut runtime_conditional_write = LightingTableWrite::new();
        loop {
            let (message, reply_id) = FLASH_CHANNEL.receive().await;
            let result = match message {
                #[cfg(feature = "host")]
                FlashOperationMessage::Store(StorageItem::KeymapSegment {
                    layer,
                    row,
                    col,
                    actions,
                }) => self.store_keymap_segment(layer, row, col, actions).await,
                FlashOperationMessage::Store(item) => {
                    self.put(item).await.map(|_| None).map_err(print_storage_error::<F>)
                }
                #[cfg(feature = "rynk")]
                FlashOperationMessage::StorePointingConfig => self.store_staged_pointing_config().await,
                FlashOperationMessage::Read(key) => self.fetch_read_value(key).await,
                FlashOperationMessage::Reset => {
                    let _ = self.flash.erase_all().await;
                    reboot_keyboard();
                    // Only `std` returns from reboot; the cache no longer describes the flash, so serve nothing.
                    core::future::pending().await
                }
                #[cfg(all(feature = "lighting", feature = "rynk"))]
                FlashOperationMessage::LightingSceneShard { index, cells } => self
                    .store_lighting_scene_shard(&mut scene_write, index, cells)
                    .await
                    .map(|_| None)
                    .map_err(print_storage_error::<F>),
                #[cfg(all(feature = "lighting", feature = "rynk"))]
                FlashOperationMessage::LightingSceneCommit { len, policy } => self
                    .commit_lighting_scenes(&mut scene_write, len, policy)
                    .await
                    .map(|_| None)
                    .map_err(print_storage_error::<F>),
                #[cfg(all(feature = "lighting", feature = "rynk"))]
                FlashOperationMessage::LightingRuntimeConditionalSceneCommit { len } => self
                    .commit_lighting_runtime_conditional_scenes(&mut runtime_conditional_write, len)
                    .await
                    .map(|_| None)
                    .map_err(print_storage_error::<F>),
                #[cfg(all(feature = "lighting", feature = "rynk"))]
                FlashOperationMessage::LightingRuleShard { index, rules } => self
                    .store_lighting_rule_shard(&mut runtime_conditional_write, index, rules)
                    .await
                    .map(|_| None)
                    .map_err(print_storage_error::<F>),
                // Lighting state changes on every RGB key press and host edit, so skip
                // writes that match what is already stored rather than spending flash.
                #[cfg(all(feature = "lighting", feature = "rynk"))]
                FlashOperationMessage::LightingExtensionState(record) => {
                    self.store_if_changed(
                        StorageKey::LightingExtensionState,
                        record,
                        |v| match v {
                            StorageValue::LightingExtensionState(s) => Some(s),
                            _ => None,
                        },
                        StorageItem::LightingExtensionState,
                    )
                    .await
                }
                #[cfg(all(feature = "lighting", feature = "rynk"))]
                FlashOperationMessage::LightingWakeLayers(layers) => {
                    self.store_if_changed(
                        StorageKey::LightingWakeLayers,
                        layers,
                        |v| match v {
                            StorageValue::LightingWakeLayers(s) => Some(s),
                            _ => None,
                        },
                        StorageItem::LightingWakeLayers,
                    )
                    .await
                }
                #[cfg(all(feature = "lighting", feature = "rynk"))]
                FlashOperationMessage::LightingOutputMode(mode) => {
                    self.store_if_changed(
                        StorageKey::LightingOutputMode,
                        mode,
                        |v| match v {
                            StorageValue::LightingOutputMode(s) => Some(s),
                            _ => None,
                        },
                        StorageItem::LightingOutputMode,
                    )
                    .await
                }
                #[cfg(all(feature = "lighting", feature = "rynk"))]
                FlashOperationMessage::LightingExtensionParams(record) => {
                    self.store_if_changed(
                        StorageKey::LightingExtensionParams {
                            effect: record.effect,
                            offset: record.offset,
                        },
                        record,
                        |v| match v {
                            StorageValue::LightingExtensionParams(s) => Some(s),
                            _ => None,
                        },
                        StorageItem::LightingExtensionParams,
                    )
                    .await
                }
                #[cfg(all(feature = "lighting", feature = "rynk"))]
                FlashOperationMessage::LightingExtensionOverlay(record) => {
                    self.store_if_changed(
                        StorageKey::LightingExtensionOverlay,
                        record,
                        |v| match v {
                            StorageValue::LightingExtensionOverlay(s) => Some(s),
                            _ => None,
                        },
                        StorageItem::LightingExtensionOverlay,
                    )
                    .await
                }
            };
            if let Some(id) = reply_id {
                REPLY.signal((id, result));
            }
        }
    }
}

pub(crate) fn print_storage_error<F: AsyncNorFlash>(e: SSError<F::Error>) {
    match e {
        // The kind, not the driver's error: `Debug2Format` would link `core::fmt` for every flash driver.
        SSError::Storage { value: e } => match e.kind() {
            NorFlashErrorKind::NotAligned => error!("Flash error: not aligned"),
            NorFlashErrorKind::OutOfBounds => error!("Flash error: out of bounds"),
            _ => error!("Flash error"),
        },
        SSError::FullStorage => error!("Storage is full"),
        SSError::Corrupted {} => error!("Storage is corrupted"),
        SSError::BufferTooBig => error!("Buffer too big"),
        SSError::BufferTooSmall(x) => error!("Buffer too small, needs {} bytes", x),
        SSError::SerializationError(e) => error!("Map value error: {}", e),
        SSError::ItemTooBig => error!("Item too big"),
        _ => error!("Unknown storage error"),
    }
}

/// Holds any one item with its key and framing; a multiple of 32 because
/// `sequential-storage` wants that alignment on some flashes.
const BUFFER_SIZE: usize = {
    let mut size = 256;
    // The hold-trigger table scales with its own capacity: three bytes per
    // position plus key, tag, and length prefix.
    #[cfg(feature = "host")]
    if crate::MAX_HOLD_TRIGGER_KEY_POSITIONS * 3 + 16 > size {
        size = crate::MAX_HOLD_TRIGGER_KEY_POSITIONS * 3 + 16;
    }
    #[cfg(feature = "rynk")]
    let size = {
        use postcard::experimental::max_size::MaxSize;
        // A full pointing configuration, plus its key and value tags.
        let pointing = PointingConfig::POSTCARD_MAX_SIZE + 2;
        if pointing > size { pointing } else { size }
    };
    (size + 31) & !31
};

/// Test-only: forget queued requests and any pending reply, so a test starts clean.
#[cfg(any(test, feature = "std"))]
pub(crate) fn clear_flash_channel() {
    FLASH_CHANNEL.clear();
    REPLY.reset();
    #[cfg(feature = "rynk")]
    {
        STAGED_POINTING_CONFIG.lock(|cell| *cell.borrow_mut() = None);
        POINTING_CONFIG_CONSUMED.reset();
    }
}

/// Test-only stand-in for the storage task when a simulation has no flash: every
/// write lands, every read is absent, so nothing blocks on a never-serviced queue.
#[cfg(any(test, feature = "std"))]
pub(crate) async fn drain_flash_channel() {
    loop {
        let (message, reply_id) = FLASH_CHANNEL.receive().await;
        #[cfg(feature = "rynk")]
        if matches!(message, FlashOperationMessage::StorePointingConfig) {
            STAGED_POINTING_CONFIG.lock(|cell| *cell.borrow_mut() = None);
            POINTING_CONFIG_CONSUMED.signal(());
        }
        let _ = message;
        if let Some(id) = reply_id {
            REPLY.signal((id, Ok(None)))
        }
    }
}

/// Test-only: take the next queued request, answering it like `drain_flash_channel`.
#[cfg(test)]
pub(crate) async fn receive_flash_message() -> FlashOperationMessage {
    let (message, reply_id) = FLASH_CHANNEL.receive().await;
    #[cfg(feature = "rynk")]
    if matches!(message, FlashOperationMessage::StorePointingConfig) {
        STAGED_POINTING_CONFIG.lock(|cell| *cell.borrow_mut() = None);
        POINTING_CONFIG_CONSUMED.signal(());
    }
    if let Some(id) = reply_id {
        REPLY.signal((id, Ok(None)));
    }
    message
}

/// Test-only: like [`receive_flash_message`], `None` when nothing is queued.
#[cfg(test)]
pub(crate) fn try_receive_flash_message() -> Option<FlashOperationMessage> {
    let (message, reply_id) = FLASH_CHANNEL.try_receive().ok()?;
    #[cfg(feature = "rynk")]
    if matches!(message, FlashOperationMessage::StorePointingConfig) {
        STAGED_POINTING_CONFIG.lock(|cell| *cell.borrow_mut() = None);
        POINTING_CONFIG_CONSUMED.signal(());
    }
    if let Some(id) = reply_id {
        REPLY.signal((id, Ok(None)));
    }
    Some(message)
}

#[cfg(test)]
mod tests {
    use core::future::Future;
    use core::pin::pin;
    use core::task::{Context, Poll, Waker};

    use embassy_futures::select::{Either, select};
    use sequential_storage::cache::Cache;
    use sequential_storage::map::{MapConfig, MapStorage};

    use super::*;
    use crate::config::{BehaviorConfig as RuntimeBehaviorConfig, StorageConfig as RuntimeStorageConfig};
    use crate::test_support::test_block_on as block_on;

    /// 16 KB of byte-writable flash in 4 KB sectors, the geometry `STORAGE_RANGE` is cut from.
    type Part = crate::test_support::InMemoryFlash<16_384, 4_096, 1>;
    type TestFlash = BlockingAsync<Part>;

    // The primitive tests below poll by hand: `test_block_on` re-polls with a noop waker
    // every step, so it would also pass a primitive that loses wake-ups.
    fn take_request_id() -> u8 {
        match FLASH_CHANNEL.try_receive() {
            Ok((_, Some(id))) => id,
            other => panic!("expected a request that wants a reply, got {other:?}"),
        }
    }

    #[test]
    fn request_skips_a_cancelled_predecessors_reply() {
        let mut cx = Context::from_waker(Waker::noop());
        crate::test_support::clear_flash_channel();

        let stale = {
            let mut first = pin!(read(StorageKey::StorageConfig));
            assert!(first.as_mut().poll(&mut cx).is_pending());
            take_request_id()
            // Dropped after `send`: the lock is released, the reply still arrives.
        };

        let mut second = pin!(read(StorageKey::StorageConfig));
        assert!(second.as_mut().poll(&mut cx).is_pending());
        let live = take_request_id();
        assert_ne!(stale, live);

        REPLY.signal((stale, Ok(None)));
        assert!(second.as_mut().poll(&mut cx).is_pending());
        REPLY.signal((live, Ok(None)));
        assert!(matches!(second.as_mut().poll(&mut cx), Poll::Ready(Ok(None))));
    }

    #[test]
    fn second_requester_waits_for_the_first_reply() {
        let mut cx = Context::from_waker(Waker::noop());
        crate::test_support::clear_flash_channel();

        let mut first = pin!(read(StorageKey::StorageConfig));
        let mut second = pin!(store(StorageItem::LayoutOption(1)));
        assert!(first.as_mut().poll(&mut cx).is_pending());
        assert!(second.as_mut().poll(&mut cx).is_pending());
        // Only the lock holder's message is in flight.
        let id = take_request_id();
        assert!(FLASH_CHANNEL.try_receive().is_err());

        REPLY.signal((id, Ok(None)));
        assert!(matches!(first.as_mut().poll(&mut cx), Poll::Ready(Ok(None))));
        assert!(second.as_mut().poll(&mut cx).is_pending());
        assert!(matches!(
            FLASH_CHANNEL.try_receive(),
            Ok((FlashOperationMessage::Store(_), Some(_)))
        ));
    }

    #[cfg(all(feature = "_ble", feature = "split"))]
    #[test]
    fn peer_address_write_waits_for_its_own_reply() {
        let mut cx = Context::from_waker(Waker::noop());
        crate::test_support::clear_flash_channel();
        FLASH_CHANNEL
            .try_send((FlashOperationMessage::Store(StorageItem::LayoutOption(42)), None))
            .unwrap();

        let mut write = pin!(store(StorageItem::PeerAddress(PeerAddress::new(0, true, [1; 6]))));
        assert!(write.as_mut().poll(&mut cx).is_pending());

        // The storage task sees the older fire-and-forget write first, then this one.
        assert!(matches!(
            FLASH_CHANNEL.try_receive(),
            Ok((FlashOperationMessage::Store(StorageItem::LayoutOption(42)), None))
        ));
        let id = match FLASH_CHANNEL.try_receive() {
            Ok((FlashOperationMessage::Store(StorageItem::PeerAddress(_)), Some(id))) => id,
            other => panic!("expected the peer address write, got {other:?}"),
        };
        assert!(write.as_mut().poll(&mut cx).is_pending());
        REPLY.signal((id, Ok(None)));
        assert!(matches!(write.as_mut().poll(&mut cx), Poll::Ready(Ok(()))));
    }

    #[test]
    fn store_unchecked_with_waits_for_channel_space_without_holding_storage_item() {
        let mut cx = Context::from_waker(Waker::noop());
        crate::test_support::clear_flash_channel();
        for i in 0..crate::FLASH_CHANNEL_SIZE {
            FLASH_CHANNEL
                .try_send((FlashOperationMessage::Store(StorageItem::DefaultLayer(i as u8)), None))
                .unwrap();
        }

        let mut fut = pin!(store_unchecked_with(9, StorageItem::DefaultLayer));
        assert!(core::mem::size_of_val(&*fut) < core::mem::size_of::<StorageItem>());
        assert!(fut.as_mut().poll(&mut cx).is_pending());

        let _ = FLASH_CHANNEL.try_receive().unwrap();
        assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Ready(())));

        let mut last = None;
        while let Ok((msg, _)) = FLASH_CHANNEL.try_receive() {
            last = Some(msg);
        }
        assert!(matches!(
            last,
            Some(FlashOperationMessage::Store(StorageItem::DefaultLayer(9)))
        ));
    }

    #[cfg(feature = "rynk")]
    #[test]
    fn store_pointing_config_is_cancel_safe() {
        let mut cx = Context::from_waker(Waker::noop());
        crate::test_support::clear_flash_channel();

        let first_cfg = PointingConfig {
            revision: 1,
            ..Default::default()
        };
        let second_cfg = PointingConfig {
            revision: 2,
            ..Default::default()
        };

        let stale_id = {
            let mut first = pin!(store_pointing_config(&first_cfg));
            assert!(first.as_mut().poll(&mut cx).is_pending());
            // Dropped after queuing `StorePointingConfig` and staging `first_cfg`.
            match FLASH_CHANNEL.try_receive() {
                Ok((FlashOperationMessage::StorePointingConfig, Some(id))) => id,
                other => panic!("expected staged pointing config write, got {other:?}"),
            }
        };

        // A second write waits until the storage task consumes the staged slot.
        let mut second = pin!(store_pointing_config(&second_cfg));
        assert!(second.as_mut().poll(&mut cx).is_pending());
        assert!(FLASH_CHANNEL.try_receive().is_err());

        // Storage consumes `first_cfg`, signals consumption, and posts the stale reply.
        assert_eq!(
            STAGED_POINTING_CONFIG.lock(|cell| cell.borrow_mut().take()),
            Some(first_cfg)
        );
        POINTING_CONFIG_CONSUMED.signal(());
        REPLY.signal((stale_id, Ok(None)));

        // Second write now stages `second_cfg` and queues its request.
        assert!(second.as_mut().poll(&mut cx).is_pending());
        let live_id = match FLASH_CHANNEL.try_receive() {
            Ok((FlashOperationMessage::StorePointingConfig, Some(id))) => id,
            other => panic!("expected second staged pointing config write, got {other:?}"),
        };
        assert_ne!(stale_id, live_id);
        assert_eq!(
            STAGED_POINTING_CONFIG.lock(|cell| cell.borrow_mut().take()),
            Some(second_cfg)
        );
        POINTING_CONFIG_CONSUMED.signal(());
        REPLY.signal((live_id, Ok(None)));
        assert!(matches!(second.as_mut().poll(&mut cx), Poll::Ready(Ok(()))));
    }

    // Boxed: the flash part is 16 KB by value and the `new` future copies it several times.
    async fn new_storage(flash: TestFlash) -> Storage<TestFlash> {
        new_storage_configured(flash, &RuntimeStorageConfig::default()).await
    }

    async fn new_storage_configured(flash: TestFlash, storage_config: &RuntimeStorageConfig) -> Storage<TestFlash> {
        Box::pin(Storage::new(flash, storage_config)).await
    }

    /// A config item written by some other firmware.
    const STALE_CONFIG: StorageValue = StorageValue::StorageConfig(0);

    const STORAGE_RANGE: core::ops::Range<u32> = (16_384 - 2 * 4_096) as u32..16_384u32;

    /// A full table is the largest single item a host can store, so it must fit `BUFFER_SIZE`.
    #[cfg(feature = "host")]
    #[test]
    fn full_hold_trigger_table_fits_flash_buffer() {
        block_on(async {
            let mut storage = new_storage(BlockingAsync::new(Part::new())).await;
            let mut positions = HoldTriggerPositions::new();
            for i in 0..crate::MAX_HOLD_TRIGGER_KEY_POSITIONS {
                positions.push(((i / 40) as u8, 0, (i % 40) as u8)).unwrap();
            }
            storage
                .put(StorageItem::MorseHoldTriggerPositions(positions.clone()))
                .await
                .unwrap();
            assert!(matches!(
                storage.fetch(StorageKey::MorseHoldTriggerPositions).await,
                Ok(Some(StorageValue::MorseHoldTriggerPositions(stored))) if stored == positions
            ));
        });
    }

    /// A flash holding `items`, written by an uncached map so `Storage::new` boots over them.
    async fn seeded(items: &[(StorageKey, StorageValue)]) -> TestFlash {
        let mut map = MapStorage::<StorageKey, _, _>::new(
            async_flash_wrapper(Part::new()),
            MapConfig::new(STORAGE_RANGE),
            Cache::new_uncached(),
        );
        let mut buffer = [0u8; 256];
        for (key, data) in items {
            map.store_item(&mut buffer, key, data).await.unwrap();
        }
        map.destroy().0
    }

    /// Run `body` against a live storage task over `part`. A clone is enough:
    /// every clone shares the same bytes.
    fn with_storage_task<T>(part: Part, body: impl Future<Output = T>) -> T {
        use crate::core_traits::Runnable;

        crate::test_support::clear_flash_channel();
        block_on(async {
            let mut storage = new_storage(async_flash_wrapper(part)).await;
            match select(storage.run(), body).await {
                Either::First(never) => never,
                Either::Second(out) => out,
            }
        })
    }

    #[test]
    fn read_sees_write_queued_before_it() {
        with_storage_task(Part::new(), async {
            store_unchecked(StorageItem::ConnectionType(ConnectionType::Usb)).await;
            assert!(matches!(
                read(StorageKey::ConnectionType).await,
                Ok(Some(StorageValue::ConnectionType(ConnectionType::Usb)))
            ));
            store_unchecked(StorageItem::ConnectionType(ConnectionType::Ble)).await;
            assert!(matches!(
                read(StorageKey::ConnectionType).await,
                Ok(Some(StorageValue::ConnectionType(ConnectionType::Ble)))
            ));
        });
    }

    #[cfg(feature = "host")]
    #[test]
    fn empty_combo_records_restore_as_vacant_slots() {
        block_on(async {
            let mut storage = new_storage(async_flash_wrapper(Part::new())).await;
            storage
                .put(StorageItem::Combo {
                    idx: 0,
                    config: ComboConfig::empty(),
                })
                .await
                .unwrap();
            storage
                .put(StorageItem::PositionCombo {
                    idx: 1,
                    config: PositionComboConfig::empty(),
                })
                .await
                .unwrap();
            let mut behavior = RuntimeBehaviorConfig::default();
            behavior.combo.combos[0] = Some(crate::keyboard::combo::Combo::default());
            behavior.combo.combos[1] = Some(crate::keyboard::combo::Combo::default());
            storage
                .read_layout(&mut crate::keymap::KeymapData::new([[[KeyAction::No]]]), &mut behavior)
                .await
                .unwrap();
            assert!(behavior.combo.combos[0].is_none());
            assert!(behavior.combo.combos[1].is_none());
        });
    }

    #[cfg(feature = "rynk")]
    #[test]
    fn layer_metadata_survives_flash_map_reopen() {
        block_on(async {
            let metadata = LayerMetadata {
                occupied: true,
                name: heapless::String::try_from("Navigation").unwrap(),
            };
            let mut storage = new_storage(async_flash_wrapper(Part::new())).await;
            storage
                .put(StorageItem::LayerMetadata {
                    layer: 2,
                    metadata: metadata.clone(),
                })
                .await
                .unwrap();
            let (flash, _) = storage.flash.destroy();
            let mut reopened = new_storage(flash).await;
            assert!(
                matches!(reopened.fetch(StorageKey::LayerMetadata(2)).await, Ok(Some(StorageValue::LayerMetadata(actual))) if actual == metadata)
            );
        });
    }

    #[test]
    fn schema_config_value_matches_storage_value_encoding() {
        for hash in [0u32, 1, 0x7f, 0x80, SCHEMA_HASH, u32::MAX] {
            let mut expected = [0u8; 16];
            let expected_len =
                MapValue::serialize_into(&StorageValue::StorageConfig(hash), &mut expected).unwrap();

            let mut actual = [0u8; 16];
            let actual_len = MapValue::serialize_into(&SchemaConfigValue(hash), &mut actual).unwrap();
            assert_eq!(&actual[..actual_len], &expected[..expected_len]);

            let (decoded, consumed) = SchemaConfigValue::deserialize_from(&expected[..expected_len]).unwrap();
            assert_eq!(consumed, expected_len);
            assert_eq!(decoded.0, hash);
        }
    }

    #[test]
    fn user_data_round_trips_through_its_slot() {
        with_storage_task(Part::new(), async {
            assert_eq!(read_user_data(3).await, None, "an untouched slot reads back empty");

            store_user_data(3, &[0xAA, 0x55]).await.unwrap();
            assert_eq!(read_user_data(3).await.as_deref(), Some(&[0xAA, 0x55][..]));

            // Slots are independent, and a second store replaces the first.
            store_user_data(4, &[1]).await.unwrap();
            store_user_data(3, &[9, 8, 7]).await.unwrap();
            assert_eq!(read_user_data(3).await.as_deref(), Some(&[9, 8, 7][..]));
            assert_eq!(read_user_data(4).await.as_deref(), Some(&[1][..]));

            assert!(
                store_user_data(3, &[0; USER_DATA_MAX_SIZE + 1]).await.is_err(),
                "too long for a slot, and nothing is written"
            );
        });
    }

    #[test]
    fn store_reports_its_own_failure() {
        let part = Part::new();
        with_storage_task(part.clone(), async {
            part.fail_writes(true);
            assert!(store(StorageItem::ConnectionType(ConnectionType::Usb)).await.is_err());
            // A failed write is not sticky: the next one answers for itself.
            part.fail_writes(false);
            assert!(store(StorageItem::ConnectionType(ConnectionType::Usb)).await.is_ok());
            assert!(read(StorageKey::ConnectionType).await.is_ok());
        });
    }

    // Without the rebuild in `Storage::new`, the cache still describes the pre-erase page layout
    // and the first store lands in a page whose marker is gone, invisible to an uncached map.
    #[test]
    fn reinit_writes_survive_a_fresh_map() {
        block_on(async {
            let flash = seeded(&[(StorageKey::StorageConfig, STALE_CONFIG)]).await;
            let mut storage = new_storage(flash).await;
            storage
                .put(StorageItem::ConnectionType(ConnectionType::Ble))
                .await
                .unwrap();

            let (flash, _) = storage.flash.destroy();
            let mut fresh =
                MapStorage::<StorageKey, _, _>::new(flash, MapConfig::new(STORAGE_RANGE), Cache::new_uncached());
            let mut buffer = [0u8; 256];
            assert!(matches!(
                fresh
                    .fetch_item::<StorageValue>(&mut buffer, &StorageKey::ConnectionType)
                    .await,
                Ok(Some(StorageValue::ConnectionType(ConnectionType::Ble)))
            ));
        });
    }

    #[test]
    fn firmware_mismatch_reinitializes_storage() {
        block_on(async {
            let flash = seeded(&[
                (StorageKey::StorageConfig, STALE_CONFIG),
                (StorageKey::DefaultLayer, StorageValue::DefaultLayer(7)),
                (StorageKey::LayoutOption, StorageValue::LayoutOption(42)),
            ])
            .await;
            let mut storage = new_storage(flash).await;

            // The mismatch wiped the layout items; the config item was rewritten for this firmware.
            assert!(matches!(storage.fetch(StorageKey::DefaultLayer).await, Ok(None)));
            assert!(matches!(storage.fetch(StorageKey::LayoutOption).await, Ok(None)));
            assert!(matches!(
                storage.fetch(StorageKey::StorageConfig).await,
                Ok(Some(StorageValue::StorageConfig(schema_hash))) if schema_hash == SCHEMA_HASH
            ));
        });
    }

    /// A schema mismatch is the only thing that erases. It has to take the pairings with
    /// it, because an item written under another schema can decode as the wrong variant.
    #[test]
    fn schema_mismatch_drops_even_the_pairings() {
        block_on(async {
            let flash = seeded(&[
                (StorageKey::StorageConfig, STALE_CONFIG),
                (
                    StorageKey::ConnectionType,
                    StorageValue::ConnectionType(ConnectionType::Ble),
                ),
            ])
            .await;
            let mut storage = new_storage(flash).await;
            assert!(matches!(storage.fetch(StorageKey::ConnectionType).await, Ok(None)));
        });
    }

    /// A read that fails says nothing about the schema, so it must not erase like a mismatch does.
    #[test]
    fn read_error_while_checking_the_schema_keeps_storage() {
        let part = Part::new();
        block_on(async {
            let mut storage = new_storage(async_flash_wrapper(part.clone())).await;
            storage
                .put(StorageItem::ConnectionType(ConnectionType::Ble))
                .await
                .unwrap();
            drop(storage);

            let mut storage = new_storage(async_flash_wrapper(part.clone())).await;
            assert!(matches!(
                storage.fetch(StorageKey::ConnectionType).await,
                Ok(Some(StorageValue::ConnectionType(ConnectionType::Ble)))
            ));
            drop(storage);

            part.fail_next_read();
            drop(new_storage(async_flash_wrapper(part.clone())).await);

            let mut storage = new_storage(async_flash_wrapper(part)).await;
            assert!(
                matches!(
                    storage.fetch(StorageKey::ConnectionType).await,
                    Ok(Some(StorageValue::ConnectionType(ConnectionType::Ble)))
                ),
                "one failed read at boot erased the stored settings"
            );
        });
    }

    /// Same for the layout restore: a read error must leave the stored keymap for the next boot.
    #[cfg(feature = "host")]
    #[test]
    fn read_error_while_restoring_the_layout_keeps_storage() {
        use rmk_types::action::Action;
        use rmk_types::keycode::{HidKeyCode, KeyCode};

        use crate::config::PositionalConfig;
        use crate::keymap::{KeyMap, KeymapData};

        let a = KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::A)));
        let positional = PositionalConfig::<1, 1>::default();
        let part = Part::new();

        block_on(async {
            let mut storage = new_storage(async_flash_wrapper(part.clone())).await;
            storage
                .put(StorageItem::KeymapSegment {
                    layer: 0,
                    row: 0,
                    col: 0,
                    actions: heapless::Vec::from_slice(&[a]).unwrap(),
                })
                .await
                .unwrap();
            drop(storage);

            let boot = async |fail_read: bool| {
                let mut storage = new_storage(async_flash_wrapper(part.clone())).await;
                if fail_read {
                    part.fail_next_read();
                }
                let mut data = KeymapData::new([[[KeyAction::No]]]);
                let mut behavior = RuntimeBehaviorConfig::default();
                let keymap = KeyMap::new_from_storage(&mut data, Some(&mut storage), &mut behavior, &positional).await;
                keymap.action_at_pos(0, 0, 0)
            };

            assert_eq!(boot(false).await, a);
            boot(true).await;
            assert_eq!(boot(false).await, a, "one failed read at boot erased the stored keymap");
        });
    }

    /// Storage outranks the compiled-in keymap: an edit made over the host protocol survives
    /// both a reboot and a firmware built from another `keyboard.toml`. `clear_layout` is the
    /// only way to hand the compiled-in layout back the win, and it keeps the pairings.
    #[cfg(feature = "host")]
    #[test]
    fn stored_keymap_outranks_the_compiled_one_until_clear_layout() {
        use rmk_types::action::Action;
        use rmk_types::keycode::{HidKeyCode, KeyCode};

        use crate::keymap::KeymapData;

        let a = KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::A)));
        let b = KeyAction::Single(Action::Key(KeyCode::Hid(HidKeyCode::B)));
        let mut behavior = RuntimeBehaviorConfig::default();

        block_on(async {
            let mut storage = new_storage(async_flash_wrapper(Part::new())).await;
            storage
                .put(StorageItem::KeymapSegment {
                    layer: 0,
                    row: 0,
                    col: 0,
                    actions: heapless::Vec::from_iter([a]),
                })
                .await
                .unwrap();
            storage
                .put(StorageItem::ConnectionType(ConnectionType::Ble))
                .await
                .unwrap();

            // A reboot into a firmware compiled with the other keymap: the stored edit still wins.
            let (flash, _) = storage.flash.destroy();
            let mut storage = new_storage(flash).await;
            let mut data = KeymapData::new([[[b]]]);
            storage.read_layout(&mut data, &mut behavior).await.unwrap();
            assert_eq!(data.keymap[0][0][0], a);

            // `clear_layout` hands the compiled-in layout the win, and keeps the pairing.
            let clear_layout = RuntimeStorageConfig {
                clear_layout: true,
                ..RuntimeStorageConfig::default()
            };
            let (flash, _) = storage.flash.destroy();
            let mut storage = new_storage_configured(flash, &clear_layout).await;
            assert!(storage.clear_layout, "a matching schema arms the layout rewrite");
            storage.write_layout(&mut KeymapData::new([[[b]]]), &behavior).await;

            let mut data = KeymapData::new([[[a]]]);
            storage.read_layout(&mut data, &mut behavior).await.unwrap();
            assert_eq!(data.keymap[0][0][0], b);
            assert!(matches!(
                storage.fetch(StorageKey::ConnectionType).await,
                Ok(Some(StorageValue::ConnectionType(ConnectionType::Ble)))
            ));
        });
    }

    /// A `clear_layout` boot leaves every macro chunk in flash, so a later save must also
    /// write the chunks it empties, or the next boot loads the defaults' bytes back.
    #[cfg(feature = "host")]
    #[test]
    fn macro_edit_after_clear_layout_survives_the_next_boot() {
        use rmk_types::keyboard_macros::MacroOp;

        use crate::config::PositionalConfig;
        use crate::core_traits::Runnable;
        use crate::keymap::{KeyMap, KeymapData};

        // 40 characters, so the default spills into chunk 1.
        static LONG: [MacroOp; 40] = [MacroOp::Char(b'a'); 40];
        static DEFAULTS: [&[MacroOp]; 1] = [&LONG];
        let behavior = || RuntimeBehaviorConfig {
            keyboard_macros: &DEFAULTS,
            ..RuntimeBehaviorConfig::default()
        };
        let positional = PositionalConfig::<1, 1>::default();
        let clear_layout = RuntimeStorageConfig {
            clear_layout: true,
            ..RuntimeStorageConfig::default()
        };

        block_on(async {
            // The first boot writes this firmware's schema, so the second honours `clear_layout`.
            let storage = new_storage(async_flash_wrapper(Part::new())).await;
            let (flash, _) = storage.flash.destroy();
            let mut storage = new_storage_configured(flash, &clear_layout).await;
            let mut data = KeymapData::new([[[KeyAction::No]]]);
            let mut b = behavior();
            let keymap = KeyMap::new_from_storage(&mut data, Some(&mut storage), &mut b, &positional).await;

            // The host shortens macro 0, emptying chunk 1.
            let mut shorter = [0u8; 2 * MACRO_CHUNK_SIZE];
            shorter[0] = b'b';
            crate::test_support::clear_flash_channel();
            let save = async {
                let changed = keymap.macros(|m| m.write(0, &shorter));
                crate::keyboard::macros::persist(&keymap, changed).await.unwrap();
                keymap.macros(|m| m.bytes().to_vec())
            };
            let saved = match select(storage.run(), save).await {
                Either::First(never) => never,
                Either::Second(bytes) => bytes,
            };

            let (flash, _) = storage.flash.destroy();
            let mut storage = new_storage(flash).await;
            let mut data = KeymapData::new([[[KeyAction::No]]]);
            let mut b = behavior();
            let keymap = KeyMap::new_from_storage(&mut data, Some(&mut storage), &mut b, &positional).await;
            assert_eq!(keymap.macros(|m| m.bytes().to_vec()), saved);
        });
    }

    /// A host write lands as one item per row segment it touches, neighbours included, and a
    /// store read back on a narrower board keeps the cells that still exist.
    #[cfg(feature = "host")]
    #[test]
    fn keymap_writes_persist_whole_row_segments() {
        use rmk_types::action::Action;
        use rmk_types::keycode::{HidKeyCode, KeyCode};

        use crate::config::PositionalConfig;
        use crate::core_traits::Runnable;
        use crate::host::context::KeyboardContext;
        use crate::keymap::{KeyMap, KeymapData};

        const COLS: usize = KEYMAP_SEGMENT_KEYS + 2;
        let key = |code| KeyAction::Single(Action::Key(KeyCode::Hid(code)));
        let (a, b, c) = (key(HidKeyCode::A), key(HidKeyCode::B), key(HidKeyCode::C));

        block_on(async {
            let mut storage = new_storage(async_flash_wrapper(Part::new())).await;
            let mut data = KeymapData::new([[[a; COLS]; 2]; 2]);
            let mut behavior = RuntimeBehaviorConfig::default();
            let positional = PositionalConfig::<2, COLS>::default();
            let keymap = KeyMap::new_from_storage(&mut data, Some(&mut storage), &mut behavior, &positional).await;
            let ctx = KeyboardContext::new(&keymap);

            // Eight cells from the last two columns of the first segment: they end row 0 across
            // both of its segments and open row 1. Then one key in the last layer's last segment.
            crate::test_support::clear_flash_channel();
            let write = async {
                ctx.set_actions(KEYMAP_SEGMENT_KEYS - 2, [b; 8]).await.unwrap();
                ctx.set_action(1, 1, COLS as u8 - 1, c).await.unwrap();
            };
            match select(storage.run(), write).await {
                Either::First(never) => never,
                Either::Second(()) => {}
            }

            let mut stored = heapless::Vec::<_, 8>::new();
            let mut items = storage.flash.fetch_all_items(&mut storage.buffer).await.unwrap();
            let mut buffer = [0; BUFFER_SIZE];
            while let Some((key, value)) = items.next::<StorageValue>(&mut buffer).await.unwrap() {
                if let (StorageKey::KeymapSegment { layer, row, col }, StorageValue::KeymapSegment(actions)) =
                    (key, value)
                {
                    stored.push((layer, row, col as usize, actions.len())).unwrap();
                }
            }
            assert_eq!(
                stored.as_slice(),
                [
                    (0, 0, 0, KEYMAP_SEGMENT_KEYS),
                    (0, 0, KEYMAP_SEGMENT_KEYS, 2),
                    (0, 1, 0, KEYMAP_SEGMENT_KEYS),
                    (1, 1, KEYMAP_SEGMENT_KEYS, 2),
                ]
            );

            // The next boot compiles in another default and one column fewer.
            let (flash, _) = storage.flash.destroy();
            let mut storage = new_storage(flash).await;
            let mut data = KeymapData::new([[[c; COLS - 1]; 2]; 2]);
            storage.read_layout(&mut data, &mut behavior).await.unwrap();
            let mut row = [a; COLS - 1];
            row[KEYMAP_SEGMENT_KEYS - 2..].fill(b);
            assert_eq!(data.keymap[0][0], row);
            let mut row = [a; COLS - 1];
            row[..4].fill(b);
            row[KEYMAP_SEGMENT_KEYS] = c;
            assert_eq!(data.keymap[0][1], row);
            // Only the segment holding the edited key was stored, and that key's column is gone.
            let mut row = [c; COLS - 1];
            row[KEYMAP_SEGMENT_KEYS] = a;
            assert_eq!(data.keymap[1][1], row);
            assert_eq!(data.keymap[1][0], [c; COLS - 1]);
        });
    }

    /// Resending a stored row costs no flash write, but a row whose only change is a tap-hold
    /// profile is written: `KeyAction`'s `==` cannot see that difference.
    #[cfg(feature = "host")]
    #[test]
    fn an_unchanged_row_segment_is_not_stored_again() {
        use rmk_types::action::Action;

        use crate::core_traits::Runnable;

        let tap_hold = |profile| KeyAction::TapHold(Action::No, Action::No, profile);
        let segment = |profile| StorageItem::KeymapSegment {
            layer: 0,
            row: 0,
            col: 0,
            actions: heapless::Vec::from_iter([tap_hold(profile), KeyAction::No]),
        };
        assert_eq!(tap_hold(0), tap_hold(1));

        block_on(async {
            let part = Part::new();
            let mut storage = new_storage(async_flash_wrapper(part.clone())).await;
            crate::test_support::clear_flash_channel();
            let writes = async {
                store(segment(0)).await.unwrap();
                let stored = part.writes();
                store(segment(0)).await.unwrap();
                assert_eq!(part.writes(), stored, "an unchanged row was written again");
                store(segment(1)).await.unwrap();
                assert!(part.writes() > stored, "a tap-hold profile change was not written");
            };
            match select(storage.run(), writes).await {
                Either::First(never) => never,
                Either::Second(()) => {}
            }
            assert!(matches!(
                storage.fetch(StorageKey::KeymapSegment { layer: 0, row: 0, col: 0 }).await,
                Ok(Some(StorageValue::KeymapSegment(saved))) if matches!(saved[0], KeyAction::TapHold(_, _, 1))
            ));
        });
    }

    // Postcard tags are declaration positions: inserting or reordering a variant shifts every
    // later tag and misreads storage written by the same commit. Both enums are append-only.
    #[test]
    fn storage_variant_order_is_pinned() {
        use sequential_storage::map::Value;

        let keys = [
            StorageKey::StorageConfig,
            StorageKey::DefaultLayer,
            StorageKey::LayoutOption,
            StorageKey::BehaviorConfig,
            StorageKey::ConnectionType,
            #[cfg(feature = "host")]
            StorageKey::MacroChunk(5),
            #[cfg(feature = "host")]
            StorageKey::KeymapSegment {
                layer: 2,
                row: 3,
                col: 16,
            },
            #[cfg(feature = "host")]
            StorageKey::Encoder { layer: 1, idx: 5 },
            #[cfg(feature = "host")]
            StorageKey::Combo(6),
            #[cfg(feature = "host")]
            StorageKey::Fork(7),
            #[cfg(feature = "host")]
            StorageKey::Morse(8),
            #[cfg(all(feature = "_ble", feature = "split"))]
            StorageKey::PeerAddress(9),
            #[cfg(feature = "_ble")]
            StorageKey::ActiveBleProfile,
            #[cfg(feature = "_ble")]
            StorageKey::BondInfo(10),
            StorageKey::UserData(11),
            #[cfg(all(feature = "lighting", feature = "rynk"))]
            StorageKey::LightingSceneTable,
            #[cfg(all(feature = "lighting", feature = "rynk"))]
            StorageKey::LightingSceneShard(0),
            #[cfg(all(feature = "lighting", feature = "rynk"))]
            StorageKey::LightingRuntimeConditionalSceneTable,
            #[cfg(all(feature = "lighting", feature = "rynk"))]
            StorageKey::LightingRuntimeConditionalSceneShard(0),
            #[cfg(all(feature = "lighting", feature = "rynk"))]
            StorageKey::LightingExtensionState,
            #[cfg(all(feature = "lighting", feature = "rynk"))]
            StorageKey::LightingExtensionOverlay,
            #[cfg(all(feature = "lighting", feature = "rynk"))]
            StorageKey::LightingRuntimeConditionalSceneTableV2,
            #[cfg(all(feature = "lighting", feature = "rynk"))]
            StorageKey::LightingRuntimeConditionalSceneShardV2(0),
            #[cfg(all(feature = "lighting", feature = "rynk"))]
            StorageKey::LightingSceneCommit,
            #[cfg(all(feature = "lighting", feature = "rynk"))]
            StorageKey::LightingSceneShardB(0),
            #[cfg(all(feature = "lighting", feature = "rynk"))]
            StorageKey::LightingRuntimeConditionalSceneCommit,
            #[cfg(all(feature = "lighting", feature = "rynk"))]
            StorageKey::LightingRuntimeConditionalSceneShardB(0),
            #[cfg(feature = "host")]
            StorageKey::MorseHoldTriggerPositions,
            StorageKey::UnicodeMode,
            #[cfg(feature = "rynk")]
            StorageKey::PointingConfig,
            #[cfg(feature = "host")]
            StorageKey::MorseProfile(9),
            #[cfg(feature = "host")]
            StorageKey::BehaviorOptions,
            #[cfg(feature = "host")]
            StorageKey::AutoMouseLayerConfigs,
            #[cfg(feature = "host")]
            StorageKey::MorseProfileName(12),
            #[cfg(feature = "_ble")]
            StorageKey::BleName,
            #[cfg(all(feature = "lighting", feature = "rynk"))]
            StorageKey::LightingWakeLayers,
            #[cfg(feature = "rynk")]
            StorageKey::LayerMetadata(9),
            #[cfg(all(feature = "lighting", feature = "rynk"))]
            StorageKey::LightingRuntimeConditionalSceneTableV3,
            #[cfg(all(feature = "lighting", feature = "rynk"))]
            StorageKey::LightingRuntimeConditionalSceneShardV3(0),
            #[cfg(all(feature = "lighting", feature = "rynk"))]
            StorageKey::LightingOutputMode,
            #[cfg(all(feature = "lighting", feature = "rynk"))]
            StorageKey::LightingExtensionParams { effect: 1, offset: 2 },
            #[cfg(all(feature = "lighting", feature = "rynk"))]
            StorageKey::LightingRuleShardV4(0),
            #[cfg(all(feature = "lighting", feature = "rynk"))]
            StorageKey::LightingRuleShardV4B(0),
            #[cfg(feature = "_ble")]
            StorageKey::AutoSwitchTransport,
        ];
        let mut buffer = [0u8; 64];
        for (tag, key) in keys.iter().enumerate() {
            let size = MapKey::serialize_into(key, &mut buffer).unwrap();
            assert_eq!(buffer[0], tag as u8, "{key:?}");
            assert_eq!(MapKey::deserialize_from(&buffer[..size]).unwrap(), (*key, size));
        }

        let data = [
            STALE_CONFIG,
            StorageValue::DefaultLayer(0),
            StorageValue::LayoutOption(0),
            StorageValue::BehaviorConfig((&RuntimeBehaviorConfig::default()).into()),
            StorageValue::ConnectionType(ConnectionType::Usb),
            #[cfg(feature = "host")]
            StorageValue::MacroChunk([0; MACRO_CHUNK_SIZE]),
            #[cfg(feature = "host")]
            StorageValue::KeymapSegment(heapless::Vec::new()),
            #[cfg(feature = "host")]
            StorageValue::EncoderAction(EncoderAction::default()),
            #[cfg(feature = "host")]
            StorageValue::Combo(ComboConfig::empty()),
            #[cfg(feature = "host")]
            StorageValue::Fork(Fork::default()),
            #[cfg(feature = "host")]
            StorageValue::Morse(Morse::default()),
            #[cfg(all(feature = "_ble", feature = "split"))]
            StorageValue::PeerAddress(PeerAddress::new(0, false, [0; 6])),
            #[cfg(feature = "_ble")]
            StorageValue::BondInfo(ProfileInfo::default()),
            #[cfg(feature = "_ble")]
            StorageValue::ActiveBleProfile(0),
            StorageValue::UserData(heapless::Vec::new()),
            #[cfg(all(feature = "lighting", feature = "rynk"))]
            StorageValue::LightingSceneTable(LightingSceneTableRecord {
                len: 0,
                policy: LightingLayerPolicy::EffectiveOnly,
            }),
            #[cfg(all(feature = "lighting", feature = "rynk"))]
            StorageValue::LightingSceneShard(heapless::Vec::new()),
            #[cfg(all(feature = "lighting", feature = "rynk"))]
            StorageValue::LightingRuntimeConditionalSceneTable(0),
            #[cfg(all(feature = "lighting", feature = "rynk"))]
            StorageValue::LightingRuntimeConditionalSceneShard(heapless::Vec::new()),
            #[cfg(all(feature = "lighting", feature = "rynk"))]
            StorageValue::LightingExtensionState(LightingExtensionRecord {
                effect: 0,
                palette: 0,
                value: 0,
                speed: 0,
                param_len: 0,
                params: [0; LIGHTING_EXTENSION_PARAM_CHUNK],
            }),
            #[cfg(all(feature = "lighting", feature = "rynk"))]
            StorageValue::LightingExtensionOverlay(LightingExtensionOverlayRecord {
                effect: None,
                param_len: 0,
                params: [0; LIGHTING_EXTENSION_PARAM_CHUNK],
            }),
            #[cfg(all(feature = "lighting", feature = "rynk"))]
            StorageValue::LightingRuntimeConditionalSceneTableV2(0),
            #[cfg(all(feature = "lighting", feature = "rynk"))]
            StorageValue::LightingRuntimeConditionalSceneShardV2(heapless::Vec::new()),
            #[cfg(all(feature = "lighting", feature = "rynk"))]
            StorageValue::LightingSceneCommit(LightingSceneCommitRecord {
                generation: LightingGeneration::A,
                len: 0,
                policy: LightingLayerPolicy::EffectiveOnly,
                digest: 0,
            }),
            #[cfg(all(feature = "lighting", feature = "rynk"))]
            StorageValue::LightingRuntimeConditionalSceneCommit(LightingRuntimeConditionalSceneCommitRecord {
                generation: LightingGeneration::A,
                len: 0,
                digest: 0,
            }),
            #[cfg(feature = "host")]
            StorageValue::MorseHoldTriggerPositions(HoldTriggerPositions::new()),
            StorageValue::UnicodeMode(UnicodeMode::Linux),
            #[cfg(feature = "rynk")]
            StorageValue::PointingConfig(PointingConfig::default()),
            #[cfg(feature = "host")]
            StorageValue::MorseProfile(MorseProfile::default()),
            #[cfg(feature = "host")]
            StorageValue::BehaviorOptions((&RuntimeBehaviorConfig::default()).into()),
            #[cfg(feature = "host")]
            StorageValue::AutoMouseLayerConfigs(heapless::Vec::new()),
            #[cfg(feature = "host")]
            StorageValue::MorseProfileName(MorseProfileName::new()),
            #[cfg(feature = "_ble")]
            StorageValue::BleName(BleName {
                template: heapless::String::new(),
            }),
            #[cfg(feature = "host")]
            StorageValue::PositionCombo(rmk_types::combo::PositionCombo::new(
                core::iter::empty(),
                rmk_types::action::KeyAction::No,
                u32::MAX,
            )),
            #[cfg(all(feature = "lighting", feature = "rynk"))]
            StorageValue::LightingWakeLayers(0),
            #[cfg(feature = "rynk")]
            StorageValue::LayerMetadata(LayerMetadata::vacant()),
            #[cfg(all(feature = "lighting", feature = "rynk"))]
            StorageValue::LightingRuntimeConditionalSceneTableV3(0),
            #[cfg(all(feature = "lighting", feature = "rynk"))]
            StorageValue::LightingRuntimeConditionalSceneShardV3(heapless::Vec::new()),
            #[cfg(all(feature = "lighting", feature = "rynk"))]
            StorageValue::LightingOutputMode(LightingOutputRecord {
                mode: rmk_types::protocol::rynk::LightingOutputMode::PoweredOnly,
                #[cfg(feature = "lighting_persist_brightness")]
                brightness: 0,
            }),
            #[cfg(all(feature = "lighting", feature = "rynk"))]
            StorageValue::LightingExtensionParams(LightingExtensionParamsRecord {
                effect: 0,
                offset: 0,
                len: 0,
                values: [0; LIGHTING_EXTENSION_PARAM_CHUNK],
            }),
            #[cfg(all(feature = "lighting", feature = "rynk"))]
            StorageValue::LightingRuleShardV4(heapless::Vec::new()),
            #[cfg(feature = "_ble")]
            StorageValue::AutoSwitchTransport(false),
        ];
        let mut buffer = [0u8; BUFFER_SIZE];
        for (tag, item) in data.iter().enumerate() {
            Value::serialize_into(item, &mut buffer).unwrap();
            assert_eq!(buffer[0], tag as u8, "{item:?}");
        }
    }

    // A stored LayoutOption must reach the Vial GUI after a power cycle: `read_layout` restores it
    // into `KeymapData`, `KeyMap::new` copies it where `GetKeyboardValue` reads. Drop either, get 0.
    #[cfg(feature = "vial")]
    #[test]
    fn layout_option_restored_from_storage() {
        use crate::config::BehaviorConfig;
        use crate::keymap::{KeyMap, KeymapData};

        block_on(async {
            // A matching config item keeps the stored records across the boot.
            let flash = seeded(&[
                (StorageKey::StorageConfig, StorageValue::StorageConfig(SCHEMA_HASH)),
                (StorageKey::LayoutOption, StorageValue::LayoutOption(42)),
            ])
            .await;
            let mut storage = new_storage(flash).await;

            let mut data = KeymapData::new([[[KeyAction::No]]]);
            let mut behavior = BehaviorConfig::default();
            storage.read_layout(&mut data, &mut behavior).await.unwrap();

            let positional = crate::config::PositionalConfig::<1, 1>::default();
            let keymap = KeyMap::new(&mut data, &mut behavior, &positional).await;

            assert_eq!(keymap.layout_option(), 42);
        });
    }

    #[cfg(all(feature = "lighting", feature = "rynk"))]
    #[test]
    fn legacy_runtime_conditional_records_load_without_connection_condition() {
        block_on(async {
            let legacy = LightingConditionalSceneCell {
                conditions: rmk_types::protocol::rynk::LightingConditionSet {
                    layer: Some(rmk_types::protocol::rynk::LightingLayerCondition { layer: 2, active: true }),
                    battery: None,
                    output_mode: None,
                },
                led_id: rmk_types::protocol::rynk::LightingLedId(42),
                effect: rmk_types::protocol::rynk::LightingEffect::Solid {
                    color: rmk_types::protocol::rynk::LightingRgb8 { r: 1, g: 2, b: 3 },
                },
            };
            let mut shard = heapless::Vec::<LightingConditionalSceneCell, LIGHTING_CONDITIONAL_SCENE_CHUNK_SIZE>::new();
            shard.push(legacy).unwrap();
            // Written by firmware from before the extended cell existed.
            let flash = seeded(&[
                (StorageKey::StorageConfig, StorageValue::StorageConfig(SCHEMA_HASH)),
                (
                    StorageKey::LightingRuntimeConditionalSceneTable,
                    StorageValue::LightingRuntimeConditionalSceneTable(1),
                ),
                (
                    StorageKey::LightingRuntimeConditionalSceneShard(0),
                    StorageValue::LightingRuntimeConditionalSceneShard(shard),
                ),
            ])
            .await;
            let mut storage = new_storage(flash).await;

            let mut loaded = heapless::Vec::<LightingRule, 4>::new();
            storage.read_lighting_runtime_conditional_scenes(&mut loaded).await;

            assert_eq!(loaded.len(), 1);
            let expected = LightingRule::from_advanced(LightingAdvancedConditionalSceneCell {
                cell: legacy,
                connection: None,
                effects: None,
                layers: None,
                indicators: None,
            })
            .unwrap();
            assert_eq!(loaded[0], expected);
        });
    }

    #[cfg(all(feature = "lighting", feature = "rynk"))]
    #[test]
    fn runtime_conditional_commit_empties_the_legacy_table() {
        block_on(async {
            let flash = seeded(&[
                (StorageKey::StorageConfig, StorageValue::StorageConfig(SCHEMA_HASH)),
                (
                    StorageKey::LightingRuntimeConditionalSceneTable,
                    StorageValue::LightingRuntimeConditionalSceneTable(3),
                ),
                (
                    StorageKey::LightingRuntimeConditionalSceneTableV2,
                    StorageValue::LightingRuntimeConditionalSceneTableV2(2),
                ),
                (
                    StorageKey::LightingRuntimeConditionalSceneTableV3,
                    StorageValue::LightingRuntimeConditionalSceneTableV3(4),
                ),
            ])
            .await;
            let mut storage = new_storage(flash).await;

            let mut write = LightingTableWrite::new();
            storage
                .commit_lighting_runtime_conditional_scenes(&mut write, 1)
                .await
                .unwrap();
            assert!(matches!(
                storage.fetch(StorageKey::LightingRuntimeConditionalSceneTableV3).await,
                Ok(Some(StorageValue::LightingRuntimeConditionalSceneTableV3(0)))
            ));
            assert!(matches!(
                storage.fetch(StorageKey::LightingRuntimeConditionalSceneTableV2).await,
                Ok(Some(StorageValue::LightingRuntimeConditionalSceneTableV2(0)))
            ));

            assert!(matches!(
                storage.fetch(StorageKey::LightingRuntimeConditionalSceneCommit).await,
                Ok(Some(StorageValue::LightingRuntimeConditionalSceneCommit(
                    LightingRuntimeConditionalSceneCommitRecord { len: 1, .. }
                )))
            ));
            assert!(
                matches!(
                    storage.fetch(StorageKey::LightingRuntimeConditionalSceneTable).await,
                    Ok(Some(StorageValue::LightingRuntimeConditionalSceneTable(0)))
                ),
                "a downgraded firmware must see an empty legacy table"
            );
        });
    }

    #[cfg(all(feature = "lighting", feature = "rynk"))]
    #[test]
    fn advanced_runtime_conditional_records_preserve_connection_condition() {
        block_on(async {
            let cell = LightingAdvancedConditionalSceneCell {
                cell: LightingConditionalSceneCell {
                    conditions: rmk_types::protocol::rynk::LightingConditionSet {
                        layer: None,
                        battery: None,
                        output_mode: None,
                    },
                    led_id: rmk_types::protocol::rynk::LightingLedId(7),
                    effect: rmk_types::protocol::rynk::LightingEffect::Solid {
                        color: rmk_types::protocol::rynk::LightingRgb8 { r: 4, g: 5, b: 6 },
                    },
                },
                connection: Some(rmk_types::protocol::rynk::LightingConnectionCondition {
                    transport: Some(rmk_types::protocol::rynk::LightingActiveTransport::Ble),
                    profile: Some(4),
                    ble_state: Some(rmk_types::ble::BleState::Advertising),
                    bonded: None,
                    usb_connected: None,
                }),
                effects: None,
                layers: None,
                indicators: None,
            };
            let mut shard = heapless::Vec::<
                LightingAdvancedConditionalSceneCell,
                LIGHTING_ADVANCED_CONDITIONAL_SCENE_CHUNK_SIZE,
            >::new();
            shard.push(cell).unwrap();
            let mut storage = new_storage(async_flash_wrapper(Part::new())).await;
            storage
                .put(StorageItem::LightingRuntimeConditionalSceneTableV3(1))
                .await
                .unwrap();
            storage
                .put(StorageItem::LightingRuntimeConditionalSceneShard {
                    generation: LightingGeneration::A,
                    index: 0,
                    cells: shard,
                })
                .await
                .unwrap();

            let mut loaded = heapless::Vec::<LightingRule, 4>::new();
            storage.read_lighting_runtime_conditional_scenes(&mut loaded).await;

            assert_eq!(loaded.as_slice(), &[LightingRule::from_advanced(cell).unwrap()]);
        });
    }

    #[cfg(all(feature = "lighting", feature = "rynk"))]
    #[test]
    fn v2_runtime_conditional_records_migrate_all_five_cells() {
        block_on(async {
            let cell = LightingExtendedConditionalSceneCell {
                cell: LightingConditionalSceneCell {
                    conditions: rmk_types::protocol::rynk::LightingConditionSet {
                        layer: None,
                        battery: None,
                        output_mode: None,
                    },
                    led_id: rmk_types::protocol::rynk::LightingLedId(7),
                    effect: rmk_types::protocol::rynk::LightingEffect::Solid {
                        color: rmk_types::protocol::rynk::LightingRgb8 { r: 4, g: 5, b: 6 },
                    },
                },
                connection: Some(rmk_types::protocol::rynk::LightingConnectionCondition {
                    transport: Some(rmk_types::protocol::rynk::LightingActiveTransport::Ble),
                    profile: Some(4),
                    ble_state: Some(rmk_types::ble::BleState::Advertising),
                    bonded: None,
                    usb_connected: None,
                }),
                effects: None,
            };
            let mut shard = heapless::Vec::<
                LightingExtendedConditionalSceneCell,
                LIGHTING_EXTENDED_CONDITIONAL_SCENE_CHUNK_SIZE,
            >::new();
            for _ in 0..LIGHTING_EXTENDED_CONDITIONAL_SCENE_CHUNK_SIZE {
                shard.push(cell).unwrap();
            }
            let flash = seeded(&[
                (StorageKey::StorageConfig, StorageValue::StorageConfig(SCHEMA_HASH)),
                (
                    StorageKey::LightingRuntimeConditionalSceneTableV2,
                    StorageValue::LightingRuntimeConditionalSceneTableV2(5),
                ),
                (
                    StorageKey::LightingRuntimeConditionalSceneShardV2(0),
                    StorageValue::LightingRuntimeConditionalSceneShardV2(shard),
                ),
            ])
            .await;
            let mut storage = new_storage(flash).await;

            let mut loaded = heapless::Vec::<LightingRule, 5>::new();
            storage.read_lighting_runtime_conditional_scenes(&mut loaded).await;

            let expected = LightingRule::from_advanced(cell.into()).unwrap();
            assert_eq!(loaded.len(), 5);
            assert!(loaded.iter().all(|rule| rule == &expected));
        });
    }

    #[cfg(all(feature = "lighting", feature = "rynk"))]
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    fn conditional_rule(led: u16) -> LightingRule {
        LightingRule::from_advanced(LightingAdvancedConditionalSceneCell {
            cell: LightingConditionalSceneCell {
                conditions: rmk_types::protocol::rynk::LightingConditionSet {
                    layer: None,
                    battery: None,
                    output_mode: None,
                },
                led_id: rmk_types::protocol::rynk::LightingLedId(led),
                effect: rmk_types::protocol::rynk::LightingEffect::Solid {
                    color: rmk_types::protocol::rynk::LightingRgb8 { r: 1, g: 2, b: 3 },
                },
            },
            connection: None,
            effects: None,
            layers: None,
            indicators: None,
        })
        .unwrap()
    }

    #[cfg(all(feature = "lighting", feature = "rynk"))]
    fn packed_rules(rules: &[LightingRule]) -> heapless::Vec<u8, LIGHTING_RULE_SHARD_BYTES> {
        let mut packed = heapless::Vec::new();
        for rule in rules {
            let encoded = postcard::to_vec::<_, LIGHTING_RULE_SHARD_BYTES>(rule).unwrap();
            packed.extend_from_slice(&encoded).unwrap();
        }
        packed
    }

    #[cfg(all(feature = "lighting", feature = "rynk"))]
    #[test]
    fn lighting_preferences_survive_storage_reopen_without_selection() {
        block_on(async {
            let mut storage = new_storage(async_flash_wrapper(Part::new())).await;
            let mode = LightingOutputRecord {
                mode: rmk_types::protocol::rynk::LightingOutputMode::PoweredOnly,
                #[cfg(feature = "lighting_persist_brightness")]
                brightness: 77,
            };
            let record = LightingExtensionParamsRecord {
                effect: 7,
                offset: 0,
                len: 2,
                values: [77; LIGHTING_EXTENSION_PARAM_CHUNK],
            };
            storage.put(StorageItem::LightingOutputMode(mode)).await.unwrap();
            storage.put(StorageItem::LightingExtensionParams(record)).await.unwrap();
            let (flash, _) = storage.flash.destroy();
            let mut reopened = new_storage(flash).await;
            assert_eq!(reopened.read_lighting_output().await, Some(mode));
            assert_eq!(reopened.read_lighting_extension_params(7, 0).await, Some(record));
            assert_eq!(reopened.read_lighting_extension_params(6, 0).await, None);
            assert_eq!(reopened.read_lighting_extension_params(7, 8).await, None);
        });
    }

    #[cfg(all(feature = "lighting", feature = "rynk"))]
    #[test]
    fn v4_runtime_rules_replace_v3_and_downgrade_to_an_empty_legacy_table() {
        block_on(async {
            let mut storage = new_storage(async_flash_wrapper(Part::new())).await;
            storage
                .put(StorageItem::LightingRuntimeConditionalSceneTableV3(1))
                .await
                .unwrap();
            let mut legacy = heapless::Vec::new();
            legacy.push(conditional_rule(7).to_advanced().unwrap()).unwrap();
            storage
                .put(StorageItem::LightingRuntimeConditionalSceneShard {
                    generation: LightingGeneration::A,
                    index: 0,
                    cells: legacy,
                })
                .await
                .unwrap();

            let mut loaded = heapless::Vec::<LightingRule, 4>::new();
            storage.read_lighting_runtime_conditional_scenes(&mut loaded).await;
            assert_eq!(loaded.as_slice(), &[conditional_rule(7)]);

            let rules = [conditional_rule(8), conditional_rule(9)];
            let mut write = LightingTableWrite::new();
            storage
                .store_lighting_rule_shard(&mut write, 0, packed_rules(&rules))
                .await
                .unwrap();
            storage
                .commit_lighting_runtime_conditional_scenes(&mut write, rules.len() as u16)
                .await
                .unwrap();

            let mut loaded = heapless::Vec::<LightingRule, 4>::new();
            storage.read_lighting_runtime_conditional_scenes(&mut loaded).await;
            assert_eq!(loaded.as_slice(), &rules);
            assert!(matches!(
                storage.fetch(StorageKey::LightingRuntimeConditionalSceneTableV3).await,
                Ok(Some(StorageValue::LightingRuntimeConditionalSceneTableV3(0)))
            ));
            assert!(matches!(
                storage.fetch(StorageKey::LightingRuntimeConditionalSceneShardB(0)).await,
                Ok(Some(StorageValue::LightingRuntimeConditionalSceneShardV3(cells))) if cells.is_empty()
            ));
        });
    }

    #[cfg(all(feature = "lighting", feature = "rynk"))]
    #[test]
    fn full_v4_rule_shard_fits_the_storage_scratch_buffer() {
        block_on(async {
            let mut storage = new_storage(async_flash_wrapper(Part::new())).await;
            storage
                .put(StorageItem::LightingRuleShard {
                    generation: LightingGeneration::A,
                    index: 0,
                    rules: heapless::Vec::from_slice(&[0x5a; LIGHTING_RULE_SHARD_BYTES]).unwrap(),
                })
                .await
                .unwrap();
            assert!(matches!(
                storage.fetch(StorageKey::LightingRuleShardV4(0)).await,
                Ok(Some(StorageValue::LightingRuleShardV4(bytes))) if bytes.len() == LIGHTING_RULE_SHARD_BYTES
            ));
        });
    }

    #[cfg(all(feature = "lighting", feature = "rynk"))]
    #[test]
    fn v4_rules_stream_in_table_order_without_a_table_buffer() {
        block_on(async {
            let mut storage = new_storage(async_flash_wrapper(Part::new())).await;
            let rules = [conditional_rule(1), conditional_rule(2), conditional_rule(3)];
            let mut write = LightingTableWrite::new();
            storage
                .store_lighting_rule_shard(&mut write, 0, packed_rules(&rules[..2]))
                .await
                .unwrap();
            storage
                .store_lighting_rule_shard(&mut write, 1, packed_rules(&rules[2..]))
                .await
                .unwrap();
            storage
                .commit_lighting_runtime_conditional_scenes(&mut write, rules.len() as u16)
                .await
                .unwrap();

            let mut streamed = heapless::Vec::<LightingRule, 4>::new();
            let yielded = storage
                .stream_lighting_runtime_conditional_scenes(4, |rule| streamed.push(rule).unwrap())
                .await;
            assert_eq!(yielded, 3);
            assert_eq!(streamed.as_slice(), &rules);

            let mut bounded = heapless::Vec::<LightingRule, 4>::new();
            let yielded = storage
                .stream_lighting_runtime_conditional_scenes(2, |rule| bounded.push(rule).unwrap())
                .await;
            assert_eq!(yielded, 2);
            assert_eq!(bounded.as_slice(), &rules[..2]);
        });
    }

    #[cfg(all(feature = "lighting", feature = "rynk"))]
    #[test]
    fn torn_v4_rule_table_streams_nothing() {
        block_on(async {
            let mut storage = new_storage(async_flash_wrapper(Part::new())).await;
            let rules = [conditional_rule(1), conditional_rule(2)];
            let mut write = LightingTableWrite::new();
            storage
                .store_lighting_rule_shard(&mut write, 0, packed_rules(&rules))
                .await
                .unwrap();
            storage
                .commit_lighting_runtime_conditional_scenes(&mut write, rules.len() as u16)
                .await
                .unwrap();
            let Ok(Some(StorageValue::LightingRuntimeConditionalSceneCommit(mut commit))) =
                storage.fetch(StorageKey::LightingRuntimeConditionalSceneCommit).await
            else {
                panic!("table was committed");
            };
            commit.digest ^= 1;
            storage
                .put(StorageItem::LightingRuntimeConditionalSceneCommit(commit))
                .await
                .unwrap();

            let mut installed = 0;
            let yielded = storage
                .stream_lighting_runtime_conditional_scenes(4, |_| installed += 1)
                .await;
            assert_eq!((yielded, installed), (0, 0));
            let mut loaded = heapless::Vec::<LightingRule, 4>::new();
            storage.read_lighting_runtime_conditional_scenes(&mut loaded).await;
            assert!(loaded.is_empty());
        });
    }

    #[cfg(all(feature = "lighting", feature = "rynk"))]
    fn scene_shard(index: u8, value: u8, len: usize) -> heapless::Vec<LightingSceneCell, LIGHTING_SCENE_CHUNK_SIZE> {
        use rmk_types::protocol::rynk::{LightingEffect, LightingLedId, LightingRgb8};
        (0..len)
            .map(|id| LightingSceneCell {
                layer: 0,
                led_id: LightingLedId(index as u16 * LIGHTING_SCENE_CHUNK_SIZE as u16 + id as u16),
                effect: LightingEffect::Solid {
                    color: LightingRgb8 { r: value, g: 0, b: 0 },
                },
            })
            .collect()
    }

    /// Loaded scene cells as `(policy, red values)`, the value marking which
    /// rewrite a cell came from.
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    async fn loaded_scenes(storage: &mut Storage<TestFlash>) -> (Option<LightingLayerPolicy>, Vec<u8>) {
        use rmk_types::protocol::rynk::LightingEffect;
        let mut cells = heapless::Vec::<LightingSceneCell, 32>::new();
        let policy = storage.read_lighting_scenes(&mut cells).await;
        let values = cells
            .iter()
            .map(|cell| match cell.effect {
                LightingEffect::Solid { color } => color.r,
                _ => 0,
            })
            .collect();
        (policy, values)
    }

    /// Power loss between the shard writes of a rewrite must restore the
    /// previous table whole, whether that table predates commit records or
    /// was committed by one.
    #[cfg(all(feature = "lighting", feature = "rynk"))]
    #[test]
    fn scene_rewrite_commits_a_generation_and_survives_interruption() {
        block_on(async {
            let mut storage = new_storage(async_flash_wrapper(Part::new())).await;
            // Written by firmware without commit records.
            for index in 0..2 {
                storage
                    .put(StorageItem::LightingSceneShard {
                        generation: LightingGeneration::A,
                        index,
                        cells: scene_shard(index, 1, LIGHTING_SCENE_CHUNK_SIZE),
                    })
                    .await
                    .unwrap();
            }
            storage
                .put(StorageItem::LightingSceneTable(LightingSceneTableRecord {
                    len: 2 * LIGHTING_SCENE_CHUNK_SIZE as u16,
                    policy: LightingLayerPolicy::EffectiveOnly,
                }))
                .await
                .unwrap();
            assert_eq!(
                loaded_scenes(&mut storage).await,
                (Some(LightingLayerPolicy::EffectiveOnly), vec![1; 16])
            );

            // The first rewrite stops after one shard.
            let mut write = LightingTableWrite::new();
            storage
                .store_lighting_scene_shard(&mut write, 0, scene_shard(0, 2, LIGHTING_SCENE_CHUNK_SIZE))
                .await
                .unwrap();
            assert_eq!(
                loaded_scenes(&mut storage).await,
                (Some(LightingLayerPolicy::EffectiveOnly), vec![1; 16])
            );

            let mut write = LightingTableWrite::new();
            for index in 0..2 {
                storage
                    .store_lighting_scene_shard(&mut write, index, scene_shard(index, 2, LIGHTING_SCENE_CHUNK_SIZE))
                    .await
                    .unwrap();
            }
            storage
                .commit_lighting_scenes(&mut write, 16, LightingLayerPolicy::ActiveStack)
                .await
                .unwrap();
            assert_eq!(
                loaded_scenes(&mut storage).await,
                (Some(LightingLayerPolicy::ActiveStack), vec![2; 16])
            );
            assert!(matches!(
                storage.fetch(StorageKey::LightingSceneTable).await,
                Ok(Some(StorageValue::LightingSceneTable(LightingSceneTableRecord {
                    len: 0,
                    ..
                })))
            ));

            // The next rewrite goes back to the first generation's keys and
            // is again cut short: the committed generation is untouched.
            let mut write = LightingTableWrite::new();
            storage
                .store_lighting_scene_shard(&mut write, 0, scene_shard(0, 3, LIGHTING_SCENE_CHUNK_SIZE))
                .await
                .unwrap();
            assert_eq!(
                loaded_scenes(&mut storage).await,
                (Some(LightingLayerPolicy::ActiveStack), vec![2; 16])
            );

            // A shorter table commits over the leftover shard.
            let mut write = LightingTableWrite::new();
            storage
                .store_lighting_scene_shard(&mut write, 0, scene_shard(0, 4, 5))
                .await
                .unwrap();
            storage
                .commit_lighting_scenes(&mut write, 5, LightingLayerPolicy::ActiveStack)
                .await
                .unwrap();
            assert_eq!(
                loaded_scenes(&mut storage).await,
                (Some(LightingLayerPolicy::ActiveStack), vec![4; 5])
            );
        });
    }

    #[cfg(all(feature = "lighting", feature = "rynk"))]
    #[test]
    fn runtime_conditional_rewrite_reads_only_the_committed_generation() {
        block_on(async {
            let cell = |led: u16| LightingAdvancedConditionalSceneCell {
                cell: LightingConditionalSceneCell {
                    conditions: rmk_types::protocol::rynk::LightingConditionSet {
                        layer: None,
                        battery: None,
                        output_mode: None,
                    },
                    led_id: rmk_types::protocol::rynk::LightingLedId(led),
                    effect: rmk_types::protocol::rynk::LightingEffect::Solid {
                        color: rmk_types::protocol::rynk::LightingRgb8 { r: 1, g: 2, b: 3 },
                    },
                },
                connection: None,
                effects: None,
                layers: None,
                indicators: None,
            };
            let shard = |led: u16| {
                let mut shard = heapless::Vec::<
                    LightingAdvancedConditionalSceneCell,
                    LIGHTING_ADVANCED_CONDITIONAL_SCENE_CHUNK_SIZE,
                >::new();
                shard.push(cell(led)).unwrap();
                shard
            };
            let mut storage = new_storage(async_flash_wrapper(Part::new())).await;
            storage
                .put(StorageItem::LightingRuntimeConditionalSceneTableV3(1))
                .await
                .unwrap();
            storage
                .put(StorageItem::LightingRuntimeConditionalSceneShard {
                    generation: LightingGeneration::A,
                    index: 0,
                    cells: shard(7),
                })
                .await
                .unwrap();
            let mut loaded = heapless::Vec::<LightingRule, 4>::new();
            storage.read_lighting_runtime_conditional_scenes(&mut loaded).await;
            assert_eq!(loaded.as_slice(), &[LightingRule::from_advanced(cell(7)).unwrap()]);

            let mut write = LightingTableWrite::new();
            storage
                .store_lighting_runtime_conditional_shard(&mut write, 0, shard(8))
                .await
                .unwrap();
            let mut loaded = heapless::Vec::<LightingRule, 4>::new();
            storage.read_lighting_runtime_conditional_scenes(&mut loaded).await;
            assert_eq!(loaded.as_slice(), &[LightingRule::from_advanced(cell(7)).unwrap()]);

            storage
                .commit_lighting_runtime_conditional_scenes(&mut write, 1)
                .await
                .unwrap();
            let mut loaded = heapless::Vec::<LightingRule, 4>::new();
            storage.read_lighting_runtime_conditional_scenes(&mut loaded).await;
            assert_eq!(loaded.as_slice(), &[LightingRule::from_advanced(cell(8)).unwrap()]);
            assert!(matches!(
                storage.fetch(StorageKey::LightingRuntimeConditionalSceneTableV3).await,
                Ok(Some(StorageValue::LightingRuntimeConditionalSceneTableV3(0)))
            ));
        });
    }
    /// A stored pointing configuration seeds the live one at boot.
    #[cfg(feature = "rynk")]
    #[test]
    fn pointing_configuration_restored_by_keymap_boot() {
        use crate::keymap::{KeyMap, KeymapData};

        block_on(async {
            let config = PointingConfig {
                revision: 17,
                ..Default::default()
            };
            let flash = seeded(&[
                (StorageKey::StorageConfig, StorageValue::StorageConfig(SCHEMA_HASH)),
                (StorageKey::PointingConfig, StorageValue::PointingConfig(config)),
            ])
            .await;
            let mut storage = new_storage(flash).await;
            let mut data = KeymapData::new([[[KeyAction::No]]]);
            let mut behavior = RuntimeBehaviorConfig::default();
            let positional = crate::config::PositionalConfig::<1, 1>::default();
            let _keymap = KeyMap::new_from_storage(&mut data, Some(&mut storage), &mut behavior, &positional).await;
            assert_eq!(crate::input_device::pointing_config::get(), config);
        });
    }
}
