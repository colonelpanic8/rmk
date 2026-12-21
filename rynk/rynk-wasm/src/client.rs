//! Wasm-facing Rynk client handle.
//!
//! JS owns the byte link and hands it to [`connect`], which runs the Rynk
//! handshake and returns a [`RynkClient`] wrapping the session's `Client` and
//! `Driver`. Every method is `&self`, so JS holds a parked
//! [`RynkClient::next_topic`] loop while issuing requests — the same
//! full-duplex contract the native transports get from one session `select`.
//! With no resident task to pump the driver, the in-flight calls elect one:
//! see `RynkClient::drive` for the mechanism.

use core::pin::pin;

use embassy_futures::select::{Either, select};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::mutex::Mutex;
use rynk::rmk_types::action::{EncoderAction, KeyAction};
use rynk::rmk_types::battery::BatteryStatus;
use rynk::rmk_types::combo::{Combo, ComboDefinition};
use rynk::rmk_types::connection::{ConnectionStatus, ConnectionType};
use rynk::rmk_types::fork::Fork;
use rynk::rmk_types::keyboard_macros::{Macro, MacroOp};
use rynk::rmk_types::led_indicator::LedIndicator;
use rynk::rmk_types::modifier::ModifierCombination;
use rynk::rmk_types::morse::Morse;
use rynk::rmk_types::protocol::rynk::{
    AbortLightingOverlayReplaceRequest, AbortLightingRuntimeConditionalSceneReplaceRequest,
    AbortLightingSceneReplaceRequest, AutoMouseLayerConfigState, BeginLightingOverlayReplaceRequest,
    BeginLightingRuntimeConditionalSceneReplaceRequest, BeginLightingSceneReplaceRequest, BehaviorConfig,
    BehaviorOptions, BuildInfo, ClearLightingOverlayRequest, CommitLightingOverlayReplaceRequest,
    CommitLightingProgramRequest, CommitLightingRuntimeConditionalSceneReplaceRequest,
    CommitLightingSceneReplaceRequest, DeviceCapabilities, DeviceInfo, GetComboBulkResponse,
    GetComboDefinitionBulkResponse, GetKeymapBulkResponse, GetMorseBulkResponse, GetMorseProfileBulkResponse,
    LayerMetadata, LayerState, LightingAdvancedRuntimeConditionalScenesPage, LightingCapabilities,
    LightingCompiledSceneStatus, LightingCompiledScenesPage, LightingConditionalSceneStatus,
    LightingConditionalScenesPage, LightingExtendedRuntimeConditionalScenesPage, LightingExtension,
    LightingExtensionLayers, LightingExtensionNamesPage, LightingExtensionNamesRequest, LightingExtensionParamsPage,
    LightingExtensionParamsRequest, LightingKeysPage, LightingLedsPage, LightingOutputModeState, LightingOutputsPage,
    LightingOverlayPage, LightingOverlayPageRequest, LightingOverlayTransaction, LightingPageRequest,
    LightingPhysicalKeysPage, LightingPredicate, LightingProgramChunk, LightingProgramChunkRequest,
    LightingProgramStatus, LightingRoutesPage, LightingRule, LightingRulePredicate, LightingRuleStatus,
    LightingRulesPage, LightingRuntimeConditionalScenePageRequest, LightingRuntimeConditionalSceneStatus,
    LightingRuntimeConditionalSceneTransaction, LightingRuntimeConditionalScenesPage, LightingScenePageRequest,
    LightingSceneStatus, LightingSceneTransaction, LightingScenesPage, LightingState, LightingZoneMembershipsPage,
    LightingZonesPage, LockStatus, MaintenanceMode, MatrixState, MorseHoldTriggerPositionState, MorseProfileState,
    PeripheralStatus, PointingCapabilities, PointingConfig, ProtocolVersion,
    PutLightingAdvancedRuntimeConditionalSceneChunkRequest, PutLightingExtendedRuntimeConditionalSceneChunkRequest,
    PutLightingOverlayChunkRequest, PutLightingProgramChunkRequest, PutLightingRuleChunkRequest,
    PutLightingRuntimeConditionalSceneChunkRequest, PutLightingSceneChunkRequest, SetAutoMouseLayerConfigsRequest,
    SetComboBulkRequest, SetComboDefinitionBulkRequest, SetKeymapBulkRequest, SetLightingExtensionLayersRequest,
    SetLightingExtensionParamRequest, SetLightingExtensionStateRequest, SetLightingLayerPolicyRequest,
    SetLightingOutputModeRequest, SetLightingOverlayRequest, SetLightingSceneCellRequest, SetLightingStateRequest,
    SetLightingWakeLayersRequest, SetMorseBulkRequest, SetMorseHoldTriggerPositionsRequest, SetMorseProfileBulkRequest,
    SetMorseProfileEntryRequest, SplitCentralLatencyPolicy, SplitCentralLatencyState, SplitTransportState,
    StorageResetMode, UnsetLightingOverlayRequest, UnsetLightingSceneCellRequest,
};
use rynk::{Client, Driver, LayoutInfo, RynkDevice, RynkHostError, TopicEvent};
use wasm_bindgen::prelude::*;

