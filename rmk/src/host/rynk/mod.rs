//! Rynk host service — RMK-native protocol server.
//!
//! `RynkService` dispatches requests against the keyboard state. Each connection
//! owns its framing and topic subscriptions until disconnection. Legacy lock
//! endpoints remain as inert wire-compatibility shims; command authorization is
//! controlled only by the keyboard's global maintenance mode.

mod handlers;
#[cfg(feature = "lighting")]
mod lighting;
mod topics;

use embassy_futures::select::{Either, select};
use embedded_io_async::{Read, Write};
#[cfg(all(feature = "lighting", feature = "lighting_legacy_conditional_scenes"))]
pub use lighting::install_lighting_runtime_conditional_scenes;
#[cfg(feature = "lighting")]
pub use lighting::{
    LightingProgramStore, LightingReplicationStatus, PeripheralReplicaStatus, RYNK_LIGHTING_TRANSACTION_CAPACITY,
    RemoteFrame, RemoteFramePort, RemoteFrameRequest, ReplicaDigests, ReplicationHealth, ReplicationMachineState,
    RynkLightingController, RynkLightingDescriptor, RynkLightingMailbox, RynkLightingReadback,
    StandardRynkLightingAdapter, install_lighting_rule, install_lighting_scenes,
};
use postcard::experimental::max_size::MaxSize;
use rmk_types::constants::RYNK_BUFFER_SIZE;
use rmk_types::protocol::rynk::{
    BuildInfo, Cmd, Deframer, DeviceDataDescriptor, DeviceDataRecord, FirmwareVersion, RYNK_HEADER_SIZE, RynkError,
    RynkMessage, command, encode_frame, max_wire_size,
};

use self::handlers::{serve, serve_bulk, serve_sync};
use self::topics::TopicSubscribers;
use super::context::KeyboardContext;
use crate::config::{DeviceConfig, RmkConfig};
use crate::keymap::KeyMap;

/// The `rmk` crate version baked into the firmware, so hosts can key
/// version-specific behavior off the library release, not the user's app.
pub const RMK_VERSION: FirmwareVersion = {
    const fn component(s: &str) -> u8 {
        let bytes = s.as_bytes();
        let mut i = 0;
        let mut value = 0u8;
        while i < bytes.len() {
            value = value * 10 + (bytes[i] - b'0');
            i += 1;
        }
        value
    }

    FirmwareVersion {
        major: component(env!("CARGO_PKG_VERSION_MAJOR")),
        minor: component(env!("CARGO_PKG_VERSION_MINOR")),
        patch: component(env!("CARGO_PKG_VERSION_PATCH")),
    }
};

/// String form of [`RMK_VERSION`] for application-defined build labels.
pub const RMK_VERSION_STRING: &str = env!("CARGO_PKG_VERSION");

const DEFAULT_BUILD_LABEL: &str = concat!("RMK v", env!("CARGO_PKG_VERSION"));

/// Copy a string into a bounded wire value without splitting UTF-8.
fn truncated<const N: usize>(s: &str) -> heapless::String<N> {
    let mut out = heapless::String::new();
    for c in s.chars() {
        if out.push(c).is_err() {
            break;
        }
    }
    out
}

/// A board's device-data namespace and the record reader behind it.
type DeviceDataSource = (DeviceDataDescriptor, fn(u8) -> Option<DeviceDataRecord>);

/// Transport-agnostic Rynk service.
pub struct RynkService<'a> {
    ctx: KeyboardContext<'a>,
    /// Device identity served by `GetDeviceInfo`.
    device: DeviceConfig<'static>,
    #[cfg(feature = "lighting")]
    lighting: Option<RynkLightingController<'a>>,
    /// Human-readable firmware identity served by `GetBuildInfo`.
    build_info: BuildInfo,
    /// Optional board-specific route to a split peripheral's bootloader.
    peripheral_bootloader: Option<fn(u8) -> Result<(), RynkError>>,
    /// Optional board-defined, machine-readable data source.
    device_data: Option<DeviceDataSource>,
    /// Compiled fallback metadata; persistent per-slot records override it.
    layer_names: &'static [Option<&'static str>],
}

/// Per-session state that has to outlive a single dispatch. Currently empty:
/// lighting overlay transactions are staged in [`RynkLightingMailbox`] so
/// sessions carry no overlay buffer.
struct RynkSession;

impl RynkSession {
    const fn new() -> Self {
        Self
    }
}

const _: () = core::assert!(core::mem::size_of::<RynkSession>() == 0);

impl<'a> RynkService<'a> {
    pub fn new(keymap: &'a KeyMap<'a>, config: &RmkConfig<'static>) -> Self {
        crate::state::initialize_maintenance_mode(config.lock_config.maintenance_mode_default);
        #[cfg(feature = "_ble")]
        crate::ble::name::initialize(config.ble_name.unwrap_or(config.device_config.product_name));
        let mut ctx = KeyboardContext::new(keymap);
        // Layout is fixed at macro expansion time, like Vial's keyboard-def.
        ctx.layout_blob = config.layout_blob;
        Self {
            ctx,
            device: config.device_config.clone(),
            #[cfg(feature = "lighting")]
            lighting: None,
            build_info: BuildInfo {
                label: truncated(DEFAULT_BUILD_LABEL),
            },
            peripheral_bootloader: None,
            device_data: None,
            layer_names: config.layer_names,
        }
    }

    /// Attach a concrete lighting controller. Merely compiling the lighting
    /// feature does not advertise support: discovery turns on only after this
    /// binding is present and its bridge task is running.
    #[cfg(feature = "lighting")]
    pub fn with_lighting(mut self, lighting: RynkLightingController<'a>) -> Self {
        self.lighting = Some(lighting);
        self
    }

    /// Replace the diagnostic build label advertised by `GetBuildInfo`.
    ///
    /// The label is for display and support diagnostics only. Protocol
    /// compatibility continues to use `GetVersion`.
    pub fn with_build_label(mut self, label: &str) -> Self {
        self.build_info.label = truncated(label);
        self
    }

    /// Attach a board-specific split-peripheral bootloader route.
    pub fn with_peripheral_bootloader(mut self, route: fn(u8) -> Result<(), RynkError>) -> Self {
        self.peripheral_bootloader = Some(route);
        self
    }

    /// Attach one board-defined device-data namespace.
    pub fn with_device_data(
        mut self,
        descriptor: DeviceDataDescriptor,
        record: fn(u8) -> Option<DeviceDataRecord>,
    ) -> Self {
        self.device_data = Some((descriptor, record));
        self
    }

