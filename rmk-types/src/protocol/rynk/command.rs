//! The Rynk command identifier and the command table.
//!
//! [`Cmd`] is the 16-bit identifier carried in the header CMD field. The most
//! significant bit (`0x8000`) acts as a flag to identify "Topics":
//!
//! - `0x0000..=0x7FFF` (Bit 15 = 0): Request/Response pairs.
//! - `0x8000..=0xFFFF` (Bit 15 = 1): Topics (Server -> Host push).
//!

#[cfg(not(feature = "host"))]
use postcard::experimental::max_size::MaxSize;
use serde::Serialize;
use serde::de::DeserializeOwned;

#[cfg(feature = "_ble")]
use super::BleName;
use super::message::{RynkHeader, encode_frame};
use super::{
    AutoMouseLayerConfigState, BehaviorConfig, BehaviorOptions, BuildInfo, DeviceCapabilities, DeviceDataDescriptor,
    DeviceDataRecord, DeviceInfo, GetComboBulkRequest, GetComboBulkResponse, GetComboDefinitionBulkResponse,
    GetEncoderRequest, GetKeymapBulkRequest, GetKeymapBulkResponse, GetMorseBulkRequest, GetMorseBulkResponse,
    GetMorseProfileBulkRequest, GetMorseProfileBulkResponse, GetMorseProfileStateRequest, KeyPosition, LayerMetadata,
    LayerState, LayoutChunk, LockStatus, MaintenanceMode, MatrixState, MorseHoldTriggerPositionState,
    MorseProfileState, PointingCapabilities, PointingConfig, ProtocolVersion, RynkError,
    SetAutoMouseLayerConfigsRequest, SetComboBulkRequest, SetComboDefinitionBulkRequest, SetComboDefinitionRequest,
    SetComboRequest, SetEncoderRequest, SetForkRequest, SetKeyRequest, SetKeymapBulkRequest, SetLayerMetadataRequest,
    SetMacroRequest, SetMorseBulkRequest, SetMorseHoldTriggerPositionsRequest, SetMorseProfileBulkRequest,
    SetMorseProfileEntryRequest, SetMorseProfileRequest, SetMorseRequest, SetPointingConfigRequest, StorageResetMode,
};
#[cfg(feature = "lighting")]
use super::{
    LightingExtendedRuntimeConditionalScenesPageResult, PutLightingExtendedRuntimeConditionalSceneChunkRequest,
};
use crate::action::{EncoderAction, KeyAction};
use crate::battery::BatteryStatus;
use crate::combo::{Combo, ComboDefinition};
use crate::connection::{ConnectionStatus, ConnectionType};
use crate::fork::Fork;
use crate::keyboard_macros::Macro;
use crate::led_indicator::LedIndicator;
use crate::modifier::ModifierCombination;
use crate::morse::{Morse, MorseProfile};
#[cfg(feature = "split")]
use crate::protocol::rynk::PeripheralStatus;
#[cfg(feature = "lighting")]
use crate::protocol::rynk::{
    AbortLightingOverlayReplaceRequest, AbortLightingRuntimeConditionalSceneReplaceRequest,
    AbortLightingSceneReplaceRequest, BeginLightingOverlayReplaceRequest,
    BeginLightingRuntimeConditionalSceneReplaceRequest, BeginLightingSceneReplaceRequest, ClearLightingOverlayRequest,
    CommitLightingOverlayReplaceRequest, CommitLightingProgramRequest,
    CommitLightingRuntimeConditionalSceneReplaceRequest, CommitLightingSceneReplaceRequest,
    LightingAdvancedRuntimeConditionalScenesPageResult, LightingCapabilitiesResult, LightingChanged,
    LightingCompiledSceneStatusResult, LightingCompiledScenesPageResult, LightingConditionalSceneStatusResult,
    LightingConditionalScenesPageResult, LightingExtensionLayersResult, LightingExtensionNamesPageResult,
    LightingExtensionNamesRequest, LightingExtensionParamsPageResult, LightingExtensionParamsRequest,
    LightingExtensionResult, LightingFramePageResult, LightingFrameRequest, LightingKeysPageResult,
    LightingLedsPageResult, LightingOutputModeStateResult, LightingOutputsPageResult, LightingOverlayPageRequest,
    LightingOverlayPageResult, LightingOverlayTransactionResult, LightingPageRequest, LightingPhysicalKeysPageResult,
    LightingProgramChunkRequest, LightingProgramChunkResult, LightingProgramStatusResult, LightingReplicaStatusResult,
    LightingRoutesPageResult, LightingRuleStatusResult, LightingRulesPageResult,
    LightingRuntimeConditionalScenePageRequest, LightingRuntimeConditionalSceneStatusResult,
    LightingRuntimeConditionalSceneTransactionResult, LightingRuntimeConditionalScenesPageResult,
    LightingScenePageRequest, LightingSceneStatusResult, LightingSceneTransactionResult, LightingScenesPageResult,
    LightingStateResult, LightingUnitResult, LightingZoneMembershipsPageResult, LightingZonesPageResult,
    PutLightingAdvancedRuntimeConditionalSceneChunkRequest, PutLightingOverlayChunkRequest,
    PutLightingProgramChunkRequest, PutLightingRuleChunkRequest, PutLightingRuntimeConditionalSceneChunkRequest,
    PutLightingSceneChunkRequest, SetLightingExtensionLayersRequest, SetLightingExtensionParamRequest,
    SetLightingExtensionStateRequest, SetLightingLayerPolicyRequest, SetLightingOutputModeRequest,
    SetLightingOverlayRequest, SetLightingSceneCellRequest, SetLightingStateRequest, SetLightingWakeLayersRequest,
    UnsetLightingOverlayRequest, UnsetLightingSceneCellRequest,
};
#[cfg(all(feature = "_ble", feature = "split"))]
use crate::protocol::rynk::{SplitCentralLatencyPolicy, SplitCentralLatencyState};
#[cfg(feature = "split")]
use crate::protocol::rynk::{SplitTransportForce, SplitTransportState};