use crate::transport::{JsByteLink, WasmReader, WasmWriter};

/// Live Rynk client handle exposed to JavaScript.
///
/// Wraps the session's `Client` + `Driver`. All methods are `&self`: a parked
/// `next_topic()` pull and up to four requests run concurrently (full-duplex),
/// with replies matched back by SEQ. Overlapping a `read_all_*` pager with a
/// bulk write is correct, just slower.
/// Dropping the handle, or closing the JS link, ends the session; the link
/// itself stays open until the page closes it.
#[wasm_bindgen]
pub struct RynkClient {
    client: Client,
    driver: Mutex<CriticalSectionRawMutex, Driver<WasmReader, WasmWriter>>,
}

/// Handshake over an already-open JS link and return a client. The link is the
/// web transport's [`RynkDevice`], so the browser path uses the same connect
/// lifecycle as the native USB/BLE transports.
#[wasm_bindgen]
pub async fn connect(link: JsByteLink) -> Result<RynkClient, JsValue> {
    let (client, driver) = link.connect().await?;
    Ok(RynkClient {
        client,
        driver: Mutex::new(driver),
    })
}

/// Resolve the input route using the same rules as the firmware.
#[wasm_bindgen]
pub fn decide_active_connection(status: ConnectionStatus) -> Option<ConnectionType> {
    status.decide_active()
}

/// Decode one tagged predicate body with the same postcard codec as firmware.
#[wasm_bindgen]
pub fn decode_lighting_predicate(tag: u8, body: Vec<u8>) -> Result<LightingRulePredicate, JsValue> {
    let mut predicate = LightingPredicate {
        tag,
        body: Default::default(),
    };
    predicate
        .body
        .extend_from_slice(&body)
        .map_err(|_| js_sys::Error::new("lighting predicate body exceeds the wire limit"))?;
    LightingRulePredicate::decode(predicate)
        .map_err(|error| js_sys::Error::new(&format!("invalid lighting predicate: {error:?}")).into())
}

/// Encode one typed predicate with the same postcard codec as firmware.
#[wasm_bindgen]
pub fn encode_lighting_predicate(predicate: LightingRulePredicate) -> Result<LightingPredicate, JsValue> {
    predicate
        .encode()
        .map_err(|error| js_sys::Error::new(&format!("invalid lighting predicate: {error:?}")).into())
}

/// Decode one byte-bounded rule page with the firmware's postcard codec.
#[wasm_bindgen]
pub fn decode_lighting_rules(bytes: Vec<u8>, count: u8) -> Result<JsValue, JsValue> {
    let mut remaining = bytes.as_slice();
    let mut rules = Vec::with_capacity(usize::from(count));
    for _ in 0..count {
        let (rule, rest) = postcard::take_from_bytes::<LightingRule>(remaining)
            .map_err(|error| js_sys::Error::new(&format!("invalid lighting rule page: {error}")))?;
        rule.validate()
            .map_err(|error| js_sys::Error::new(&format!("invalid lighting rule: {error:?}")))?;
        rules.push(rule);
        remaining = rest;
    }
    if !remaining.is_empty() {
        return Err(js_sys::Error::new("lighting rule page has trailing bytes").into());
    }
    serde_wasm_bindgen::to_value(&rules).map_err(Into::into)
}

/// Encode one rule for packing into a byte-bounded transaction chunk.
#[wasm_bindgen]
pub fn encode_lighting_rule(rule: LightingRule) -> Result<Vec<u8>, JsValue> {
    rule.validate()
        .map_err(|error| js_sys::Error::new(&format!("invalid lighting rule: {error:?}")))?;
    postcard::to_allocvec(&rule)
        .map_err(|error| js_sys::Error::new(&format!("could not encode lighting rule: {error}")).into())
}