    /// Whether `cmd` needs a storage write to persist its effect.
    fn needs_storage_write(cmd: Cmd) -> bool {
        #[cfg(feature = "_ble")]
        if cmd == Cmd::SetBleName {
            return true;
        }
        #[cfg(feature = "_ble")]
        if cmd == Cmd::SetAutoSwitchTransport {
            return true;
        }
        matches!(
            cmd,
            Cmd::SetKeyAction
                | Cmd::SetLayerMetadata
                | Cmd::SetDefaultLayer
                | Cmd::SetEncoderAction
                | Cmd::SetMacro
                | Cmd::SetCombo
                | Cmd::SetComboDefinition
                | Cmd::SetComboDefinitionBulk
                | Cmd::SetMorse
                | Cmd::SetFork
                | Cmd::SetBehaviorConfig
                | Cmd::SetKeymapBulk
                | Cmd::SetComboBulk
                | Cmd::SetMorseBulk
                | Cmd::SetMorseHoldTriggerPositions
                | Cmd::SetPointingConfig
                | Cmd::SetMorseProfile
                | Cmd::SetMorseProfileBulk
                | Cmd::SetBehaviorOptions
                | Cmd::SetAutoMouseLayerConfigs
        )
    }

    /// Whether the maintenance lock covers `cmd`. A command missing from both
    /// lists in [`Self::maintenance_policy`] is treated as locked, so a new
    /// endpoint cannot bypass the lock by omission.
    fn requires_maintenance_mode(cmd: Cmd) -> bool {
        Self::maintenance_policy(cmd).unwrap_or(true)
    }

    /// `Some(true)` for mutations and sensitive operations, `Some(false)` for
    /// plain reads, `None` for a command nobody has classified yet (the
    /// `every_endpoint_has_a_maintenance_policy` test keeps that set empty).
    fn maintenance_policy(cmd: Cmd) -> Option<bool> {
        match cmd {
            Cmd::Reboot
            | Cmd::BootloaderJump
            | Cmd::PeripheralBootloaderJump
            | Cmd::StorageReset
            | Cmd::GetMatrixState => Some(true),
            // Reading raw LED colors can expose reactive per-key effects, and
            // therefore keystrokes, exactly like the matrix snapshot does.
            #[cfg(feature = "lighting")]
            Cmd::GetLightingFrame => Some(true),
            // Deleting or hiding a bond opens a re-pair hijack window; BLE-only commands.
            #[cfg(feature = "_ble")]
            Cmd::ClearBleProfile | Cmd::DisconnectBleProfile => Some(true),
            #[cfg(feature = "_ble")]
            Cmd::ClearAllBleProfiles => Some(true),
            #[cfg(all(feature = "_ble", feature = "split"))]
            Cmd::SetSplitCentralLatency => Some(true),
            #[cfg(feature = "lighting")]
            Cmd::SetLightingState
            | Cmd::SetLightingOverlay
            | Cmd::UnsetLightingOverlay
            | Cmd::ClearLightingOverlay
            | Cmd::BeginLightingOverlayReplace
            | Cmd::PutLightingOverlayChunk
            | Cmd::CommitLightingOverlayReplace
            | Cmd::AbortLightingOverlayReplace
            | Cmd::SetLightingSceneCell
            | Cmd::UnsetLightingSceneCell
            | Cmd::SetLightingLayerPolicy
            | Cmd::BeginLightingSceneReplace
            | Cmd::PutLightingSceneChunk
            | Cmd::CommitLightingSceneReplace
            | Cmd::AbortLightingSceneReplace
            | Cmd::SetLightingExtensionState
            | Cmd::SetLightingExtensionLayers
            | Cmd::SetLightingExtensionParam
            | Cmd::SetLightingOutputMode
            | Cmd::SetLightingWakeLayers
            | Cmd::BeginLightingRuleReplace
            | Cmd::PutLightingRuleChunk
            | Cmd::CommitLightingRuleReplace
            | Cmd::AbortLightingRuleReplace
            | Cmd::PutLightingProgramChunk
            | Cmd::CommitLightingProgram => Some(true),
            #[cfg(feature = "lighting")]
            Cmd::BeginLightingRuntimeConditionalSceneReplace
            | Cmd::PutLightingRuntimeConditionalSceneChunk
            | Cmd::CommitLightingRuntimeConditionalSceneReplace
            | Cmd::AbortLightingRuntimeConditionalSceneReplace
            | Cmd::BeginLightingExtendedRuntimeConditionalSceneReplace
            | Cmd::PutLightingExtendedRuntimeConditionalSceneChunk
            | Cmd::CommitLightingExtendedRuntimeConditionalSceneReplace
            | Cmd::AbortLightingExtendedRuntimeConditionalSceneReplace
            | Cmd::BeginLightingAdvancedRuntimeConditionalSceneReplace
            | Cmd::PutLightingAdvancedRuntimeConditionalSceneChunk
            | Cmd::CommitLightingAdvancedRuntimeConditionalSceneReplace
            | Cmd::AbortLightingAdvancedRuntimeConditionalSceneReplace => Some(true),
            cmd if Self::needs_storage_write(cmd) => Some(true),
            Cmd::GetVersion
            | Cmd::GetCapabilities
            | Cmd::GetLockStatus
            | Cmd::UnlockPoll
            | Cmd::Lock
            | Cmd::GetLayout
            | Cmd::GetDeviceInfo
            | Cmd::GetMaintenanceMode
            | Cmd::GetKeyAction
            | Cmd::GetDefaultLayer
            | Cmd::GetEncoderAction
            | Cmd::GetKeymapBulk
            | Cmd::GetMacro
            | Cmd::GetCombo
            | Cmd::GetComboBulk
            | Cmd::GetMorse
            | Cmd::GetMorseBulk
            | Cmd::GetFork
            | Cmd::GetBehaviorConfig
            | Cmd::GetConnectionType
            | Cmd::GetConnectionStatus
            | Cmd::GetCurrentLayer
            | Cmd::GetWpm
            | Cmd::GetSleepState
            | Cmd::GetLedIndicator
            | Cmd::GetBatteryStatus => Some(false),
            #[cfg(feature = "_ble")]
            Cmd::SwitchBleProfile => Some(false),
            #[cfg(feature = "split")]
            Cmd::GetPeripheralStatus | Cmd::GetSplitTransport => Some(false),
            #[cfg(feature = "split")]
            Cmd::SetSplitTransportForce => Some(true),
            Cmd::SetMorseProfileEntry | Cmd::DeleteMorseProfile => Some(true),
            Cmd::GetBuildInfo
            | Cmd::GetMorseHoldTriggerPositions
            | Cmd::GetMorseProfileCount
            | Cmd::GetMorseProfile
            | Cmd::GetMorseProfileBulk
            | Cmd::GetMorseProfileState
            | Cmd::GetBehaviorOptions
            | Cmd::GetAutoMouseLayerConfigs
            | Cmd::GetLayerState
            | Cmd::GetLayerMetadata
            | Cmd::GetModifierState
            | Cmd::GetPointingConfig
            | Cmd::GetPointingCapabilities
            | Cmd::GetDeviceDataDescriptor
            | Cmd::GetDeviceDataRecord => Some(false),
            #[cfg(all(feature = "_ble", feature = "split"))]
            Cmd::GetSplitCentralLatency => Some(false),
            #[cfg(feature = "lighting")]
            Cmd::GetLightingCapabilities
            | Cmd::GetLightingState
            | Cmd::GetLightingPhysicalKeys
            | Cmd::GetLightingLeds
            | Cmd::GetLightingZones
            | Cmd::GetLightingZoneMemberships
            | Cmd::GetLightingOutputs
            | Cmd::GetLightingRoutes
            | Cmd::GetLightingKeys
            | Cmd::GetLightingSceneStatus
            | Cmd::GetLightingScenes
            | Cmd::GetLightingOverlay
            | Cmd::GetLightingCompiledSceneStatus
            | Cmd::GetLightingCompiledScenes
            | Cmd::GetLightingConditionalSceneStatus
            | Cmd::GetLightingConditionalScenes
            | Cmd::GetLightingOutputMode
            | Cmd::GetLightingExtension
            | Cmd::GetLightingExtensionNames
            | Cmd::GetLightingExtensionParams
            | Cmd::GetLightingExtensionLayers
            | Cmd::GetLightingReplicaStatus
            | Cmd::GetLightingRuleStatus
            | Cmd::GetLightingRules
            | Cmd::GetLightingProgramStatus
            | Cmd::GetLightingProgramChunk
            | Cmd::GetLightingRuntimeConditionalSceneStatus
            | Cmd::GetLightingRuntimeConditionalScenes
            | Cmd::GetLightingExtendedRuntimeConditionalSceneStatus
            | Cmd::GetLightingExtendedRuntimeConditionalScenes
            | Cmd::GetLightingAdvancedRuntimeConditionalSceneStatus
            | Cmd::GetLightingAdvancedRuntimeConditionalScenes => Some(false),
            #[cfg(feature = "_ble")]
            Cmd::GetBleName | Cmd::GetAutoSwitchTransport => Some(false),
            Cmd::GetComboDefinition | Cmd::GetComboDefinitionBulk => Some(false),
            _ => None,
        }
    }