/// CMD high bit marking a topic (server → host push).
const RYNK_TOPIC_BIT: u16 = 0x8000;

/// A request/response endpoint: its [`Cmd`] plus both payload types — the wire
/// schema and nothing else. Buffer sizing stays out of it: postcard is
/// slice-driven, so `MaxSize` matters only to the no-allocator firmware, which
/// folds it into `MAX_ENDPOINT_PAYLOAD` below.
pub trait Endpoint {
    const CMD: Cmd;
    type Request: Serialize + DeserializeOwned;
    type Response: Serialize + DeserializeOwned;
}

/// The command identifier carried in the header CMD field. The named
/// `Cmd` constants are generated from the `endpoints!`/`topics!` table below.
#[repr(transparent)]
#[derive(Copy, Clone, PartialEq, Eq, Hash)]
pub struct Cmd(u16);

impl Cmd {
    /// Build a `Cmd` from its raw wire value.
    pub const fn from_raw(raw: u16) -> Self {
        Self(raw)
    }

    /// Build a `Cmd` from the header's little-endian CMD bytes.
    pub const fn from_le_bytes(bytes: [u8; 2]) -> Self {
        Self(u16::from_le_bytes(bytes))
    }

    /// Return the raw wire value.
    pub const fn raw(self) -> u16 {
        self.0
    }

    /// Return the header's little-endian CMD bytes.
    pub const fn to_le_bytes(self) -> [u8; 2] {
        self.0.to_le_bytes()
    }

    /// Returns `true` for topic / unsolicited push CMDs (high bit set).
    pub const fn is_topic(self) -> bool {
        self.0 & RYNK_TOPIC_BIT != 0
    }
}

impl core::fmt::Debug for Cmd {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Cmd(0x{:04x})", self.0)
    }
}

#[cfg(feature = "defmt")]
impl defmt::Format for Cmd {
    fn format(&self, fmt: defmt::Formatter) {
        defmt::write!(fmt, "Cmd(0x{=u16:04x})", self.0)
    }
}

/// A command-table row as data for the generated protocol reference. Not
/// feature-gated — the reference lists the whole protocol; a row's gate rides
/// along in [`attrs`](Self::attrs)/[`bulk`](Self::bulk). `#[cfg(test)]`, so
/// these stringified names never reach a firmware binary.
#[cfg(test)]
#[derive(Debug, Clone, Copy)]
pub struct EndpointMeta {
    pub name: &'static str,
    pub cmd: u16,
    pub request: &'static str,
    pub response: &'static str,
    /// Stringified row attributes: doc comments and the `cfg` gate.
    pub attrs: &'static str,
}

/// Push counterpart of [`EndpointMeta`]; test-only, same rules.
#[cfg(test)]
#[derive(Debug, Clone, Copy)]
pub struct TopicMeta {
    pub name: &'static str,
    pub cmd: u16,
    pub payload: &'static str,
    /// Stringified row attributes: doc comments and the `cfg` gate.
    pub attrs: &'static str,
}

/// Compile-time guard: Check whether the command value is unique.
const fn assert_unique(cmds: &[u16]) {
    let mut i = 0;
    while i < cmds.len() {
        let mut j = i + 1;
        while j < cmds.len() {
            core::assert!(cmds[i] != cmds[j], "duplicate CMD value in the command table");
            j += 1;
        }
        i += 1;
    }
}