impl RynkClient {
    /// Run one client future full-duplex: race it against locking the driver.
    /// The lock winner pumps both directions for every parked call, and
    /// releasing the lock when its own future resolves hands the pump to a
    /// parked call. A dead link surfaces from the pump arm and reproduces for
    /// every later call — the closed transport keeps reporting EOF.
    async fn drive<T>(&self, fut: impl Future<Output = Result<T, RynkHostError>>) -> Result<T, JsValue> {
        let mut fut = pin!(fut);
        match select(self.driver.lock(), &mut fut).await {
            Either::Second(r) => r.map_err(Into::into),
            Either::First(mut driver) => match select(driver.run(&self.client), &mut fut).await {
                Either::First(err) => Err(err.into()),
                Either::Second(r) => r.map_err(Into::into),
            },
        }
    }
}

#[wasm_bindgen]
impl RynkClient {
    /// Pull the next recognized topic push (server→host). Parks until one
    /// arrives; rejects when the link dies. Unrecognized topics are skipped.
    /// JS drives this in a loop, like the native `next_topic()` pull, and it
    /// runs concurrently with the request methods.
    pub async fn next_topic(&self) -> Result<TopicEvent, JsValue> {
        self.drive(async { Ok(self.client.next_topic().await) }).await
    }

    /// Replace macro `index` with `ops`; the native method takes the ops by reference.
    pub async fn write_macro(&self, index: u8, ops: Vec<MacroOp>) -> Result<(), JsValue> {
        self.drive(self.client.write_macro(index, &ops)).await
    }

    /// Bytes `ops` take of the keyboard's macro memory, `macro_space_size`: their
    /// encoding behind its length, a postcard varint the way the firmware keeps a
    /// slot. More than any keyboard holds when they overflow a `Macro`.
    pub fn macro_size(&self, ops: Vec<MacroOp>) -> usize {
        match Macro::from_slice(&ops) {
            Ok(m) => m.as_bytes().len() + if m.as_bytes().len() < 0x80 { 1 } else { 2 },
            Err(_) => usize::MAX,
        }
    }

    #[wasm_bindgen(unchecked_return_type = "MorseProfileState")]
    pub async fn read_morse_profile_state(&self) -> Result<JsValue, JsValue> {
        let state = self.drive(self.client.read_morse_profile_state()).await?;
        serde_wasm_bindgen::to_value(&state).map_err(|error| JsValue::from_str(&error.to_string()))
    }
    #[wasm_bindgen(unchecked_return_type = "MorseProfile[]")]
    pub async fn read_all_morse_profiles(&self) -> Result<JsValue, JsValue> {
        let profiles = self.drive(self.client.read_all_morse_profiles()).await?;
        serde_wasm_bindgen::to_value(&profiles).map_err(|error| JsValue::from_str(&error.to_string()))
    }

    pub async fn write_all_morse_profiles(
        &self,
        #[wasm_bindgen(unchecked_param_type = "MorseProfile[]")] profiles: JsValue,
    ) -> Result<(), JsValue> {
        let profiles =
            serde_wasm_bindgen::from_value(profiles).map_err(|error| JsValue::from_str(&error.to_string()))?;
        self.drive(self.client.write_all_morse_profiles(profiles)).await
    }

    #[wasm_bindgen(unchecked_return_type = "MorseProfile")]
    pub async fn get_morse_profile(&self, index: u8) -> Result<JsValue, JsValue> {
        let profile = self.drive(self.client.get_morse_profile(index)).await?;
        serde_wasm_bindgen::to_value(&profile).map_err(|error| JsValue::from_str(&error.to_string()))
    }

    pub async fn set_morse_profile(
        &self,
        index: u8,
        #[wasm_bindgen(unchecked_param_type = "MorseProfile")] profile: JsValue,
    ) -> Result<(), JsValue> {
        let profile = serde_wasm_bindgen::from_value(profile).map_err(|error| JsValue::from_str(&error.to_string()))?;
        self.drive(self.client.set_morse_profile(index, profile)).await
    }
}