    /// Dispatch one decoded request into `msg` without generic transport
    /// parameters so the match state machine is monomorphized once across all
    /// transports.
    #[inline(never)]
    async fn dispatch_request(
        &self,
        #[cfg_attr(not(feature = "lighting"), allow(unused_variables))] session: &RynkSession,
        msg: &mut RynkMessage<'_>,
    ) -> Result<(), RynkError> {
        let cmd = msg.header().cmd;
        match cmd {
            _ if Self::requires_maintenance_mode(cmd) && !crate::state::maintenance_mode_enabled() => {
                Err(RynkError::NotReady)
            }
            Cmd::GetVersion => serve_sync::<command::GetVersion, _>(self, msg),
            Cmd::GetCapabilities => serve_sync::<command::GetCapabilities, _>(self, msg),
            Cmd::Reboot => serve_sync::<command::Reboot, _>(self, msg),
            Cmd::BootloaderJump => serve_sync::<command::BootloaderJump, _>(self, msg),
            Cmd::StorageReset => serve::<command::StorageReset, _>(self, msg).await,
            Cmd::GetLockStatus => serve_sync::<command::GetLockStatus, _>(self, msg),
            Cmd::UnlockPoll => serve_sync::<command::UnlockPoll, _>(self, msg),
            Cmd::Lock => serve_sync::<command::Lock, _>(self, msg),
            Cmd::GetDeviceInfo => serve_sync::<command::GetDeviceInfo, _>(self, msg),
            Cmd::GetBuildInfo => serve_sync::<command::GetBuildInfo, _>(self, msg),
            Cmd::PeripheralBootloaderJump => serve_sync::<command::PeripheralBootloaderJump, _>(self, msg),
            Cmd::GetMaintenanceMode => serve_sync::<command::GetMaintenanceMode, _>(self, msg),
            Cmd::GetDeviceDataDescriptor => serve_sync::<command::GetDeviceDataDescriptor, _>(self, msg),
            Cmd::GetDeviceDataRecord => serve_sync::<command::GetDeviceDataRecord, _>(self, msg),

            Cmd::GetKeyAction => serve_sync::<command::GetKeyAction, _>(self, msg),
            Cmd::SetKeyAction => serve::<command::SetKeyAction, _>(self, msg).await,
            Cmd::GetDefaultLayer => serve_sync::<command::GetDefaultLayer, _>(self, msg),
            Cmd::SetDefaultLayer => serve::<command::SetDefaultLayer, _>(self, msg).await,
            Cmd::GetEncoderAction => serve_sync::<command::GetEncoderAction, _>(self, msg),
            Cmd::SetEncoderAction => serve::<command::SetEncoderAction, _>(self, msg).await,
            Cmd::GetKeymapBulk => serve_bulk::<command::GetKeymapBulk, _>(self, msg).await,
            Cmd::SetKeymapBulk => serve_bulk::<command::SetKeymapBulk, _>(self, msg).await,
            Cmd::GetLayerMetadata => serve::<command::GetLayerMetadata, _>(self, msg).await,
            Cmd::SetLayerMetadata => serve::<command::SetLayerMetadata, _>(self, msg).await,

            Cmd::GetMacro => serve_sync::<command::GetMacro, _>(self, msg),
            Cmd::SetMacro => serve_bulk::<command::SetMacro, _>(self, msg).await,

            Cmd::GetCombo => serve_sync::<command::GetCombo, _>(self, msg),
            Cmd::SetCombo => serve::<command::SetCombo, _>(self, msg).await,
            Cmd::GetComboBulk => serve_bulk::<command::GetComboBulk, _>(self, msg).await,
            Cmd::SetComboBulk => serve_bulk::<command::SetComboBulk, _>(self, msg).await,
            Cmd::GetComboDefinition => serve_sync::<command::GetComboDefinition, _>(self, msg),
            Cmd::SetComboDefinition => serve::<command::SetComboDefinition, _>(self, msg).await,
            Cmd::GetComboDefinitionBulk => serve_bulk::<command::GetComboDefinitionBulk, _>(self, msg).await,
            Cmd::SetComboDefinitionBulk => serve_bulk::<command::SetComboDefinitionBulk, _>(self, msg).await,
            Cmd::GetMorse => serve_sync::<command::GetMorse, _>(self, msg),
            Cmd::SetMorse => serve::<command::SetMorse, _>(self, msg).await,
            Cmd::GetMorseBulk => serve_bulk::<command::GetMorseBulk, _>(self, msg).await,
            Cmd::SetMorseBulk => serve_bulk::<command::SetMorseBulk, _>(self, msg).await,
            Cmd::GetMorseHoldTriggerPositions => serve_sync::<command::GetMorseHoldTriggerPositions, _>(self, msg),
            Cmd::SetMorseHoldTriggerPositions => serve::<command::SetMorseHoldTriggerPositions, _>(self, msg).await,
            Cmd::GetMorseProfileCount => serve_sync::<command::GetMorseProfileCount, _>(self, msg),
            Cmd::GetMorseProfile => serve_sync::<command::GetMorseProfile, _>(self, msg),
            Cmd::SetMorseProfile => serve::<command::SetMorseProfile, _>(self, msg).await,
            Cmd::GetMorseProfileBulk => serve_bulk::<command::GetMorseProfileBulk, _>(self, msg).await,
            Cmd::SetMorseProfileBulk => serve_bulk::<command::SetMorseProfileBulk, _>(self, msg).await,
            Cmd::GetMorseProfileState => serve_sync::<command::GetMorseProfileState, _>(self, msg),
            Cmd::SetMorseProfileEntry => serve::<command::SetMorseProfileEntry, _>(self, msg).await,
            Cmd::DeleteMorseProfile => serve::<command::DeleteMorseProfile, _>(self, msg).await,

            Cmd::GetFork => serve_sync::<command::GetFork, _>(self, msg),
            Cmd::SetFork => serve::<command::SetFork, _>(self, msg).await,

            Cmd::GetBehaviorConfig => serve_sync::<command::GetBehaviorConfig, _>(self, msg),
            Cmd::SetBehaviorConfig => serve::<command::SetBehaviorConfig, _>(self, msg).await,
            Cmd::GetBehaviorOptions => serve_sync::<command::GetBehaviorOptions, _>(self, msg),
            Cmd::SetBehaviorOptions => serve::<command::SetBehaviorOptions, _>(self, msg).await,
            Cmd::GetAutoMouseLayerConfigs => serve_sync::<command::GetAutoMouseLayerConfigs, _>(self, msg),
            Cmd::SetAutoMouseLayerConfigs => serve::<command::SetAutoMouseLayerConfigs, _>(self, msg).await,

            Cmd::GetPointingConfig => serve_sync::<command::GetPointingConfig, _>(self, msg),
            Cmd::SetPointingConfig => serve_bulk::<command::SetPointingConfig, _>(self, msg).await,
            Cmd::GetPointingCapabilities => serve_sync::<command::GetPointingCapabilities, _>(self, msg),

            Cmd::GetConnectionType => serve_sync::<command::GetConnectionType, _>(self, msg),
            Cmd::GetConnectionStatus => serve_sync::<command::GetConnectionStatus, _>(self, msg),
            #[cfg(feature = "_ble")]
            Cmd::SwitchBleProfile => serve_sync::<command::SwitchBleProfile, _>(self, msg),
            #[cfg(feature = "_ble")]
            Cmd::ClearBleProfile => serve_sync::<command::ClearBleProfile, _>(self, msg),
            #[cfg(feature = "_ble")]
            Cmd::DisconnectBleProfile => serve_sync::<command::DisconnectBleProfile, _>(self, msg),
            #[cfg(all(feature = "_ble", feature = "split"))]
            Cmd::GetSplitCentralLatency => serve_sync::<command::GetSplitCentralLatency, _>(self, msg),
            #[cfg(all(feature = "_ble", feature = "split"))]
            Cmd::SetSplitCentralLatency => serve_sync::<command::SetSplitCentralLatency, _>(self, msg),
            #[cfg(feature = "_ble")]
            Cmd::GetBleName => serve_sync::<command::GetBleName, _>(self, msg),
            #[cfg(feature = "_ble")]
            Cmd::SetBleName => serve::<command::SetBleName, _>(self, msg).await,
            #[cfg(feature = "split")]
            Cmd::GetSplitTransport => serve_sync::<command::GetSplitTransport, _>(self, msg),
            #[cfg(feature = "split")]
            Cmd::SetSplitTransportForce => serve_sync::<command::SetSplitTransportForce, _>(self, msg),
            #[cfg(feature = "_ble")]
            Cmd::ClearAllBleProfiles => serve_sync::<command::ClearAllBleProfiles, _>(self, msg),
            #[cfg(feature = "_ble")]
            Cmd::GetAutoSwitchTransport => serve_sync::<command::GetAutoSwitchTransport, _>(self, msg),
            #[cfg(feature = "_ble")]
            Cmd::SetAutoSwitchTransport => serve::<command::SetAutoSwitchTransport, _>(self, msg).await,

            Cmd::GetCurrentLayer => serve_sync::<command::GetCurrentLayer, _>(self, msg),
            Cmd::GetMatrixState => serve_sync::<command::GetMatrixState, _>(self, msg),
            Cmd::GetBatteryStatus => serve_sync::<command::GetBatteryStatus, _>(self, msg),
            #[cfg(feature = "split")]
            Cmd::GetPeripheralStatus => serve_sync::<command::GetPeripheralStatus, _>(self, msg),
            Cmd::GetWpm => serve_sync::<command::GetWpm, _>(self, msg),
            Cmd::GetSleepState => serve_sync::<command::GetSleepState, _>(self, msg),
            Cmd::GetLedIndicator => serve_sync::<command::GetLedIndicator, _>(self, msg),
            Cmd::GetLayerState => serve_sync::<command::GetLayerState, _>(self, msg),
            Cmd::GetModifierState => serve_sync::<command::GetModifierState, _>(self, msg),

            Cmd::GetLayout => serve_sync::<command::GetLayout, _>(self, msg),

            #[cfg(feature = "lighting")]
            Cmd::GetLightingCapabilities => serve_sync::<command::GetLightingCapabilities, _>(self, msg),
            #[cfg(feature = "lighting")]
            Cmd::GetLightingState => serve::<command::GetLightingState, _>(self, msg).await,
            #[cfg(feature = "lighting")]
            Cmd::SetLightingState => serve::<command::SetLightingState, _>(self, msg).await,
            #[cfg(feature = "lighting")]
            Cmd::GetLightingOverlay => serve::<command::GetLightingOverlay, _>(self, msg).await,
            #[cfg(feature = "lighting")]
            Cmd::GetLightingKeys => serve_sync::<command::GetLightingKeys, _>(self, msg),
            #[cfg(feature = "lighting")]
            Cmd::GetLightingPhysicalKeys => serve_sync::<command::GetLightingPhysicalKeys, _>(self, msg),
            #[cfg(feature = "lighting")]
            Cmd::GetLightingLeds => serve_sync::<command::GetLightingLeds, _>(self, msg),
            #[cfg(feature = "lighting")]
            Cmd::GetLightingZones => serve_sync::<command::GetLightingZones, _>(self, msg),
            #[cfg(feature = "lighting")]
            Cmd::GetLightingZoneMemberships => serve_sync::<command::GetLightingZoneMemberships, _>(self, msg),
            #[cfg(feature = "lighting")]
            Cmd::GetLightingOutputs => serve_sync::<command::GetLightingOutputs, _>(self, msg),
            #[cfg(feature = "lighting")]
            Cmd::GetLightingRoutes => serve_sync::<command::GetLightingRoutes, _>(self, msg),
            #[cfg(feature = "lighting")]
            Cmd::SetLightingOverlay => serve::<command::SetLightingOverlay, _>(self, msg).await,
            #[cfg(feature = "lighting")]
            Cmd::UnsetLightingOverlay => serve::<command::UnsetLightingOverlay, _>(self, msg).await,
            #[cfg(feature = "lighting")]
            Cmd::ClearLightingOverlay => serve::<command::ClearLightingOverlay, _>(self, msg).await,
            #[cfg(feature = "lighting")]
            Cmd::BeginLightingOverlayReplace => handlers::lighting::serve_begin(self, session, msg),
            #[cfg(feature = "lighting")]
            Cmd::PutLightingOverlayChunk => handlers::lighting::serve_put(self, session, msg),
            #[cfg(feature = "lighting")]
            Cmd::CommitLightingOverlayReplace => handlers::lighting::serve_commit(self, session, msg).await,
            #[cfg(feature = "lighting")]
            Cmd::AbortLightingOverlayReplace => handlers::lighting::serve_abort(self, session, msg),
            #[cfg(feature = "lighting")]
            Cmd::GetLightingSceneStatus => serve::<command::GetLightingSceneStatus, _>(self, msg).await,
            #[cfg(feature = "lighting")]
            Cmd::GetLightingScenes => serve::<command::GetLightingScenes, _>(self, msg).await,
            #[cfg(feature = "lighting")]
            Cmd::GetLightingCompiledSceneStatus => serve::<command::GetLightingCompiledSceneStatus, _>(self, msg).await,
            #[cfg(feature = "lighting")]
            Cmd::GetLightingCompiledScenes => serve::<command::GetLightingCompiledScenes, _>(self, msg).await,
            #[cfg(feature = "lighting")]
            Cmd::GetLightingConditionalSceneStatus => {
                serve::<command::GetLightingConditionalSceneStatus, _>(self, msg).await
            }
            #[cfg(feature = "lighting")]
            Cmd::GetLightingConditionalScenes => serve_sync::<command::GetLightingConditionalScenes, _>(self, msg),
            #[cfg(feature = "lighting")]
            Cmd::GetLightingOutputMode => serve::<command::GetLightingOutputMode, _>(self, msg).await,
            #[cfg(feature = "lighting")]
            Cmd::GetLightingExtension => serve::<command::GetLightingExtension, _>(self, msg).await,
            #[cfg(feature = "lighting")]
            Cmd::GetLightingExtensionNames => serve::<command::GetLightingExtensionNames, _>(self, msg).await,
            #[cfg(feature = "lighting")]
            Cmd::SetLightingExtensionState => serve::<command::SetLightingExtensionState, _>(self, msg).await,
            #[cfg(feature = "lighting")]
            Cmd::GetLightingExtensionLayers => serve::<command::GetLightingExtensionLayers, _>(self, msg).await,
            #[cfg(feature = "lighting")]
            Cmd::SetLightingExtensionLayers => serve::<command::SetLightingExtensionLayers, _>(self, msg).await,
            #[cfg(feature = "lighting")]
            Cmd::GetLightingExtensionParams => serve::<command::GetLightingExtensionParams, _>(self, msg).await,
            #[cfg(feature = "lighting")]
            Cmd::SetLightingExtensionParam => serve::<command::SetLightingExtensionParam, _>(self, msg).await,
            #[cfg(feature = "lighting")]
            Cmd::SetLightingOutputMode => serve::<command::SetLightingOutputMode, _>(self, msg).await,
            #[cfg(feature = "lighting")]
            Cmd::SetLightingWakeLayers => serve::<command::SetLightingWakeLayers, _>(self, msg).await,
            #[cfg(all(feature = "lighting", feature = "lighting_legacy_conditional_scenes"))]
            Cmd::GetLightingRuntimeConditionalSceneStatus => {
                serve::<command::GetLightingRuntimeConditionalSceneStatus, _>(self, msg).await
            }
            #[cfg(all(feature = "lighting", feature = "lighting_legacy_conditional_scenes"))]
            Cmd::GetLightingRuntimeConditionalScenes => {
                serve::<command::GetLightingRuntimeConditionalScenes, _>(self, msg).await
            }
            #[cfg(all(feature = "lighting", feature = "lighting_legacy_conditional_scenes"))]
            Cmd::BeginLightingRuntimeConditionalSceneReplace => {
                serve::<command::BeginLightingRuntimeConditionalSceneReplace, _>(self, msg).await
            }
            #[cfg(all(feature = "lighting", feature = "lighting_legacy_conditional_scenes"))]
            Cmd::PutLightingRuntimeConditionalSceneChunk => {
                serve::<command::PutLightingRuntimeConditionalSceneChunk, _>(self, msg).await
            }
            #[cfg(all(feature = "lighting", feature = "lighting_legacy_conditional_scenes"))]
            Cmd::CommitLightingRuntimeConditionalSceneReplace => {
                serve::<command::CommitLightingRuntimeConditionalSceneReplace, _>(self, msg).await
            }
            #[cfg(all(feature = "lighting", feature = "lighting_legacy_conditional_scenes"))]
            Cmd::AbortLightingRuntimeConditionalSceneReplace => {
                serve::<command::AbortLightingRuntimeConditionalSceneReplace, _>(self, msg).await
            }
            #[cfg(all(feature = "lighting", feature = "lighting_legacy_conditional_scenes"))]
            Cmd::GetLightingExtendedRuntimeConditionalSceneStatus => {
                serve::<command::GetLightingExtendedRuntimeConditionalSceneStatus, _>(self, msg).await
            }
            #[cfg(all(feature = "lighting", feature = "lighting_legacy_conditional_scenes"))]
            Cmd::GetLightingAdvancedRuntimeConditionalSceneStatus => {
                serve::<command::GetLightingAdvancedRuntimeConditionalSceneStatus, _>(self, msg).await
            }
            #[cfg(all(feature = "lighting", feature = "lighting_legacy_conditional_scenes"))]
            Cmd::GetLightingExtendedRuntimeConditionalScenes => {
                serve::<command::GetLightingExtendedRuntimeConditionalScenes, _>(self, msg).await
            }
            #[cfg(all(feature = "lighting", feature = "lighting_legacy_conditional_scenes"))]
            Cmd::GetLightingAdvancedRuntimeConditionalScenes => {
                serve::<command::GetLightingAdvancedRuntimeConditionalScenes, _>(self, msg).await
            }
            #[cfg(feature = "lighting")]
            Cmd::GetLightingFrame => serve::<command::GetLightingFrame, _>(self, msg).await,
            #[cfg(feature = "lighting")]
            Cmd::GetLightingReplicaStatus => serve::<command::GetLightingReplicaStatus, _>(self, msg).await,
            #[cfg(feature = "lighting")]
            Cmd::GetLightingRuleStatus => serve::<command::GetLightingRuleStatus, _>(self, msg).await,
            #[cfg(feature = "lighting")]
            Cmd::GetLightingRules => serve::<command::GetLightingRules, _>(self, msg).await,
            #[cfg(feature = "lighting")]
            Cmd::BeginLightingRuleReplace => serve::<command::BeginLightingRuleReplace, _>(self, msg).await,
            #[cfg(feature = "lighting")]
            Cmd::PutLightingRuleChunk => serve::<command::PutLightingRuleChunk, _>(self, msg).await,
            #[cfg(feature = "lighting")]
            Cmd::CommitLightingRuleReplace => serve::<command::CommitLightingRuleReplace, _>(self, msg).await,
            #[cfg(feature = "lighting")]
            Cmd::AbortLightingRuleReplace => serve::<command::AbortLightingRuleReplace, _>(self, msg).await,
            #[cfg(feature = "lighting")]
            Cmd::GetLightingProgramStatus => serve_sync::<command::GetLightingProgramStatus, _>(self, msg),
            #[cfg(feature = "lighting")]
            Cmd::GetLightingProgramChunk => serve_sync::<command::GetLightingProgramChunk, _>(self, msg),
            #[cfg(feature = "lighting")]
            Cmd::PutLightingProgramChunk => serve_sync::<command::PutLightingProgramChunk, _>(self, msg),
            #[cfg(feature = "lighting")]
            Cmd::CommitLightingProgram => serve_sync::<command::CommitLightingProgram, _>(self, msg),
            #[cfg(all(feature = "lighting", feature = "lighting_legacy_conditional_scenes"))]
            Cmd::BeginLightingExtendedRuntimeConditionalSceneReplace => {
                serve::<command::BeginLightingExtendedRuntimeConditionalSceneReplace, _>(self, msg).await
            }
            #[cfg(all(feature = "lighting", feature = "lighting_legacy_conditional_scenes"))]
            Cmd::BeginLightingAdvancedRuntimeConditionalSceneReplace => {
                serve::<command::BeginLightingAdvancedRuntimeConditionalSceneReplace, _>(self, msg).await
            }
            #[cfg(all(feature = "lighting", feature = "lighting_legacy_conditional_scenes"))]
            Cmd::PutLightingExtendedRuntimeConditionalSceneChunk => {
                serve::<command::PutLightingExtendedRuntimeConditionalSceneChunk, _>(self, msg).await
            }
            #[cfg(all(feature = "lighting", feature = "lighting_legacy_conditional_scenes"))]
            Cmd::PutLightingAdvancedRuntimeConditionalSceneChunk => {
                serve::<command::PutLightingAdvancedRuntimeConditionalSceneChunk, _>(self, msg).await
            }
            #[cfg(all(feature = "lighting", feature = "lighting_legacy_conditional_scenes"))]
            Cmd::CommitLightingExtendedRuntimeConditionalSceneReplace => {
                serve::<command::CommitLightingExtendedRuntimeConditionalSceneReplace, _>(self, msg).await
            }
            #[cfg(all(feature = "lighting", feature = "lighting_legacy_conditional_scenes"))]
            Cmd::CommitLightingAdvancedRuntimeConditionalSceneReplace => {
                serve::<command::CommitLightingAdvancedRuntimeConditionalSceneReplace, _>(self, msg).await
            }
            #[cfg(all(feature = "lighting", feature = "lighting_legacy_conditional_scenes"))]
            Cmd::AbortLightingExtendedRuntimeConditionalSceneReplace => {
                serve::<command::AbortLightingExtendedRuntimeConditionalSceneReplace, _>(self, msg).await
            }
            #[cfg(all(feature = "lighting", feature = "lighting_legacy_conditional_scenes"))]
            Cmd::AbortLightingAdvancedRuntimeConditionalSceneReplace => {
                serve::<command::AbortLightingAdvancedRuntimeConditionalSceneReplace, _>(self, msg).await
            }
            #[cfg(feature = "lighting")]
            Cmd::SetLightingSceneCell => serve::<command::SetLightingSceneCell, _>(self, msg).await,
            #[cfg(feature = "lighting")]
            Cmd::UnsetLightingSceneCell => serve::<command::UnsetLightingSceneCell, _>(self, msg).await,
            #[cfg(feature = "lighting")]
            Cmd::SetLightingLayerPolicy => serve::<command::SetLightingLayerPolicy, _>(self, msg).await,
            #[cfg(feature = "lighting")]
            Cmd::BeginLightingSceneReplace => serve::<command::BeginLightingSceneReplace, _>(self, msg).await,
            #[cfg(feature = "lighting")]
            Cmd::PutLightingSceneChunk => serve::<command::PutLightingSceneChunk, _>(self, msg).await,
            #[cfg(feature = "lighting")]
            Cmd::CommitLightingSceneReplace => serve::<command::CommitLightingSceneReplace, _>(self, msg).await,
            #[cfg(feature = "lighting")]
            Cmd::AbortLightingSceneReplace => serve::<command::AbortLightingSceneReplace, _>(self, msg).await,

            _ => Err(RynkError::UnknownCmd),
        }
    }