/// Macro for defining the endpoint (request/response) table.
///
/// Rows are uniform `Name = cmd: Req => Resp;`. Under non-`host` builds the table
/// folds every request and wrapped response into `MAX_ENDPOINT_PAYLOAD`,
/// which the firmware buffer must hold; host builds skip the fold, since bulk
/// payloads are unbounded there and carry no `MaxSize`.
macro_rules! endpoints {
    ($( $(#[$meta:meta])* $name:ident = $cmd:literal : $req:ty => $resp:ty; )*) => {
        #[allow(non_upper_case_globals)]
        impl Cmd {
            $( $(#[$meta])* pub const $name: Self = Cmd::from_raw($cmd); )*
        }
        $(
            $(#[$meta])*
            pub enum $name {}
            $(#[$meta])*
            impl Endpoint for $name {
                const CMD: Cmd = Cmd::$name;
                type Request = $req;
                type Response = $resp;
            }
        )*
        const _: () = {
            $( core::assert!(!Cmd::from_raw($cmd).is_topic(), "request CMD value in the topic range"); )*
            assert_unique(&[$($cmd),*]);
        };
        impl Cmd {
            /// Every request command compiled in, in table order.
            #[allow(unused_doc_comments)] // row docs also land on the array elements
            pub const ENDPOINTS: &'static [Cmd] = &[
                $( $(#[$meta])* Cmd::$name, )*
            ];
        }
        /// Largest request-or-wrapped-response across the whole endpoint table
        /// (bulk included) — folded firmware-side only, where every payload is a
        /// bounded type with a `MaxSize`.
        #[cfg(not(feature = "host"))]
        #[allow(unused_doc_comments)] // row docs also land on the fold statements
        const MAX_ENDPOINT_PAYLOAD: usize = {
            let mut m = 0;
            $( $(#[$meta])* {
                let req = <$req as MaxSize>::POSTCARD_MAX_SIZE;
                if req > m { m = req; }
                let resp = <Result<$resp, RynkError> as MaxSize>::POSTCARD_MAX_SIZE;
                if resp > m { m = resp; }
            } )*
            m
        };
        /// Endpoint rows as data, in table order — the protocol-reference source
        /// (see [`EndpointMeta`]).
        #[cfg(test)]
        pub const ENDPOINT_META: &[EndpointMeta] = &[
            $( EndpointMeta {
                name: stringify!($name),
                cmd: $cmd,
                request: stringify!($req),
                response: stringify!($resp),
                attrs: stringify!($(#[$meta])*),
            }, )*
        ];
    };
}

/// Macro for defining the topic table. Topics have no marker types: the
/// generated [`TopicEvent`] union is the whole consumer side.
macro_rules! topics {
    ($( $(#[$meta:meta])* $name:ident = $cmd:literal : $payload:ty; )*) => {
        #[allow(non_upper_case_globals)]
        impl Cmd {
            $( $(#[$meta])* pub const $name: Self = Cmd::from_raw($cmd); )*
        }
        const _: () = {
            $( core::assert!(Cmd::from_raw($cmd).is_topic(), "topic CMD value outside the topic range"); )*
            assert_unique(&[$($cmd),*]);
        };
        /// Largest payload across the whole topic table — feeds the firmware
        /// buffer assertion below. Absent on `host` builds, which are alloc
        /// and need no bound.
        #[cfg(not(feature = "host"))]
        #[allow(unused_doc_comments)]
        const MAX_TOPIC_PAYLOAD: usize = {
            let mut m = 0;
            $( $(#[$meta])* {
                let p = <$payload as MaxSize>::POSTCARD_MAX_SIZE;
                if p > m { m = p; }
            } )*
            m
        };
        /// Topic rows as data, in table order (see [`ENDPOINT_META`]).
        #[cfg(test)]
        pub const TOPIC_META: &[TopicMeta] = &[
            $( TopicMeta {
                name: stringify!($name),
                cmd: $cmd,
                payload: stringify!($payload),
                attrs: stringify!($(#[$meta])*),
            }, )*
        ];

        /// A decoded topic push (server → host), one variant per row of the
        /// topic table above — generated from it. `Serialize` lets the host
        /// re-emit a decoded topic as JSON (every payload is already a wire type).
        #[derive(Debug, Clone, serde::Serialize)]
        #[cfg_attr(feature = "wasm", derive(tsify::Tsify))]
        #[cfg_attr(feature = "wasm", tsify(into_wasm_abi))]
        pub enum TopicEvent {
            $( $(#[$meta])* $name($payload), )*
        }

        impl TopicEvent {
            /// Decode a topic frame's `payload` as the topic named by `cmd`.
            /// `None` for a `cmd` outside the topic table, or a payload that
            /// fails to decode. Trailing bytes are ignored.
            pub fn decode(cmd: Cmd, payload: &[u8]) -> Option<Self> {
                match cmd {
                    $( $(#[$meta])* Cmd::$name => postcard::take_from_bytes::<$payload>(payload)
                        .ok()
                        .map(|(v, _)| TopicEvent::$name(v)), )*
                    _ => None,
                }
            }

            /// Encode this event into `buf` as a topic frame (SEQ = 0).
            /// Returns the framed length; the caller sends `&buf[..len]`.
            pub fn encode(&self, buf: &mut [u8]) -> Result<usize, RynkError> {
                match self {
                    $( $(#[$meta])* TopicEvent::$name(v) =>
                        encode_frame(buf, RynkHeader { cmd: Cmd::$name, seq: 0 }, v), )*
                }
            }
        }
    };
}

// Define endpoints: `Name = value: Request => Response;`
endpoints! {
    // System (0x00xx); 0x0009 reserved for layout.
    GetVersion = 0x0001: () => ProtocolVersion;
    GetCapabilities = 0x0002: () => DeviceCapabilities;
    Reboot = 0x0003: () => ();
    BootloaderJump = 0x0004: () => ();
    StorageReset = 0x0005: StorageResetMode => ();

    // Legacy physical-lock protocol retained for host compatibility. These
    // endpoints do not authorize maintenance commands.
    /// Pure read of the legacy lock state — no side effects.
    GetLockStatus = 0x0006: () => LockStatus;
    /// Arms/refreshes the unlock attempt and samples the held challenge keys.
    UnlockPoll = 0x0007: () => LockStatus;
    /// Relock immediately.
    Lock = 0x0008: () => ();
    /// Get layout blob chunk. `u32` is the byte offset.
    GetLayout = 0x0009: u32 => LayoutChunk;
    /// Identity strings and USB ids; feature gating stays in `GetCapabilities`.
    GetDeviceInfo = 0x000A: () => DeviceInfo;
    /// Application-defined diagnostic build label; never used for compatibility.
    GetBuildInfo = 0x000B: () => BuildInfo;
    /// Ask the application to route a bootloader jump to one split peripheral.
    PeripheralBootloaderJump = 0x000C: u8 => ();
    /// Read the live gate for host maintenance operations.
    GetMaintenanceMode = 0x000D: () => MaintenanceMode;
    /// Describe the board-defined, machine-readable device-data namespace.
    GetDeviceDataDescriptor = 0x000E: () => DeviceDataDescriptor;
    /// Read one typed record from the board-defined device-data namespace.
    GetDeviceDataRecord = 0x000F: u8 => DeviceDataRecord;

    // Keymap (0x01xx) — includes encoder.
    GetKeyAction = 0x0101: KeyPosition => KeyAction;
    SetKeyAction = 0x0102: SetKeyRequest => ();
    GetDefaultLayer = 0x0103: () => u8;
    SetDefaultLayer = 0x0104: u8 => ();
    GetEncoderAction = 0x0105: GetEncoderRequest => EncoderAction;
    SetEncoderAction = 0x0106: SetEncoderRequest => ();
    GetKeymapBulk = 0x0107: GetKeymapBulkRequest => GetKeymapBulkResponse;
    SetKeymapBulk = 0x0108: SetKeymapBulkRequest => ();
    /// Read one fixed layer slot's persistent name and logical occupancy.
    GetLayerMetadata = 0x0109: u8 => LayerMetadata;
    /// Rename, occupy, or vacate one fixed layer slot.
    SetLayerMetadata = 0x010A: SetLayerMetadataRequest => ();

    // Macro (0x02xx). One whole macro per call, `u8` is the macro index.
    GetMacro = 0x0201: u8 => Macro;
    SetMacro = 0x0202: SetMacroRequest => ();

    // Combo (0x03xx).
    GetCombo = 0x0301: u8 => Combo;
    SetCombo = 0x0302: SetComboRequest => ();
    GetComboBulk = 0x0303: GetComboBulkRequest => GetComboBulkResponse;
    SetComboBulk = 0x0304: SetComboBulkRequest => ();
    /// Read either an action- or position-triggered combo without changing the
    /// original `GetCombo` wire representation.
    GetComboDefinition = 0x0305: u8 => ComboDefinition;
    SetComboDefinition = 0x0306: SetComboDefinitionRequest => ();
    GetComboDefinitionBulk = 0x0307: GetComboBulkRequest => GetComboDefinitionBulkResponse;
    SetComboDefinitionBulk = 0x0308: SetComboDefinitionBulkRequest => ();

    // Morse (0x04xx).
    GetMorse = 0x0401: u8 => Morse;
    SetMorse = 0x0402: SetMorseRequest => ();
    GetMorseBulk = 0x0403: GetMorseBulkRequest => GetMorseBulkResponse;
    SetMorseBulk = 0x0404: SetMorseBulkRequest => ();
    /// Read the complete profile-keyed positional hold-trigger table.
    GetMorseHoldTriggerPositions = 0x040A: () => MorseHoldTriggerPositionState;
    /// Atomically replace the complete positional hold-trigger table.
    SetMorseHoldTriggerPositions = 0x040B: SetMorseHoldTriggerPositionsRequest => ();

    // Morse profiles (0x04xx) — the named timing profiles tap-hold keys resolve
    // through, addressed by their table index.
    /// Number of profile slots. Also the support probe for the four commands
    /// below: firmware built before them answers `UnknownCmd`.
    GetMorseProfileCount = 0x0405: () => u8;
    /// Profile a key bound to this index resolves to — the table entry, or the
    /// default profile for a slot nothing has written.
    GetMorseProfile = 0x0406: u8 => MorseProfile;
    SetMorseProfile = 0x0407: SetMorseProfileRequest => ();
    GetMorseProfileBulk = 0x0408: GetMorseProfileBulkRequest => GetMorseProfileBulkResponse;
    SetMorseProfileBulk = 0x0409: SetMorseProfileBulkRequest => ();
    /// Read one page of occupied profile slots, including persistent names.
    GetMorseProfileState = 0x040C: GetMorseProfileStateRequest => MorseProfileState;
    /// Create, rename, or update one stable profile slot.
    SetMorseProfileEntry = 0x040D: SetMorseProfileEntryRequest => ();
    /// Vacate one profile slot without renumbering any later bindings.
    DeleteMorseProfile = 0x040E: u8 => ();

    // Fork (0x05xx).
    GetFork = 0x0501: u8 => Fork;
    SetFork = 0x0502: SetForkRequest => ();

    // Behavior (0x06xx).
    GetBehaviorConfig = 0x0601: () => BehaviorConfig;
    SetBehaviorConfig = 0x0602: BehaviorConfig => ();
    GetBehaviorOptions = 0x0603: () => BehaviorOptions;
    SetBehaviorOptions = 0x0604: BehaviorOptions => ();
    GetAutoMouseLayerConfigs = 0x0605: () => AutoMouseLayerConfigState;
    SetAutoMouseLayerConfigs = 0x0606: SetAutoMouseLayerConfigsRequest => ();

    // Connection (0x07xx).
    /// Preferred transport, not the active one.
    GetConnectionType = 0x0701: () => ConnectionType;
    /// Full `ConnectionStatus` snapshot, every BLE profile included.
    GetConnectionStatus = 0x0702: () => ConnectionStatus;
    /// Select a profile.
    #[cfg(feature = "_ble")]
    SwitchBleProfile = 0x0704: u8 => ();
    /// Disconnect a profile and forget its bond.
    #[cfg(feature = "_ble")]
    ClearBleProfile = 0x0705: u8 => ();
    /// Disconnect a profile and keep its bond until a new host pairs with it.
    #[cfg(feature = "_ble")]
    DisconnectBleProfile = 0x0706: u8 => ();
    #[cfg(all(feature = "_ble", feature = "split"))]
    /// Read the volatile active-mode policy, current USB-power selection, and effective value.
    GetSplitCentralLatency = 0x070F: () => SplitCentralLatencyState;
    #[cfg(all(feature = "_ble", feature = "split"))]
    /// Replace the volatile policy. Each connection-event count must be `0..=499`.
    SetSplitCentralLatency = 0x0710: SplitCentralLatencyPolicy => SplitCentralLatencyState;
    #[cfg(feature = "_ble")]
    /// Read the persistent BLE advertising-name template.
    GetBleName = 0x0708: () => BleName;
    #[cfg(feature = "_ble")]
    /// Replace the persistent BLE advertising-name template.
    SetBleName = 0x0709: BleName => ();
    #[cfg(feature = "split")]
    /// Read the split-transport selector: policy, force, cable detect.
    GetSplitTransport = 0x070A: () => SplitTransportState;
    #[cfg(feature = "split")]
    /// Force the split transport (volatile); echoes the resulting state.
    SetSplitTransportForce = 0x070B: SplitTransportForce => SplitTransportState;
    /// Disconnect every host profile and forget their bonds.
    #[cfg(feature = "_ble")]
    ClearAllBleProfiles = 0x070C: () => ();
    #[cfg(feature = "_ble")]
    /// Whether plugging or unplugging USB retargets the preferred transport.
    GetAutoSwitchTransport = 0x070D: () => bool;
    #[cfg(feature = "_ble")]
    /// Persist the auto-switch policy; it applies from the next cable change.
    SetAutoSwitchTransport = 0x070E: bool => ();

    // Status (0x08xx).
    GetCurrentLayer = 0x0801: () => u8;
    GetMatrixState = 0x0802: () => MatrixState;
    GetBatteryStatus = 0x0803: () => BatteryStatus;
    #[cfg(feature = "split")]
    GetPeripheralStatus = 0x0804: u8 => PeripheralStatus;
    /// Latest WPM, sourced from the `WpmUpdate` topic snapshot.
    GetWpm = 0x0805: () => u16;
    /// Latest sleep flag, sourced from the `SleepState` topic snapshot.
    GetSleepState = 0x0806: () => bool;
    /// Latest HID LED bitmap, sourced from the `LedIndicatorChange` topic snapshot.
    GetLedIndicator = 0x0807: () => LedIndicator;
    /// Default layer and complete active-layer bitmap.
    GetLayerState = 0x0808: () => LayerState;
    /// Final resolved modifier bitmap used by the HID keyboard report.
    GetModifierState = 0x0809: () => ModifierCombination;

    // Lighting (0x09xx). Lighting-domain errors are nested inside Rynk's
    // outer protocol result so hosts retain precise rejection reasons.
    #[cfg(feature = "lighting")]
    GetLightingCapabilities = 0x0901: () => LightingCapabilitiesResult;
    #[cfg(feature = "lighting")]
    GetLightingState = 0x0902: () => LightingStateResult;
    #[cfg(feature = "lighting")]
    SetLightingState = 0x0903: SetLightingStateRequest => LightingStateResult;
    #[cfg(feature = "lighting")]
    GetLightingPhysicalKeys = 0x0904: LightingPageRequest => LightingPhysicalKeysPageResult;
    #[cfg(feature = "lighting")]
    GetLightingLeds = 0x0905: LightingPageRequest => LightingLedsPageResult;
    #[cfg(feature = "lighting")]
    GetLightingZones = 0x0906: LightingPageRequest => LightingZonesPageResult;
    #[cfg(feature = "lighting")]
    GetLightingZoneMemberships = 0x0907: LightingPageRequest => LightingZoneMembershipsPageResult;
    #[cfg(feature = "lighting")]
    GetLightingOutputs = 0x0908: LightingPageRequest => LightingOutputsPageResult;
    #[cfg(feature = "lighting")]
    GetLightingRoutes = 0x0909: LightingPageRequest => LightingRoutesPageResult;
    #[cfg(feature = "lighting")]
    SetLightingOverlay = 0x090A: SetLightingOverlayRequest => LightingStateResult;
    #[cfg(feature = "lighting")]
    UnsetLightingOverlay = 0x090B: UnsetLightingOverlayRequest => LightingStateResult;
    #[cfg(feature = "lighting")]
    ClearLightingOverlay = 0x090C: ClearLightingOverlayRequest => LightingStateResult;
    #[cfg(feature = "lighting")]
    BeginLightingOverlayReplace = 0x090D: BeginLightingOverlayReplaceRequest => LightingOverlayTransactionResult;
    #[cfg(feature = "lighting")]
    PutLightingOverlayChunk = 0x090E: PutLightingOverlayChunkRequest => LightingUnitResult;
    #[cfg(feature = "lighting")]
    CommitLightingOverlayReplace = 0x090F: CommitLightingOverlayReplaceRequest => LightingStateResult;
    #[cfg(feature = "lighting")]
    AbortLightingOverlayReplace = 0x0910: AbortLightingOverlayReplaceRequest => LightingUnitResult;
    /// Logical matrix keys are distinct from optional physical geometry.
    #[cfg(feature = "lighting")]
    GetLightingKeys = 0x0911: LightingPageRequest => LightingKeysPageResult;
    /// Scene discovery lives outside `LightingCapabilities`/`LightingState`
    /// so their postcard layout stays stable for existing hosts.
    #[cfg(feature = "lighting")]
    GetLightingSceneStatus = 0x0912: () => LightingSceneStatusResult;
    /// Scene pages are pinned to `LightingState.revision` for consistency.
    #[cfg(feature = "lighting")]
    GetLightingScenes = 0x0913: LightingScenePageRequest => LightingScenesPageResult;
    #[cfg(feature = "lighting")]
    SetLightingSceneCell = 0x0914: SetLightingSceneCellRequest => LightingStateResult;
    #[cfg(feature = "lighting")]
    UnsetLightingSceneCell = 0x0915: UnsetLightingSceneCellRequest => LightingStateResult;
    #[cfg(feature = "lighting")]
    BeginLightingSceneReplace = 0x0916: BeginLightingSceneReplaceRequest => LightingSceneTransactionResult;
    #[cfg(feature = "lighting")]
    PutLightingSceneChunk = 0x0917: PutLightingSceneChunkRequest => LightingUnitResult;
    #[cfg(feature = "lighting")]
    CommitLightingSceneReplace = 0x0918: CommitLightingSceneReplaceRequest => LightingStateResult;
    #[cfg(feature = "lighting")]
    AbortLightingSceneReplace = 0x0919: AbortLightingSceneReplaceRequest => LightingUnitResult;
    #[cfg(feature = "lighting")]
    SetLightingLayerPolicy = 0x091A: SetLightingLayerPolicyRequest => LightingStateResult;
    /// Overlay pages are pinned to `LightingState.revision` for consistency.
    #[cfg(feature = "lighting")]
    GetLightingOverlay = 0x091B: LightingOverlayPageRequest => LightingOverlayPageResult;
    /// Discover the immutable board-compiled layer-scene source.
    #[cfg(feature = "lighting")]
    GetLightingCompiledSceneStatus = 0x091C: () => LightingCompiledSceneStatusResult;
    /// Compiled-scene pages are pinned to the firmware topology revision.
    #[cfg(feature = "lighting")]
    GetLightingCompiledScenes = 0x091D: LightingPageRequest => LightingCompiledScenesPageResult;
    /// Discover immutable conditional lighting compiled from board config.
    #[cfg(feature = "lighting")]
    GetLightingConditionalSceneStatus = 0x091E: () => LightingConditionalSceneStatusResult;
    /// Conditional-scene pages are pinned to the firmware topology revision.
    #[cfg(feature = "lighting")]
    GetLightingConditionalScenes = 0x091F: LightingPageRequest => LightingConditionalScenesPageResult;
    /// Read the configured three-state output policy and its live state.
    #[cfg(feature = "lighting")]
    GetLightingOutputMode = 0x0920: () => LightingOutputModeStateResult;
    /// Discover the animated extension band: name-list sizes and selection.
    #[cfg(feature = "lighting")]
    GetLightingExtension = 0x0921: () => LightingExtensionResult;
    /// Extension names are static per firmware build; page until `total`.
    #[cfg(feature = "lighting")]
    GetLightingExtensionNames = 0x0922: LightingExtensionNamesRequest => LightingExtensionNamesPageResult;
    /// Replace the extension selection when the state revision matches.
    #[cfg(feature = "lighting")]
    SetLightingExtensionState = 0x0923: SetLightingExtensionStateRequest => LightingStateResult;
    /// Set the three-state output policy with optimistic concurrency.
    #[cfg(feature = "lighting")]
    SetLightingOutputMode = 0x0924: SetLightingOutputModeRequest => LightingOutputModeStateResult;
    /// Discover the mutable ordered conditional-scene table.
    #[cfg(feature = "lighting")]
    GetLightingRuntimeConditionalSceneStatus = 0x0925: () => LightingRuntimeConditionalSceneStatusResult;
    /// Runtime conditional pages are pinned to `LightingState.revision`.
    /// Connection predicates are omitted; use the extended read command when
    /// `RUNTIME_CONNECTION_CONDITIONS` is advertised. A read-modify-write
    /// cycle performed entirely through the legacy commands therefore drops
    /// every stored connection predicate.
    #[cfg(feature = "lighting")]
    GetLightingRuntimeConditionalScenes = 0x0926: LightingRuntimeConditionalScenePageRequest => LightingRuntimeConditionalScenesPageResult;
    #[cfg(feature = "lighting")]
    BeginLightingRuntimeConditionalSceneReplace = 0x0927: BeginLightingRuntimeConditionalSceneReplaceRequest => LightingRuntimeConditionalSceneTransactionResult;
    #[cfg(feature = "lighting")]
    /// Cells written through this legacy endpoint have no connection predicate.
    PutLightingRuntimeConditionalSceneChunk = 0x0928: PutLightingRuntimeConditionalSceneChunkRequest => LightingUnitResult;
    #[cfg(feature = "lighting")]
    CommitLightingRuntimeConditionalSceneReplace = 0x0929: CommitLightingRuntimeConditionalSceneReplaceRequest => LightingStateResult;
    #[cfg(feature = "lighting")]
    AbortLightingRuntimeConditionalSceneReplace = 0x092A: AbortLightingRuntimeConditionalSceneReplaceRequest => LightingUnitResult;
    /// Per-effect tunable parameters: descriptors plus live values, pinned to
    /// `LightingState.revision`. Page until `total`.
    #[cfg(feature = "lighting")]
    GetLightingExtensionParams = 0x092B: LightingExtensionParamsRequest => LightingExtensionParamsPageResult;
    /// Set one effect parameter when the state revision matches.
    #[cfg(feature = "lighting")]
    SetLightingExtensionParam = 0x092C: SetLightingExtensionParamRequest => LightingStateResult;
    /// Replace the wake-layer mask. Policy rather than lighting content, but
    /// dynamic so which layers wake lighting is not a firmware rebuild.
    #[cfg(feature = "lighting")]
    SetLightingWakeLayers = 0x092D: SetLightingWakeLayersRequest => LightingOutputModeStateResult;
    /// Read the optional second effect layered over the primary extension.
    #[cfg(feature = "lighting")]
    GetLightingExtensionLayers = 0x092E: () => LightingExtensionLayersResult;
    /// Replace the optional second effect when the state revision matches.
    #[cfg(feature = "lighting")]
    SetLightingExtensionLayers = 0x092F: SetLightingExtensionLayersRequest => LightingStateResult;
    /// Original connection/effects conditional endpoint.
    #[cfg(feature = "lighting")]
    GetLightingExtendedRuntimeConditionalSceneStatus = 0x0930: () => LightingRuntimeConditionalSceneStatusResult;
    /// Original connection/effects conditional endpoint.
    #[cfg(feature = "lighting")]
    GetLightingExtendedRuntimeConditionalScenes = 0x0931: LightingRuntimeConditionalScenePageRequest => LightingExtendedRuntimeConditionalScenesPageResult;
    /// Original connection/effects conditional endpoint.
    #[cfg(feature = "lighting")]
    BeginLightingExtendedRuntimeConditionalSceneReplace = 0x0932: BeginLightingRuntimeConditionalSceneReplaceRequest => LightingRuntimeConditionalSceneTransactionResult;
    /// Original connection/effects conditional endpoint.
    #[cfg(feature = "lighting")]
    PutLightingExtendedRuntimeConditionalSceneChunk = 0x0933: PutLightingExtendedRuntimeConditionalSceneChunkRequest => LightingUnitResult;
    /// Original connection/effects conditional endpoint.
    #[cfg(feature = "lighting")]
    CommitLightingExtendedRuntimeConditionalSceneReplace = 0x0934: CommitLightingRuntimeConditionalSceneReplaceRequest => LightingStateResult;
    /// Original connection/effects conditional endpoint.
    #[cfg(feature = "lighting")]
    AbortLightingExtendedRuntimeConditionalSceneReplace = 0x0935: AbortLightingRuntimeConditionalSceneReplaceRequest => LightingUnitResult;
    /// Discover connection-aware runtime conditional limits and occupancy.
    #[cfg(feature = "lighting")]
    GetLightingAdvancedRuntimeConditionalSceneStatus = 0x0940: () => LightingRuntimeConditionalSceneStatusResult;
    /// Read connection-aware runtime conditional cells under a pinned state revision.
    #[cfg(feature = "lighting")]
    GetLightingAdvancedRuntimeConditionalScenes = 0x0941: LightingRuntimeConditionalScenePageRequest => LightingAdvancedRuntimeConditionalScenesPageResult;
    /// Begin an atomic replacement using extended conditional cells.
    #[cfg(feature = "lighting")]
    BeginLightingAdvancedRuntimeConditionalSceneReplace = 0x0942: BeginLightingRuntimeConditionalSceneReplaceRequest => LightingRuntimeConditionalSceneTransactionResult;
    /// Stage connection-aware cells for an extended replacement.
    #[cfg(feature = "lighting")]
    PutLightingAdvancedRuntimeConditionalSceneChunk = 0x0943: PutLightingAdvancedRuntimeConditionalSceneChunkRequest => LightingUnitResult;
    /// Publish a complete extended conditional-table replacement.
    #[cfg(feature = "lighting")]
    CommitLightingAdvancedRuntimeConditionalSceneReplace = 0x0944: CommitLightingRuntimeConditionalSceneReplaceRequest => LightingStateResult;
    /// Discard an extended conditional-table replacement.
    #[cfg(feature = "lighting")]
    AbortLightingAdvancedRuntimeConditionalSceneReplace = 0x0945: AbortLightingRuntimeConditionalSceneReplaceRequest => LightingUnitResult;
    /// Read back what one lighting node last presented to its LEDs, paged.
    /// Support remains discovered by probing: firmware without it answers
    /// `UnknownCmd`.
    #[cfg(feature = "lighting")]
    GetLightingFrame = 0x0936: LightingFrameRequest => LightingFramePageResult;
    /// Read both sides of the split lighting replication handshake. Probed
    /// like `GetLightingFrame`. Boards may use a read to trigger a coalesced
    /// background refresh; reread after one bounded link round trip when a
    /// fresh peripheral report is required.
    #[cfg(feature = "lighting")]
    GetLightingReplicaStatus = 0x0937: () => LightingReplicaStatusResult;
    /// Discover the self-describing runtime rule table and parseable tags.
    #[cfg(feature = "lighting")]
    GetLightingRuleStatus = 0x0950: () => LightingRuleStatusResult;
    /// Read concatenated whole rules under one pinned state revision.
    #[cfg(feature = "lighting")]
    GetLightingRules = 0x0951: LightingRuntimeConditionalScenePageRequest => LightingRulesPageResult;
    /// Begin an atomic self-describing rule-table replacement.
    #[cfg(feature = "lighting")]
    BeginLightingRuleReplace = 0x0952: BeginLightingRuntimeConditionalSceneReplaceRequest => LightingRuntimeConditionalSceneTransactionResult;
    /// Stage concatenated whole rules for a replacement.
    #[cfg(feature = "lighting")]
    PutLightingRuleChunk = 0x0953: PutLightingRuleChunkRequest => LightingUnitResult;
    /// Publish a complete rule-table replacement.
    #[cfg(feature = "lighting")]
    CommitLightingRuleReplace = 0x0954: CommitLightingRuntimeConditionalSceneReplaceRequest => LightingStateResult;
    /// Discard an in-progress rule-table replacement.
    #[cfg(feature = "lighting")]
    AbortLightingRuleReplace = 0x0955: AbortLightingRuntimeConditionalSceneReplaceRequest => LightingUnitResult;
    /// The effect program the board's extension effects run, and how large
    /// one may be. `Unsupported` when the board runs no effect programs.
    #[cfg(feature = "lighting")]
    GetLightingProgramStatus = 0x0956: () => LightingProgramStatusResult;
    /// Read the loaded program by pages.
    #[cfg(feature = "lighting")]
    GetLightingProgramChunk = 0x0957: LightingProgramChunkRequest => LightingProgramChunkResult;
    /// Stage part of the next program.
    #[cfg(feature = "lighting")]
    PutLightingProgramChunk = 0x0958: PutLightingProgramChunkRequest => LightingUnitResult;
    /// Check and load the staged program; `InvalidRequest` when its CRC or
    /// contents are refused, leaving the loaded one in place.
    #[cfg(feature = "lighting")]
    CommitLightingProgram = 0x0959: CommitLightingProgramRequest => LightingProgramStatusResult;

    // Pointing (0x0Axx).
    /// Every pad's behavior in one read, including its layer overrides.
    GetPointingConfig = 0x0A01: () => PointingConfig;
    /// Replace the whole arrangement, if `revision` still matches.
    SetPointingConfig = 0x0A02: SetPointingConfigRequest => PointingConfig;
    /// Optional pointing modes supported by this firmware.
    GetPointingCapabilities = 0x0A03: () => PointingCapabilities;
}

// Define topics: `Name = value: Payload;`
topics! {
    // Topics (0x80xx, server → host push).
    LayerChange = 0x8001: u8;
    WpmUpdate = 0x8002: u16;
    ConnectionChange = 0x8003: ConnectionStatus;
    SleepState = 0x8004: bool;
    LedIndicatorChange = 0x8005: LedIndicator;
    BatteryStatusChange = 0x8006: BatteryStatus;
    #[cfg(feature = "lighting")]
    LightingChange = 0x8007: LightingChanged;
    // Final resolved modifier bitmap changed.
    ModifierChange = 0x8008: ModifierCombination;
}

/// The payload budget advertised to hosts must cover the largest payload
/// either table can produce.
#[cfg(not(feature = "host"))]
const _: () = core::assert!(
    super::message::RYNK_MAX_PAYLOAD_SIZE >= MAX_ENDPOINT_PAYLOAD
        && super::message::RYNK_MAX_PAYLOAD_SIZE >= MAX_TOPIC_PAYLOAD,
    "rynk_buffer_size is too small to hold the largest rynk frame (including bulk and COBS overhead); increase it"
);

#[cfg(test)]
mod tests {
    use postcard::experimental::max_size::MaxSize;

    use super::*;
    use crate::protocol::rynk::{Deframer, RYNK_HEADER_SIZE, RynkError, RynkHeader};

    #[test]
    fn topic_mask_is_the_high_bit() {
        assert!(Cmd::from_raw(0x8000).is_topic());
        assert!(Cmd::from_raw(0x80ff).is_topic());
        assert!(!Cmd::from_raw(0x0001).is_topic());
        assert!(!Cmd::from_raw(0x7fff).is_topic());
    }

    #[test]
    fn raw_values_round_trip() {
        for cmd in [Cmd::from_raw(0x0001), Cmd::from_raw(0x8001), Cmd::from_raw(0xffff)] {
            assert_eq!(Cmd::from_raw(cmd.raw()), cmd);
            assert_eq!(Cmd::from_le_bytes(cmd.to_le_bytes()), cmd);
        }
    }

    #[test]
    fn topic_event_round_trips_through_the_wire() {
        // The generated enum encodes to a topic frame the host decodes back to
        // the same variant — the producer and consumer halves share one table.
        let mut buf = [0u8; 64];
        let ev = TopicEvent::LayerChange(7);
        let framed_len = ev.encode(&mut buf).unwrap();

        // Decode the COBS frame back to the logical [cmd, seq, payload].
        let mut df = Deframer::new();
        df.commit(framed_len);
        let n = df.next(&mut buf).expect("one whole topic frame");
        let header = RynkHeader::parse(buf[..RYNK_HEADER_SIZE].try_into().unwrap());
        assert_eq!(header.cmd, Cmd::LayerChange);
        assert_eq!(header.seq, 0, "topics push with SEQ 0");
        let decoded = TopicEvent::decode(header.cmd, &buf[RYNK_HEADER_SIZE..n]);
        assert!(matches!(decoded, Some(TopicEvent::LayerChange(7))));
    }

    #[test]
    fn topic_event_decode_rejects_non_topic_and_garbage() {
        // A request-range cmd is not in the topic table.
        assert!(TopicEvent::decode(Cmd::GetVersion, &[]).is_none());
        // A known topic cmd whose payload can't decode (LayerChange needs a byte).
        assert!(TopicEvent::decode(Cmd::LayerChange, &[]).is_none());
    }

    #[test]
    fn response_wrapping_adds_one_byte() {
        // Postcard's Result tag is 1 byte. The wrapped size of any
        // non-trivial T must equal `1 + T::POSTCARD_MAX_SIZE`.
        let bare = <DeviceCapabilities as MaxSize>::POSTCARD_MAX_SIZE;
        let wrapped = <Result<DeviceCapabilities, RynkError> as MaxSize>::POSTCARD_MAX_SIZE;
        assert_eq!(wrapped, bare + 1);
    }
}