/// Generate the typed wasm request methods from the native client shape.
/// Arguments and responses are tsify wire types, so wasm-bindgen marshals them
/// across the ABI and emits a precise `.d.ts` (no `JsValue`/`any`). Errors
/// convert to a JS `Error` via `RynkHostError: Into<JsValue>`; a dead link
/// surfaces from the pump arm the same way.
macro_rules! endpoints {
    ($( $name:ident ( $($arg:ident : $arg_ty:ty),* ) -> $rty:ty ),* $(,)?) => {
        #[wasm_bindgen]
        impl RynkClient {
            $(
                pub async fn $name(&self, $($arg: $arg_ty),*) -> Result<$rty, JsValue> {
                    self.drive(self.client.$name($($arg),*)).await
                }
            )*
        }
    };
}

endpoints! {
    // system
    get_version() -> ProtocolVersion,
    get_capabilities() -> DeviceCapabilities,
    get_device_info() -> DeviceInfo,
    get_build_info() -> BuildInfo,
    reboot() -> (),
    bootloader_jump() -> (),
    peripheral_bootloader_jump(slot: u8) -> (),
    storage_reset(mode: StorageResetMode) -> (),
    // lock gate
    get_lock_status() -> LockStatus,
    unlock_poll() -> LockStatus,
    lock() -> (),
    // keymap
    get_key(layer: u8, row: u8, col: u8) -> KeyAction,
    set_key(layer: u8, row: u8, col: u8, action: KeyAction) -> (),
    get_default_layer() -> u8,
    set_default_layer(layer: u8) -> (),
    get_layer_metadata(layer: u8) -> LayerMetadata,
    set_layer_metadata(layer: u8, metadata: LayerMetadata) -> (),
    get_encoder(encoder_id: u8, layer: u8) -> EncoderAction,
    set_encoder(encoder_id: u8, layer: u8, action: EncoderAction) -> (),
    get_keymap_bulk(layer: u8, start_row: u8, start_col: u8) -> GetKeymapBulkResponse,
    set_keymap_bulk(request: SetKeymapBulkRequest) -> (),
    // whole-resource pagers
    read_all_keymap() -> Vec<KeyAction>,
    write_all_keymap(actions: Vec<KeyAction>) -> (),
    write_keymap_from(start: u16, actions: Vec<KeyAction>) -> (),
    read_all_combos() -> Vec<Combo>,
    write_all_combos(configs: Vec<Combo>) -> (),
    read_all_combo_definitions() -> Vec<ComboDefinition>,
    write_all_combo_definitions(definitions: Vec<ComboDefinition>) -> (),
    read_all_morses() -> Vec<Morse>,
    write_all_morses(configs: Vec<Morse>) -> (),
    get_layout() -> LayoutInfo,
    // combos / forks / morse / macros
    get_combo(index: u8) -> Combo,
    set_combo(index: u8, config: Combo) -> (),
    get_combo_bulk(start_index: u8) -> GetComboBulkResponse,
    set_combo_bulk(request: SetComboBulkRequest) -> (),
    get_combo_definition(index: u8) -> ComboDefinition,
    set_combo_definition(index: u8, definition: ComboDefinition) -> (),
    get_combo_definition_bulk(start_index: u8) -> GetComboDefinitionBulkResponse,
    set_combo_definition_bulk(request: SetComboDefinitionBulkRequest) -> (),
    get_fork(index: u8) -> Fork,
    set_fork(index: u8, config: Fork) -> (),
    get_morse(index: u8) -> Morse,
    set_morse(index: u8, config: Morse) -> (),
    get_morse_bulk(start_index: u8) -> GetMorseBulkResponse,
    set_morse_bulk(request: SetMorseBulkRequest) -> (),
    get_morse_hold_trigger_positions() -> MorseHoldTriggerPositionState,
    set_morse_hold_trigger_positions(request: SetMorseHoldTriggerPositionsRequest) -> (),
    get_morse_profile_count() -> u8,
    get_morse_profile_bulk(start_index: u8) -> GetMorseProfileBulkResponse,
    set_morse_profile_bulk(request: SetMorseProfileBulkRequest) -> (),
    get_morse_profile_state(offset: u8) -> MorseProfileState,
    set_morse_profile_entry(request: SetMorseProfileEntryRequest) -> (),
    delete_morse_profile(index: u8) -> (),
    read_macro(index: u8) -> Vec<MacroOp>,
    // pointing
    get_pointing_capabilities() -> PointingCapabilities,
    get_pointing_config() -> PointingConfig,
    set_pointing_config(config: PointingConfig) -> PointingConfig,
    // behavior
    get_behavior() -> BehaviorConfig,
    set_behavior(config: BehaviorConfig) -> (),
    get_split_central_latency() -> SplitCentralLatencyState,
    set_split_central_latency(policy: SplitCentralLatencyPolicy) -> SplitCentralLatencyState,
    get_behavior_options() -> BehaviorOptions,
    set_behavior_options(options: BehaviorOptions) -> (),
    get_auto_mouse_layer_configs() -> AutoMouseLayerConfigState,
    set_auto_mouse_layer_configs(request: SetAutoMouseLayerConfigsRequest) -> (),
    // status
    get_current_layer() -> u8,
    get_layer_state() -> LayerState,
    get_modifier_state() -> ModifierCombination,
    get_matrix_state() -> MatrixState,
    get_battery_status() -> BatteryStatus,
    get_led_indicator() -> LedIndicator,
    get_peripheral_status(slot: u8) -> PeripheralStatus,
    get_wpm() -> u16,
    get_sleep_state() -> bool,
    get_maintenance_mode() -> MaintenanceMode,
    get_split_transport() -> SplitTransportState,
    // lighting
    get_lighting_capabilities() -> LightingCapabilities,
    get_lighting_state() -> LightingState,
    get_lighting_output_mode() -> LightingOutputModeState,
    set_lighting_output_mode(request: SetLightingOutputModeRequest) -> LightingOutputModeState,
    set_lighting_wake_layers(request: SetLightingWakeLayersRequest) -> LightingOutputModeState,
    set_lighting_state(request: SetLightingStateRequest) -> LightingState,
    get_lighting_keys(request: LightingPageRequest) -> LightingKeysPage,
    get_lighting_physical_keys(request: LightingPageRequest) -> LightingPhysicalKeysPage,
    get_lighting_leds(request: LightingPageRequest) -> LightingLedsPage,
    get_lighting_zones(request: LightingPageRequest) -> LightingZonesPage,
    get_lighting_zone_memberships(request: LightingPageRequest) -> LightingZoneMembershipsPage,
    get_lighting_outputs(request: LightingPageRequest) -> LightingOutputsPage,
    get_lighting_routes(request: LightingPageRequest) -> LightingRoutesPage,
    set_lighting_overlay(request: SetLightingOverlayRequest) -> LightingState,
    unset_lighting_overlay(request: UnsetLightingOverlayRequest) -> LightingState,
    clear_lighting_overlay(request: ClearLightingOverlayRequest) -> LightingState,
    begin_lighting_overlay_replace(request: BeginLightingOverlayReplaceRequest) -> LightingOverlayTransaction,
    put_lighting_overlay_chunk(request: PutLightingOverlayChunkRequest) -> (),
    commit_lighting_overlay_replace(request: CommitLightingOverlayReplaceRequest) -> LightingState,
    abort_lighting_overlay_replace(request: AbortLightingOverlayReplaceRequest) -> (),
    get_lighting_overlay(request: LightingOverlayPageRequest) -> LightingOverlayPage,
    get_lighting_extension() -> LightingExtension,
    get_lighting_extension_names(request: LightingExtensionNamesRequest) -> LightingExtensionNamesPage,
    set_lighting_extension_state(request: SetLightingExtensionStateRequest) -> LightingState,
    get_lighting_extension_layers() -> LightingExtensionLayers,
    set_lighting_extension_layers(request: SetLightingExtensionLayersRequest) -> LightingState,
    get_lighting_extension_params(request: LightingExtensionParamsRequest) -> LightingExtensionParamsPage,
    set_lighting_extension_param(request: SetLightingExtensionParamRequest) -> LightingState,
    get_lighting_scene_status() -> LightingSceneStatus,
    get_lighting_scenes(request: LightingScenePageRequest) -> LightingScenesPage,
    get_lighting_compiled_scene_status() -> LightingCompiledSceneStatus,
    get_lighting_compiled_scenes(request: LightingPageRequest) -> LightingCompiledScenesPage,
    get_lighting_conditional_scene_status() -> LightingConditionalSceneStatus,
    get_lighting_conditional_scenes(request: LightingPageRequest) -> LightingConditionalScenesPage,
    get_lighting_runtime_conditional_scene_status() -> LightingRuntimeConditionalSceneStatus,
    get_lighting_runtime_conditional_scenes(request: LightingRuntimeConditionalScenePageRequest) -> LightingRuntimeConditionalScenesPage,
    begin_lighting_runtime_conditional_scene_replace(request: BeginLightingRuntimeConditionalSceneReplaceRequest) -> LightingRuntimeConditionalSceneTransaction,
    put_lighting_runtime_conditional_scene_chunk(request: PutLightingRuntimeConditionalSceneChunkRequest) -> (),
    commit_lighting_runtime_conditional_scene_replace(request: CommitLightingRuntimeConditionalSceneReplaceRequest) -> LightingState,
    abort_lighting_runtime_conditional_scene_replace(request: AbortLightingRuntimeConditionalSceneReplaceRequest) -> (),
    get_lighting_extended_runtime_conditional_scene_status() -> LightingRuntimeConditionalSceneStatus,
    get_lighting_extended_runtime_conditional_scenes(request: LightingRuntimeConditionalScenePageRequest) -> LightingExtendedRuntimeConditionalScenesPage,
    begin_lighting_extended_runtime_conditional_scene_replace(request: BeginLightingRuntimeConditionalSceneReplaceRequest) -> LightingRuntimeConditionalSceneTransaction,
    put_lighting_extended_runtime_conditional_scene_chunk(request: PutLightingExtendedRuntimeConditionalSceneChunkRequest) -> (),
    commit_lighting_extended_runtime_conditional_scene_replace(request: CommitLightingRuntimeConditionalSceneReplaceRequest) -> LightingState,
    abort_lighting_extended_runtime_conditional_scene_replace(request: AbortLightingRuntimeConditionalSceneReplaceRequest) -> (),
    get_lighting_advanced_runtime_conditional_scene_status() -> LightingRuntimeConditionalSceneStatus,
    get_lighting_advanced_runtime_conditional_scenes(request: LightingRuntimeConditionalScenePageRequest) -> LightingAdvancedRuntimeConditionalScenesPage,
    begin_lighting_advanced_runtime_conditional_scene_replace(request: BeginLightingRuntimeConditionalSceneReplaceRequest) -> LightingRuntimeConditionalSceneTransaction,
    put_lighting_advanced_runtime_conditional_scene_chunk(request: PutLightingAdvancedRuntimeConditionalSceneChunkRequest) -> (),
    commit_lighting_advanced_runtime_conditional_scene_replace(request: CommitLightingRuntimeConditionalSceneReplaceRequest) -> LightingState,
    abort_lighting_advanced_runtime_conditional_scene_replace(request: AbortLightingRuntimeConditionalSceneReplaceRequest) -> (),
    get_lighting_rule_status() -> LightingRuleStatus,
    get_lighting_rules(request: LightingRuntimeConditionalScenePageRequest) -> LightingRulesPage,
    begin_lighting_rule_replace(request: BeginLightingRuntimeConditionalSceneReplaceRequest) -> LightingRuntimeConditionalSceneTransaction,
    put_lighting_rule_chunk(request: PutLightingRuleChunkRequest) -> (),
    get_lighting_program_status() -> LightingProgramStatus,
    get_lighting_program_chunk(request: LightingProgramChunkRequest) -> LightingProgramChunk,
    put_lighting_program_chunk(request: PutLightingProgramChunkRequest) -> (),
    commit_lighting_program(request: CommitLightingProgramRequest) -> LightingProgramStatus,
    commit_lighting_rule_replace(request: CommitLightingRuntimeConditionalSceneReplaceRequest) -> LightingState,
    abort_lighting_rule_replace(request: AbortLightingRuntimeConditionalSceneReplaceRequest) -> (),
    set_lighting_scene_cell(request: SetLightingSceneCellRequest) -> LightingState,
    unset_lighting_scene_cell(request: UnsetLightingSceneCellRequest) -> LightingState,
    set_lighting_layer_policy(request: SetLightingLayerPolicyRequest) -> LightingState,
    begin_lighting_scene_replace(request: BeginLightingSceneReplaceRequest) -> LightingSceneTransaction,
    put_lighting_scene_chunk(request: PutLightingSceneChunkRequest) -> (),
    commit_lighting_scene_replace(request: CommitLightingSceneReplaceRequest) -> LightingState,
    abort_lighting_scene_replace(request: AbortLightingSceneReplaceRequest) -> (),
    // connection
    get_connection_type() -> ConnectionType,
    get_connection_status() -> ConnectionStatus,
    switch_ble_profile(slot: u8) -> (),
    clear_ble_profile(slot: u8) -> (),
    disconnect_ble_profile(slot: u8) -> (),
    clear_all_ble_profiles() -> (),
    get_auto_switch_transport() -> bool,
    set_auto_switch_transport(enabled: bool) -> (),
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::rc::Rc;

    use js_sys::{Function, Promise, Uint8Array};
    use rynk::rmk_types::protocol::rynk::command::Cmd;
    use rynk::rmk_types::protocol::rynk::{RynkError, RynkHeader, encode_frame};
    use wasm_bindgen::JsCast;
    use wasm_bindgen_test::wasm_bindgen_test;

    use super::*;

    #[derive(Default)]
    struct LinkState {
        /// CMDs of the frames handed to `send`, in order.
        sent: Vec<Cmd>,
        inbox: VecDeque<Vec<u8>>,
        parked_recv: Option<Function>,
    }

    /// A firmware stand-in that answers only the connect handshake, like a
    /// keyboard that resets on `Reboot`/`BootloaderJump` and never replies.
    #[wasm_bindgen]
    struct HandshakeOnlyLink {
        state: Rc<RefCell<LinkState>>,
    }

    #[wasm_bindgen]
    impl HandshakeOnlyLink {
        #[wasm_bindgen(getter)]
        pub fn label(&self) -> String {
            "handshake-only".into()
        }

        pub fn send(&self, frame: Uint8Array) -> Promise {
            let frame = frame.to_vec();
            let mut state = self.state.borrow_mut();
            if let Some(header) = RynkHeader::peek(&frame) {
                state.sent.push(header.cmd);
                let mut answer = vec![0u8; 256];
                let len = if header.cmd == Cmd::GetVersion {
                    Some(encode_frame(
                        &mut answer,
                        header,
                        &Ok::<_, RynkError>(ProtocolVersion::CURRENT),
                    ))
                } else if header.cmd == Cmd::GetCapabilities {
                    let caps = DeviceCapabilities {
                        max_payload_size: 64,
                        ..Default::default()
                    };
                    Some(encode_frame(&mut answer, header, &Ok::<_, RynkError>(caps)))
                } else {
                    None
                };
                if let Some(len) = len {
                    answer.truncate(len.unwrap());
                    match state.parked_recv.take() {
                        Some(resolve) => {
                            resolve.call1(&JsValue::NULL, &Uint8Array::from(&answer[..])).unwrap();
                        }
                        None => state.inbox.push_back(answer),
                    }
                }
            }
            Promise::resolve(&JsValue::UNDEFINED)
        }

        pub fn recv(&self) -> Promise {
            if let Some(chunk) = self.state.borrow_mut().inbox.pop_front() {
                return Promise::resolve(&JsValue::from(Uint8Array::from(&chunk[..])));
            }
            let state = self.state.clone();
            Promise::new(&mut |resolve, _| state.borrow_mut().parked_recv = Some(resolve))
        }
    }

    async fn connected() -> (RynkClient, Rc<RefCell<LinkState>>) {
        let state = Rc::new(RefCell::new(LinkState::default()));
        let link: JsByteLink = JsValue::from(HandshakeOnlyLink { state: state.clone() }).unchecked_into();
        let client = connect(link).await.unwrap();
        (client, state)
    }

    /// With no parked `next_topic` or other call to pump the driver, the
    /// resolving call is the only pump: once it returns, nothing will write a
    /// frame still queued behind it, and the keyboard never resets.
    #[wasm_bindgen_test]
    async fn standalone_reboot_is_written_before_it_resolves() {
        let (client, state) = connected().await;
        client.reboot().await.unwrap();
        assert!(
            state.borrow().sent.contains(&Cmd::Reboot),
            "reboot resolved without its frame reaching the link; sent: {:?}",
            state.borrow().sent
        );
    }

    #[wasm_bindgen_test]
    async fn standalone_bootloader_jump_is_written_before_it_resolves() {
        let (client, state) = connected().await;
        client.bootloader_jump().await.unwrap();
        assert!(
            state.borrow().sent.contains(&Cmd::BootloaderJump),
            "bootloader_jump resolved without its frame reaching the link; sent: {:?}",
            state.borrow().sent
        );
    }
}