    /// Write one reply. A protocol rejection keeps the session open and returns `false`.
    async fn serve_request<W: Write>(
        &self,
        session: &RynkSession,
        msg: &mut RynkMessage<'_>,
        tx: &mut W,
    ) -> Result<bool, W::Error> {
        let result = crate::poll_separately(core::pin::pin!(self.dispatch_request(session, msg))).await;
        match result {
            Ok(()) => {
                tx.write_all(msg.frame()).await?;
                Ok(true)
            }
            Err(error) => {
                // Pipelined frames can leave too little room for the reply.
                let error = if msg.capacity() < RYNK_BUFFER_SIZE && error == RynkError::Internal {
                    RynkError::Busy
                } else {
                    error
                };
                let mut frame =
                    [0u8; max_wire_size(RYNK_HEADER_SIZE + <Result<(), RynkError> as MaxSize>::POSTCARD_MAX_SIZE)];
                let len = encode_frame(&mut frame, msg.header(), &Err::<(), RynkError>(error)).unwrap_or(0);
                tx.write_all(&frame[..len]).await?;
                Ok(false)
            }
        }
    }

    /// Serve requests and topic updates until the connection ends.
    pub async fn run<R: Read, T: Write>(&self, rx: &mut R, tx: &mut T) {
        let mut buf = [0u8; RYNK_BUFFER_SIZE];
        let mut handshaked = false;
        let mut topics = TopicSubscribers::new();
        let session = RynkSession::new();
        let mut df = Deframer::new();

        loop {
            // Serve all frames already in the buffer.
            // Because the input/output shares a same buffer, while a frame is
            // being served, the pipelined tail behind it is parked at the end
            // of the buffer, so back-to-back requests all get answers.
            while let Some(req_len) = df.next(&mut buf) {
                let parked = df.park_pending(&mut buf);
                let reply_capacity = buf.len() - parked;
                let mut msg = RynkMessage::from_decoded(&mut buf[..reply_capacity], req_len);
                let cmd = msg.header().cmd;
                if cmd.is_topic() {
                    // Hosts never send topic-range cmds; drop without a reply.
                    warn!("Rynk: dropping topic-range request {:?}", cmd);
                } else {
                    let Ok(served) = self.serve_request(&session, &mut msg, tx).await else {
                        return;
                    };
                    handshaked |= served && cmd == Cmd::GetCapabilities;
                }
                df.unpark_pending(&mut buf, parked);
            }

            // A half-received frame must be finished first.
            // If the buffer is empty, race a read against the next topic.
            if df.has_pending() {
                match rx.read(df.tail(&mut buf)).await {
                    Ok(0) | Err(_) => return,
                    Ok(n) => df.commit(n),
                }
            } else {
                match select(rx.read(df.tail(&mut buf)), topics.next_event()).await {
                    Either::First(Ok(0)) | Either::First(Err(_)) => return,
                    Either::First(Ok(n)) => df.commit(n),
                    Either::Second(event) => {
                        // Not handshaked yet: drain the event but don't forward it.
                        if !handshaked {
                            continue;
                        }
                        // The buffer is empty here, so encoding the topic is safe.
                        match event.encode(&mut buf) {
                            Ok(n) => {
                                if tx.write_all(&buf[..n]).await.is_err() {
                                    return;
                                }
                            }
                            Err(e) => warn!("Rynk topic encode failed: {:?}", e),
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate alloc;

    use alloc::collections::VecDeque;
    use alloc::vec;
    use alloc::vec::Vec;

    use embedded_io_async::{ErrorKind, ErrorType, Read, Write};
    use rmk_types::action::KeyAction;
    use rmk_types::protocol::rynk::{DeviceInfo, ProtocolVersion, RYNK_HEADER_SIZE, RynkHeader, encode_frame};

    use super::*;
    use crate::config::{BehaviorConfig, LockConfig, PositionalConfig, RmkConfig, build_serial_number};
    use crate::keymap::{KeyMap, KeymapData};
    use crate::test_support::test_block_on as block_on;

    /// Returns each item in `chunks` as a separate `read` call, with partial
    /// buffers handled by draining bytes from the head of the front chunk.
    /// Yields `Ok(0)` (EOF) once all chunks are drained.
    struct ChunkRead {
        chunks: VecDeque<Vec<u8>>,
    }

    impl ErrorType for ChunkRead {
        type Error = ErrorKind;
    }

    impl Read for ChunkRead {
        async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
            let Some(chunk) = self.chunks.front_mut() else {
                return Ok(0);
            };
            let n = chunk.len().min(buf.len());
            buf[..n].copy_from_slice(&chunk[..n]);
            chunk.drain(..n);
            if chunk.is_empty() {
                self.chunks.pop_front();
            }
            Ok(n)
        }
    }

    /// Captures every byte handed to `write` into a `Vec` for later assertion.
    struct VecWrite {
        captured: Vec<u8>,
    }

    impl ErrorType for VecWrite {
        type Error = ErrorKind;
    }

    impl Write for VecWrite {
        async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
            self.captured.extend_from_slice(buf);
            Ok(buf.len())
        }

        async fn flush(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    /// A COBS request frame with an empty payload, as a host sends it.
    fn req(cmd_raw: u16, seq: u8) -> Vec<u8> {
        req_with(cmd_raw, seq, &())
    }

    /// A COBS request frame carrying `payload`, as a host sends it.
    fn req_with<T: serde::Serialize>(cmd_raw: u16, seq: u8, payload: &T) -> Vec<u8> {
        let mut buf = [0u8; 64];
        let n = encode_frame(
            &mut buf,
            RynkHeader {
                cmd: Cmd::from_raw(cmd_raw),
                seq,
            },
            payload,
        )
        .unwrap();
        buf[..n].to_vec()
    }

    /// Decode a captured response stream into `(cmd, seq, decoded payload)` per
    /// frame, using the production Deframer.
    fn decode_frames(buf: &[u8]) -> Vec<(u16, u8, Vec<u8>)> {
        let mut work = buf.to_vec();
        let mut df = Deframer::new();
        df.commit(work.len());
        let mut out = Vec::new();
        while let Some(frame_len) = df.next(&mut work) {
            let frame = &work[..frame_len];
            out.push((
                u16::from_le_bytes([frame[0], frame[1]]),
                frame[2],
                frame[RYNK_HEADER_SIZE..].to_vec(),
            ));
        }
        out
    }

    #[test]
    fn device_info_reports_each_configured_serial() {
        let mut behavior = BehaviorConfig::default();
        let positional: PositionalConfig<1, 1> = PositionalConfig::default();
        let mut data: KeymapData<1, 1, 1, 0> = KeymapData::new([[[KeyAction::No]]]);
        let keymap = block_on(KeyMap::new(&mut data, &mut behavior, &positional));

        for (serial_number, expected) in [
            (build_serial_number("vial:f64c2b3c;board-1"), "rynk:board-1"),
            (build_serial_number(&[0x01, 0x23, 0xab]), "rynk:0123ab"),
        ] {
            let config = RmkConfig {
                device_config: DeviceConfig {
                    serial_number,
                    ..Default::default()
                },
                ..Default::default()
            };
            assert_eq!(config.device_config.serial_number, expected);
            let service = RynkService::new(&keymap, &config);
            let mut rx = ChunkRead {
                chunks: VecDeque::from([req(Cmd::GetDeviceInfo.raw(), 0)]),
            };
            let mut tx = VecWrite { captured: Vec::new() };
            block_on(service.run(&mut rx, &mut tx));

            let frames = decode_frames(&tx.captured);
            assert_eq!(frames.len(), 1);
            let info = postcard::from_bytes::<Result<DeviceInfo, RynkError>>(&frames[0].2)
                .unwrap()
                .unwrap();
            assert_eq!(info.serial_number, config.device_config.serial_number);
        }
    }

    #[cfg(feature = "_ble")]
    #[test]
    fn a_failed_profile_reply_leaves_the_action_queued() {
        use crate::ble::profile::BleProfileAction;
        use crate::channel::BLE_PROFILE_CHANNEL;

        let mut behavior = BehaviorConfig::default();
        let positional: PositionalConfig<1, 1> = PositionalConfig::default();
        let mut data = KeymapData::<1, 1, 1, 0>::new([[[KeyAction::No]]]);
        let keymap = block_on(KeyMap::new(&mut data, &mut behavior, &positional));
        let config = RmkConfig {
            lock_config: LockConfig {
                insecure: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let service = RynkService::new(&keymap, &config);

        for cmd in [Cmd::SwitchBleProfile, Cmd::ClearBleProfile, Cmd::DisconnectBleProfile] {
            let request = req_with(cmd.raw(), 1, &0u8);
            block_on(service.run(&mut request.as_slice(), &mut [].as_mut_slice()));

            let mut tx = VecWrite { captured: Vec::new() };
            block_on(service.run(&mut request.as_slice(), &mut tx));
            assert_eq!(tx.captured, req_with(cmd.raw(), 1, &Err::<(), _>(RynkError::NotReady)));
            assert!(matches!(
                (cmd, BLE_PROFILE_CHANNEL.try_receive()),
                (Cmd::SwitchBleProfile, Ok(BleProfileAction::Switch(0)))
                    | (Cmd::ClearBleProfile, Ok(BleProfileAction::ClearBond(Some(0))))
                    | (Cmd::DisconnectBleProfile, Ok(BleProfileAction::Disconnect(0)))
            ));
        }
    }

    #[test]
    fn every_endpoint_has_a_maintenance_policy() {
        let unclassified: Vec<Cmd> = Cmd::ENDPOINTS
            .iter()
            .copied()
            .filter(|cmd| RynkService::maintenance_policy(*cmd).is_none())
            .collect();
        assert!(unclassified.is_empty(), "unclassified commands: {unclassified:?}");
    }

    /// A read carrying more than one frame serves them all, in order: the
    /// pipelined tail is parked out of each reply's way, never dropped.
    #[test]
    fn run_session_serves_every_frame_of_a_coalesced_read() {
        let mut behavior = BehaviorConfig::default();
        let positional: PositionalConfig<1, 1> = PositionalConfig::default();
        let mut data: KeymapData<1, 1, 1, 0> = KeymapData::new([[[KeyAction::No]]]);
        let keymap = block_on(KeyMap::new(&mut data, &mut behavior, &positional));
        let config = RmkConfig::default();
        let service = RynkService::new(&keymap, &config);

        let mut combined = req(Cmd::GetVersion.raw(), 0);
        combined.extend_from_slice(&req(Cmd::GetVersion.raw(), 1));

        let mut chunks = VecDeque::new();
        chunks.push_back(combined);

        let mut rx = ChunkRead { chunks };
        let mut tx = VecWrite { captured: Vec::new() };

        block_on(service.run(&mut rx, &mut tx));

        let resp = decode_frames(&tx.captured);
        assert_eq!(resp.len(), 2, "both coalesced frames are served");
        for (i, frame) in resp.iter().enumerate() {
            assert_eq!(frame.1, i as u8, "replies follow arrival order");
            assert_eq!(
                postcard::from_bytes::<Result<ProtocolVersion, RynkError>>(&frame.2).unwrap(),
                Ok(ProtocolVersion::CURRENT),
            );
        }
    }

    /// A frame split across reads survives the reply served before it completes.
    #[test]
    fn run_session_completes_a_partial_frame_after_serving() {
        let mut behavior = BehaviorConfig::default();
        let positional: PositionalConfig<1, 1> = PositionalConfig::default();
        let mut data: KeymapData<1, 1, 1, 0> = KeymapData::new([[[KeyAction::No]]]);
        let keymap = block_on(KeyMap::new(&mut data, &mut behavior, &positional));
        let config = RmkConfig::default();
        let service = RynkService::new(&keymap, &config);

        let second = req(Cmd::GetVersion.raw(), 1);
        let split = second.len() / 2;
        let mut chunk1 = req(Cmd::GetVersion.raw(), 0);
        chunk1.extend_from_slice(&second[..split]);

        let mut chunks = VecDeque::new();
        chunks.push_back(chunk1);
        chunks.push_back(second[split..].to_vec());

        let mut rx = ChunkRead { chunks };
        let mut tx = VecWrite { captured: Vec::new() };

        block_on(service.run(&mut rx, &mut tx));

        let resp = decode_frames(&tx.captured);
        assert_eq!(resp.len(), 2, "the split frame completes and is served");
        assert_eq!(resp[0].1, 0);
        assert_eq!(resp[1].1, 1);
    }

    /// A bulk page shrinks to the reply window left beside a parked tail
    /// instead of failing, and stays non-empty.
    #[test]
    fn run_session_shrinks_a_bulk_page_beside_a_parked_tail() {
        let mut behavior = BehaviorConfig::default();
        let positional: PositionalConfig<8, 8> = PositionalConfig::default();
        let mut data: KeymapData<8, 8, 1, 0> = KeymapData::new([[[KeyAction::No; 8]; 8]]);
        let keymap = block_on(KeyMap::new(&mut data, &mut behavior, &positional));
        let config = RmkConfig::default();
        let service = RynkService::new(&keymap, &config);

        // A bulk read followed by 450 delimiter-less bytes (a huge partial
        // frame) in one read: the parked tail squeezes the reply window.
        let mut chunk = req_with(Cmd::GetKeymapBulk.raw(), 0, &[0u8, 0, 0]);
        let tail = vec![0xEEu8; 450];
        let reply_capacity = RYNK_BUFFER_SIZE - tail.len();
        chunk.extend_from_slice(&tail);
        let mut chunks = VecDeque::new();
        chunks.push_back(chunk);

        let mut rx = ChunkRead { chunks };
        let mut tx = VecWrite { captured: Vec::new() };

        block_on(service.run(&mut rx, &mut tx));

        let expected = rmk_types::protocol::rynk::bulk_key_capacity(reply_capacity);
        assert!(
            0 < expected && expected < rmk_types::protocol::rynk::MAX_BULK_KEYS,
            "premise: the squeezed window holds a smaller, non-empty page"
        );
        let resp = decode_frames(&tx.captured);
        assert_eq!(resp.len(), 1);
        let page = postcard::from_bytes::<Result<heapless::Vec<KeyAction, 64>, RynkError>>(&resp[0].2)
            .unwrap()
            .unwrap();
        assert_eq!(page.len(), expected, "page sized to the actual window");
    }

    /// When the parked tail leaves no room for even the reply, the request is
    /// still answered — with `Busy`, built outside the squeezed window.
    #[test]
    fn run_session_answers_busy_when_the_reply_cannot_fit() {
        let mut behavior = BehaviorConfig::default();
        let positional: PositionalConfig<1, 1> = PositionalConfig::default();
        let mut data: KeymapData<1, 1, 1, 0> = KeymapData::new([[[KeyAction::No]]]);
        let keymap = block_on(KeyMap::new(&mut data, &mut behavior, &positional));
        let config = RmkConfig::default();
        let service = RynkService::new(&keymap, &config);

        // Fill the whole buffer: a 5-byte GetVersion plus delimiter-less bytes.
        // The parked tail leaves a window too small even for the version reply.
        let mut chunk = req(Cmd::GetVersion.raw(), 9);
        chunk.extend_from_slice(&vec![0xEEu8; RYNK_BUFFER_SIZE - chunk.len()]);
        let mut chunks = VecDeque::new();
        chunks.push_back(chunk);

        let mut rx = ChunkRead { chunks };
        let mut tx = VecWrite { captured: Vec::new() };

        block_on(service.run(&mut rx, &mut tx));

        let resp = decode_frames(&tx.captured);
        assert_eq!(resp.len(), 1, "the request is answered despite the squeeze");
        assert_eq!(resp[0].1, 9, "seq echo");
        assert_eq!(
            postcard::from_bytes::<Result<ProtocolVersion, RynkError>>(&resp[0].2).unwrap(),
            Err(RynkError::Busy),
        );
    }
}
