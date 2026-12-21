use rmk_types::ble::BleState;
use rmk_types::connection::ConnectionType;

use super::compositor::{Contribution, FrameTarget, LightingSource, RenderError, RenderInput};
use super::context::{IndicatorState, LightingContext, LightingContextProvider, SplitForce};
use super::effect::{BuiltinEffect, EffectSample, LightingEffect};
use super::topology::LedSlot;
use crate::types::battery::{BatteryStatus, ChargeState};

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct SceneCell<E> {
    pub slot: LedSlot,
    pub effect: E,
}

/// A pre-resolved sparse scene. Key, stable-ID, and zone selectors are
/// resolved to local slots when configuration is installed, not while
/// rendering.
#[derive(Copy, Clone, Debug)]
pub struct SparseScene<'a, E> {
    pub cells: &'a [SceneCell<E>],
}

impl<C, Context, E> LightingSource<C, Context> for SparseScene<'_, E>
where
    E: LightingEffect<C>,
{
    fn len(&self, _: &RenderInput<'_, Context>) -> usize {
        self.cells.len()
    }

    fn slot(&self, index: usize, _: &RenderInput<'_, Context>) -> LedSlot {
        self.cells[index].slot
    }

    fn contribution(&mut self, index: usize, input: &RenderInput<'_, Context>) -> Contribution<C> {
        Contribution::Opaque(self.cells[index].effect.sample(input.now_ms))
    }
}

#[derive(Copy, Clone, Debug)]
pub struct LayerScene<'a, E> {
    pub layer: u8,
    pub cells: &'a [SceneCell<E>],
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum LayerPolicy {
    /// Only the effective layer contributes.
    EffectiveOnly,
    /// Default first, then the complete active set in ascending RMK layer
    /// precedence, with the effective layer last. Sparse cells fall through.
    ActiveStack,
}

/// RMK's built-in, layer-aware sparse source.
#[derive(Copy, Clone, Debug)]
pub struct LayerScenes<'a, E> {
    pub scenes: &'a [LayerScene<'a, E>],
    pub policy: LayerPolicy,
}

impl<'a, E> LayerScenes<'a, E> {
    /// Number of board-compiled cells across every configured layer.
    pub fn cell_count(&self) -> usize {
        self.scenes.iter().map(|scene| scene.cells.len()).sum()
    }

    /// Iterate every board-compiled cell in declaration order while retaining
    /// the layer carried by its enclosing scene.
    pub fn cells(&self) -> impl Iterator<Item = (u8, &'a SceneCell<E>)> + '_ {
        self.scenes
            .iter()
            .flat_map(|scene| scene.cells.iter().map(move |cell| (scene.layer, cell)))
    }

    fn for_each_active_scene<'b>(&'b self, context: &LightingContext, mut visit: impl FnMut(&'b [SceneCell<E>])) {
        let effective = context.layers.effective;
        let visit_layer = |layer: u8, visit: &mut dyn FnMut(&'b [SceneCell<E>])| {
            for scene in self.scenes {
                if scene.layer == layer && !scene.cells.is_empty() {
                    visit(scene.cells);
                }
            }
        };
        match self.policy {
            LayerPolicy::EffectiveOnly => visit_layer(effective, &mut visit),
            LayerPolicy::ActiveStack => {
                let default = context.layers.default;
                visit_layer(default, &mut visit);
                let mut mask = context.layers.active_bits();
                if default < super::context::LayerState::CAPACITY {
                    mask &= !(1u64 << default);
                }
                if effective < super::context::LayerState::CAPACITY {
                    mask &= !(1u64 << effective);
                }
                while mask != 0 {
                    let layer = mask.trailing_zeros() as u8;
                    mask &= mask - 1;
                    visit_layer(layer, &mut visit);
                }
                if effective != default {
                    visit_layer(effective, &mut visit);
                }
            }
        }
    }

    fn cell_for_layer(&self, layer: u8, wanted: &mut usize) -> Option<&SceneCell<E>> {
        for scene in self.scenes.iter().filter(|scene| scene.layer == layer) {
            if *wanted < scene.cells.len() {
                return Some(&scene.cells[*wanted]);
            }
            *wanted -= scene.cells.len();
        }
        None
    }

    fn cell_at(&self, context: &LightingContext, mut wanted: usize) -> &SceneCell<E> {
        let effective = context.layers.effective;
        match self.policy {
            LayerPolicy::EffectiveOnly => self.cell_for_layer(effective, &mut wanted),
            LayerPolicy::ActiveStack => {
                let default = context.layers.default;
                if let Some(cell) = self.cell_for_layer(default, &mut wanted) {
                    return cell;
                }
                for layer in 0..super::context::LayerState::CAPACITY {
                    if layer != default
                        && layer != effective
                        && context.layers.is_active(layer)
                        && let Some(cell) = self.cell_for_layer(layer, &mut wanted)
                    {
                        return cell;
                    }
                }
                if effective != default {
                    self.cell_for_layer(effective, &mut wanted)
                } else {
                    None
                }
            }
        }
        .expect("LightingSource index must be below len")
    }

    fn included_len(&self, context: &LightingContext) -> usize {
        let effective = context.layers.effective;
        self.scenes
            .iter()
            .filter(|scene| match self.policy {
                LayerPolicy::EffectiveOnly => scene.layer == effective,
                LayerPolicy::ActiveStack => {
                    scene.layer == context.layers.default
                        || scene.layer == effective
                        || context.layers.is_active(scene.layer)
                }
            })
            .map(|scene| scene.cells.len())
            .sum()
    }
}

impl<C, Context, E> LightingSource<C, Context> for LayerScenes<'_, E>
where
    E: LightingEffect<C>,
    Context: LightingContextProvider,
{
    fn len(&self, input: &RenderInput<'_, Context>) -> usize {
        self.included_len(input.context.lighting_context())
    }

    fn slot(&self, index: usize, input: &RenderInput<'_, Context>) -> LedSlot {
        self.cell_at(input.context.lighting_context(), index).slot
    }

    fn contribution(&mut self, index: usize, input: &RenderInput<'_, Context>) -> Contribution<C> {
        Contribution::Opaque(
            self.cell_at(input.context.lighting_context(), index)
                .effect
                .sample(input.now_ms),
        )
    }

    fn validate_slots(&self, frame_len: usize, input: &RenderInput<'_, Context>) -> Result<(), RenderError> {
        if self.scenes.is_empty() {
            return Ok(());
        }
        let mut err = Ok(());
        self.for_each_active_scene(input.context.lighting_context(), |cells| {
            if err.is_ok() {
                for cell in cells {
                    if cell.slot.index() >= frame_len {
                        err = Err(RenderError::SlotOutOfRange {
                            slot: cell.slot,
                            frame_len,
                        });
                        return;
                    }
                }
            }
        });
        err
    }

    fn render_into(&mut self, input: &RenderInput<'_, Context>, target: &mut FrameTarget<'_, C>)
    where
        C: Copy,
    {
        if self.scenes.is_empty() {
            return;
        }
        self.for_each_active_scene(input.context.lighting_context(), |cells| {
            for cell in cells {
                target.emit(cell.slot, Contribution::Opaque(cell.effect.sample(input.now_ms)));
            }
        });
    }
}

/// Board-owned lookup used by declarative battery conditions. Node IDs match
/// lighting topology node IDs, so a split board can expose each half without
/// embedding board-specific left/right semantics in the renderer.
pub trait BatteryStatusProvider {
    fn battery_status(&self, node: u8) -> BatteryStatus;
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct LayerCondition {
    pub layer: u8,
    pub active: bool,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ChargeCondition {
    Any,
    Charging,
    Discharging,
    Unknown,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct BatteryCondition {
    pub node: u8,
    pub min_level: Option<u8>,
    pub max_level: Option<u8>,
    pub charge: ChargeCondition,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ActiveTransport {
    Usb,
    Ble,
    NoneActive,
}

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct ConnectionCondition {
    pub transport: Option<ActiveTransport>,
    pub profile: Option<u8>,
    pub ble_state: Option<BleState>,
    /// Gate on a specific slot holding (or not holding) a stored bond,
    /// independent of which profile is active. This is what lets one rule per
    /// slot key say "paired" or "empty" for every slot at once.
    pub bonded: Option<BondedSlotCondition>,
    /// Gate on USB being plugged and routable, whether or not it carries
    /// output — the difference between a USB key shown "ready" and "active".
    pub usb_connected: Option<bool>,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct BondedSlotCondition {
    pub slot: u8,
    pub bonded: bool,
}

/// Satisfied when the extension band's enabled state equals `enabled`. An
/// extension is enabled when its [`ExtensionState::value`] is non-zero, which
/// is what `RgbTog` flips, so this is how a key can indicate whether effects
/// are currently rendering.
///
/// [`ExtensionState::value`]: crate::lighting::ExtensionState::value
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct EffectsCondition {
    pub enabled: bool,
}

/// Satisfied when every layer in `active` is active and none in `inactive`
/// is, both as bitmasks (bit N = layer N). `LayerCondition` watches one layer;
/// this is what a status layer needs to show which *other* layers are held
/// while it is.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct LayersCondition {
    pub active: u32,
    pub inactive: u32,
}

impl LayersCondition {
    pub const fn matches(self, active_bits: u64) -> bool {
        let active = active_bits as u32;
        active & self.active == self.active && active & self.inactive == 0
    }
}

/// Satisfied when every named host lock indicator has the wanted state.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct IndicatorCondition {
    pub num_lock: Option<bool>,
    pub caps_lock: Option<bool>,
    pub scroll_lock: Option<bool>,
}

impl IndicatorCondition {
    pub fn matches(self, indicators: IndicatorState) -> bool {
        [
            (self.num_lock, indicators.num_lock),
            (self.caps_lock, indicators.caps_lock),
            (self.scroll_lock, indicators.scroll_lock),
        ]
        .into_iter()
        .all(|(wanted, actual)| wanted.is_none_or(|wanted| wanted == actual))
    }
}

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct MaintenanceCondition {
    pub unlocked: bool,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum SplitLink {
    Wired,
    Ble,
}

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct SplitTransportCondition {
    pub link: Option<SplitLink>,
    pub force: Option<SplitForce>,
}

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct ConditionSet {
    pub layer: Option<LayerCondition>,
    pub battery: Option<BatteryCondition>,
    pub connection: Option<ConnectionCondition>,
    /// Satisfied when the live output-mode policy equals this. The engine
    /// hands the policy to every source through the render input; where it
    /// is absent the rule is unsatisfiable rather than true, so it never
    /// fires where it cannot be evaluated.
    pub output_mode: Option<OutputMode>,
    /// Satisfied when the extension band's enabled state matches. Absent
    /// (an extension with no state) it is unsatisfiable, on the same grounds
    /// as `output_mode`.
    pub effects: Option<EffectsCondition>,
    /// Satisfied when the context's active-layer set contains every layer in
    /// `active` and none in `inactive`.
    pub layers: Option<LayersCondition>,
    /// Satisfied when the host's lock indicators match every named one.
    pub indicators: Option<IndicatorCondition>,
    /// Satisfied when the maintenance gate has the requested lock state.
    pub maintenance: Option<MaintenanceCondition>,
    /// Satisfied by an automatic split-link selector in the requested state.
    pub split_transport: Option<SplitTransportCondition>,
}

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub enum OutputMode {
    #[default]
    AlwaysOn,
    AlwaysOff,
    PoweredOnly,
}

/// Which power source a split renderer uses for `PoweredOnly`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub enum PoweredOnlyScope {
    /// Follow the authoritative renderer's power state on every node.
    #[default]
    Authority,
    /// Let each renderer use its own node's local VBUS state.
    Local,
}

impl OutputMode {
    pub const fn next(self) -> Self {
        match self {
            Self::AlwaysOn => Self::AlwaysOff,
            Self::AlwaysOff => Self::PoweredOnly,
            Self::PoweredOnly => Self::AlwaysOn,
        }
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct OutputModeIndicator {
    pub slot: LedSlot,
    pub always_on: BuiltinEffect,
    pub always_off: BuiltinEffect,
    pub powered_only: BuiltinEffect,
}

impl OutputModeIndicator {
    pub const fn effect(self, mode: OutputMode) -> BuiltinEffect {
        match mode {
            OutputMode::AlwaysOn => self.always_on,
            OutputMode::AlwaysOff => self.always_off,
            OutputMode::PoweredOnly => self.powered_only,
        }
    }
}

/// Optional board controls compiled from `[lighting.controls]`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct LightingControls {
    /// Legacy two-state action retained for existing boards.
    pub output_toggle_user_action: Option<u8>,
    pub output_mode_cycle_user_action: Option<u8>,
    /// Layers that temporarily wake lighting while held, as a bitmask over
    /// [`LayerState`](crate::lighting::LayerState)'s layers. A set rather than
    /// one layer, so waking is not limited to a single "magic" layer, and a
    /// mask rather than a list because the active layers are already one --
    /// the check is a single AND. Zero means no layer wakes lighting.
    pub wake_layers: u64,
    /// After the last wake layer releases, lighting stays awake and the
    /// released layers keep rendering as if still active for this long, so a
    /// tap of a status layer shows it for a moment rather than a flicker.
    /// Zero stops the wake with the release.
    pub wake_linger_ms: u32,
    pub initial_output_mode: OutputMode,
    pub powered_only_scope: PoweredOnlyScope,
    pub output_mode_indicator: Option<OutputModeIndicator>,
}

impl BatteryCondition {
    pub(crate) fn matches<Batteries: BatteryStatusProvider + ?Sized>(self, batteries: &Batteries) -> bool {
        let BatteryStatus::Available { charge_state, level } = batteries.battery_status(self.node) else {
            return false;
        };
        if !matches!(
            (self.charge, charge_state),
            (ChargeCondition::Any, _)
                | (ChargeCondition::Charging, ChargeState::Charging)
                | (ChargeCondition::Discharging, ChargeState::Discharging)
                | (ChargeCondition::Unknown, ChargeState::Unknown)
        ) {
            return false;
        }
        if self.min_level.is_none() && self.max_level.is_none() {
            return true;
        }
        let Some(level) = level else {
            return false;
        };
        self.min_level.is_none_or(|min| level >= min) && self.max_level.is_none_or(|max| level <= max)
    }
}

impl ConnectionCondition {
    pub(crate) fn matches(self, context: &LightingContext) -> bool {
        let connection = context.connection;
        if let Some(wanted) = self.transport {
            let active = match connection.active {
                Some(ConnectionType::Usb) => ActiveTransport::Usb,
                Some(ConnectionType::Ble) => ActiveTransport::Ble,
                None => ActiveTransport::NoneActive,
            };
            if active != wanted {
                return false;
            }
        }
        if self.profile.is_some_and(|profile| connection.profile != profile)
            || self.ble_state.is_some_and(|state| connection.ble_state != state)
        {
            return false;
        }
        if let Some(wanted) = self.bonded {
            let bonded = (context.bonded_slots >> wanted.slot) & 1 == 1;
            if bonded != wanted.bonded {
                return false;
            }
        }
        self.usb_connected
            .is_none_or(|wanted| connection.usb_ready == wanted)
    }
}

impl ConditionSet {
    // Both the compiled and the runtime rule sources call this; inlined into
    // each, it costs flash a board may not have.
    #[inline(never)]
    pub(crate) fn matches<Context, Batteries>(
        &self,
        context: &Context,
        batteries: &Batteries,
        output_mode: Option<OutputMode>,
        effects_enabled: Option<bool>,
    ) -> bool
    where
        Context: LightingContextProvider,
        Batteries: BatteryStatusProvider + ?Sized,
    {
        if let Some(wanted) = self.output_mode
            && output_mode != Some(wanted)
        {
            return false;
        }
        if let Some(wanted) = self.effects
            && effects_enabled != Some(wanted.enabled)
        {
            return false;
        }
        if let Some(condition) = self.layer
            && context.lighting_context().layers.is_active(condition.layer) != condition.active
        {
            return false;
        }
        if let Some(condition) = self.layers
            && !condition.matches(context.lighting_context().layers.active_bits())
        {
            return false;
        }
        if let Some(condition) = self.indicators
            && !condition.matches(context.lighting_context().indicators)
        {
            return false;
        }
        if let Some(condition) = self.maintenance
            && context.lighting_context().maintenance_unlocked != condition.unlocked
        {
            return false;
        }
        if let Some(condition) = self.split_transport {
            let state = context.lighting_context().split_transport;
            if !state.auto
                || condition.force.is_some_and(|force| force != state.force)
                || condition
                    .link
                    .is_some_and(|link| matches!(link, SplitLink::Wired) != state.wired)
            {
                return false;
            }
        }
        if let Some(condition) = self.connection
            && !condition.matches(context.lighting_context())
        {
            return false;
        }
        let Some(condition) = self.battery else {
            return true;
        };
        condition.matches(batteries)
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ConditionalSceneCell<E> {
    pub conditions: ConditionSet,
    pub slot: LedSlot,
    pub effect: E,
}

/// Immutable conditional cells compiled from `keyboard.toml`.
///
/// Matching cells compose in declaration order. This permits a broad rule to
/// establish a default and a later, narrower rule to override the same LED.
#[derive(Copy, Clone, Debug)]
pub struct ConditionalScenes<'a, E, Batteries: ?Sized> {
    pub cells: &'a [ConditionalSceneCell<E>],
    pub batteries: &'a Batteries,
}

impl<'a, E, Batteries: ?Sized> ConditionalScenes<'a, E, Batteries> {
    pub const fn new(cells: &'a [ConditionalSceneCell<E>], batteries: &'a Batteries) -> Self {
        Self { cells, batteries }
    }

    pub const fn cell_count(&self) -> usize {
        self.cells.len()
    }

    fn cell_at<Context>(&self, input: &RenderInput<'_, Context>, mut wanted: usize) -> &ConditionalSceneCell<E>
    where
        Context: LightingContextProvider,
        Batteries: BatteryStatusProvider,
    {
        for cell in self.cells.iter().filter(|cell| {
            cell.conditions.matches(
                input.context,
                self.batteries,
                input.policy.output_mode,
                input.policy.effects_enabled,
            )
        }) {
            if wanted == 0 {
                return cell;
            }
            wanted -= 1;
        }
        panic!("LightingSource index must be below len")
    }
}

impl<C, Context, E, Batteries> LightingSource<C, Context> for ConditionalScenes<'_, E, Batteries>
where
    Context: LightingContextProvider,
    E: LightingEffect<C>,
    Batteries: BatteryStatusProvider + ?Sized,
{
    fn len(&self, input: &RenderInput<'_, Context>) -> usize {
        self.cells
            .iter()
            .filter(|cell| {
                cell.conditions.matches(
                    input.context,
                    self.batteries,
                    input.policy.output_mode,
                    input.policy.effects_enabled,
                )
            })
            .count()
    }

    fn slot(&self, index: usize, input: &RenderInput<'_, Context>) -> LedSlot {
        self.cell_at(input, index).slot
    }

    fn contribution(&mut self, index: usize, input: &RenderInput<'_, Context>) -> Contribution<C> {
        Contribution::Opaque(self.cell_at(input, index).effect.sample(input.now_ms))
    }

    fn validate_slots(&self, frame_len: usize, input: &RenderInput<'_, Context>) -> Result<(), RenderError> {
        for cell in self.cells {
            if cell.slot.index() >= frame_len
                && cell.conditions.matches(
                    input.context,
                    self.batteries,
                    input.policy.output_mode,
                    input.policy.effects_enabled,
                )
            {
                return Err(RenderError::SlotOutOfRange {
                    slot: cell.slot,
                    frame_len,
                });
            }
        }
        Ok(())
    }

    fn render_into(&mut self, input: &RenderInput<'_, Context>, target: &mut FrameTarget<'_, C>)
    where
        C: Copy,
    {
        for cell in self.cells {
            if cell.conditions.matches(
                input.context,
                self.batteries,
                input.policy.output_mode,
                input.policy.effects_enabled,
            ) {
                target.emit(cell.slot, Contribution::Opaque(cell.effect.sample(input.now_ms)));
            }
        }
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Indicator {
    NumLock,
    CapsLock,
    ScrollLock,
    Compose,
    Kana,
}

#[derive(Copy, Clone, Debug)]
pub struct IndicatorScene<'a, E> {
    pub indicator: Indicator,
    pub active: bool,
    pub cells: &'a [SceneCell<E>],
}

/// Sparse status scenes driven from the authoritative indicator snapshot.
/// Multiple matching scenes compose in declaration order within the source.
#[derive(Copy, Clone, Debug)]
pub struct IndicatorScenes<'a, E> {
    pub scenes: &'a [IndicatorScene<'a, E>],
}

impl<E> IndicatorScenes<'_, E> {
    fn scene_active<Context: LightingContextProvider>(scene: &IndicatorScene<'_, E>, context: &Context) -> bool {
        let indicators = context.lighting_context().indicators;
        let actual = match scene.indicator {
            Indicator::NumLock => indicators.num_lock,
            Indicator::CapsLock => indicators.caps_lock,
            Indicator::ScrollLock => indicators.scroll_lock,
            Indicator::Compose => indicators.compose,
            Indicator::Kana => indicators.kana,
        };
        actual == scene.active
    }

    fn cell_at<Context: LightingContextProvider>(&self, context: &Context, mut wanted: usize) -> &SceneCell<E> {
        for scene in self.scenes.iter().filter(|scene| Self::scene_active(scene, context)) {
            if wanted < scene.cells.len() {
                return &scene.cells[wanted];
            }
            wanted -= scene.cells.len();
        }
        panic!("LightingSource index must be below len")
    }
}

impl<C, Context, E> LightingSource<C, Context> for IndicatorScenes<'_, E>
where
    Context: LightingContextProvider,
    E: LightingEffect<C>,
{
    fn len(&self, input: &RenderInput<'_, Context>) -> usize {
        self.scenes
            .iter()
            .filter(|scene| Self::scene_active(scene, input.context))
            .map(|scene| scene.cells.len())
            .sum()
    }

    fn slot(&self, index: usize, input: &RenderInput<'_, Context>) -> LedSlot {
        self.cell_at(input.context, index).slot
    }

    fn contribution(&mut self, index: usize, input: &RenderInput<'_, Context>) -> Contribution<C> {
        Contribution::Opaque(self.cell_at(input.context, index).effect.sample(input.now_ms))
    }
}

/// Adapter for a caller-owned dense effect buffer.
#[derive(Copy, Clone, Debug)]
pub struct DenseSource<'a, C> {
    pub pixels: &'a [C],
    pub next_change_ms: Option<u64>,
}

impl<C: Copy, Context> LightingSource<C, Context> for DenseSource<'_, C> {
    fn len(&self, _: &RenderInput<'_, Context>) -> usize {
        self.pixels.len()
    }

    fn slot(&self, index: usize, _: &RenderInput<'_, Context>) -> LedSlot {
        LedSlot::from_index(index)
    }

    fn contribution(&mut self, index: usize, _: &RenderInput<'_, Context>) -> Contribution<C> {
        Contribution::Opaque(EffectSample {
            color: self.pixels[index],
            next_change_ms: self.next_change_ms,
        })
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct OverlayUpdate<E> {
    pub slot: LedSlot,
    pub effect: E,
    pub expires_ms: Option<u64>,
}

const OVERLAY_ACTIVE: u8 = 1 << 0;
const OVERLAY_HAS_EXPIRY: u8 = 1 << 1;

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum OverlayError {
    Full,
    TooManyEntries { supplied: usize, capacity: usize },
    DuplicateSlot { slot: LedSlot },
}

/// Fixed-capacity host/transient overlay. It is an ordinary source rather
/// than a privileged side channel, so priority and occlusion rules stay
/// uniform.
pub struct TtlOverlay<E, const CAP: usize> {
    expires_ms: [u64; CAP],
    effects: [E; CAP],
    slots: [LedSlot; CAP],
    flags: [u8; CAP],
}

impl<E: Copy + Default, const CAP: usize> TtlOverlay<E, CAP> {
    pub fn new() -> Self {
        Self {
            expires_ms: [0; CAP],
            effects: [E::default(); CAP],
            slots: [LedSlot(0); CAP],
            flags: [0; CAP],
        }
    }

    pub(crate) unsafe fn init_empty_in_place(dst: *mut Self) {
        let _exhaustive = |this: &Self| {
            let Self {
                expires_ms: _,
                effects: _,
                slots: _,
                flags: _,
            } = this;
        };
        unsafe {
            core::ptr::addr_of_mut!((*dst).expires_ms).write_bytes(0, 1);
            let effects = core::ptr::addr_of_mut!((*dst).effects) as *mut E;
            for index in 0..CAP {
                effects.add(index).write(E::default());
            }
            let slots = core::ptr::addr_of_mut!((*dst).slots) as *mut LedSlot;
            for index in 0..CAP {
                slots.add(index).write(LedSlot(0));
            }
            core::ptr::addr_of_mut!((*dst).flags).write_bytes(0, 1);
        }
    }

    fn is_active(&self, index: usize) -> bool {
        self.flags[index] & OVERLAY_ACTIVE != 0
    }

    fn expires_at(&self, index: usize) -> Option<u64> {
        (self.flags[index] & OVERLAY_HAS_EXPIRY != 0).then_some(self.expires_ms[index])
    }

    fn update_at(&self, index: usize) -> OverlayUpdate<E> {
        OverlayUpdate {
            slot: self.slots[index],
            effect: self.effects[index],
            expires_ms: self.expires_at(index),
        }
    }

    fn write(&mut self, index: usize, update: OverlayUpdate<E>) {
        self.slots[index] = update.slot;
        self.effects[index] = update.effect;
        match update.expires_ms {
            Some(expires_ms) => {
                self.expires_ms[index] = expires_ms;
                self.flags[index] = OVERLAY_ACTIVE | OVERLAY_HAS_EXPIRY;
            }
            None => {
                self.expires_ms[index] = 0;
                self.flags[index] = OVERLAY_ACTIVE;
            }
        }
    }

    pub(crate) fn write_entry(&mut self, index: usize, update: OverlayUpdate<E>) {
        self.write(index, update);
    }

    pub fn set(&mut self, now_ms: u64, update: OverlayUpdate<E>) -> Result<(), OverlayError> {
        self.prune_expired(now_ms);
        if let Some(index) = (0..CAP).find(|&i| self.is_active(i) && self.slots[i] == update.slot) {
            self.write(index, update);
            return Ok(());
        }
        let Some(index) = (0..CAP).find(|&i| !self.is_active(i)) else {
            return Err(OverlayError::Full);
        };
        self.write(index, update);
        Ok(())
    }

    pub fn unset(&mut self, slot: LedSlot) -> bool {
        if let Some(index) = (0..CAP).find(|&i| self.is_active(i) && self.slots[i] == slot) {
            self.flags[index] = 0;
            true
        } else {
            false
        }
    }

    pub fn clear(&mut self) {
        self.flags.fill(0);
    }

    /// Atomically replace the overlay; validation happens before mutation.
    pub fn replace(&mut self, now_ms: u64, updates: &[OverlayUpdate<E>]) -> Result<(), OverlayError> {
        if updates.len() > CAP {
            return Err(OverlayError::TooManyEntries {
                supplied: updates.len(),
                capacity: CAP,
            });
        }
        for (index, update) in updates.iter().enumerate() {
            if updates[..index].iter().any(|previous| previous.slot == update.slot) {
                return Err(OverlayError::DuplicateSlot { slot: update.slot });
            }
        }
        self.clear();
        for (index, update) in updates.iter().copied().enumerate() {
            if !update.expires_ms.is_some_and(|expires| expires <= now_ms) {
                self.write(index, update);
            }
        }
        Ok(())
    }

    pub fn prune_expired(&mut self, now_ms: u64) {
        for index in 0..CAP {
            if self.flags[index] == (OVERLAY_ACTIVE | OVERLAY_HAS_EXPIRY) && self.expires_ms[index] <= now_ms {
                self.flags[index] = 0;
            }
        }
    }

    pub fn active_len(&self) -> usize {
        self.flags.iter().filter(|&&f| f & OVERLAY_ACTIVE != 0).count()
    }

    /// Iterate the currently stored absolute updates in stable slot order.
    ///
    /// This is intentionally a read-only state boundary rather than an
    /// encoding API. A board-level replication transport can take an atomic
    /// engine snapshot, convert absolute expiries to remaining TTLs, and
    /// choose its own bounded wire representation.
    pub fn active_updates(&self) -> impl Iterator<Item = OverlayUpdate<E>> + '_ {
        (0..CAP).filter(|&i| self.is_active(i)).map(|i| self.update_at(i))
    }

    fn active_index(&self, wanted: usize) -> usize {
        (0..CAP)
            .filter(|&i| self.is_active(i))
            .nth(wanted)
            .expect("LightingSource index must be below len")
    }
}

impl<E: Copy + Default, const CAP: usize> Default for TtlOverlay<E, CAP> {
    fn default() -> Self {
        Self::new()
    }
}

impl<C, E, Context, const CAP: usize> LightingSource<C, Context> for TtlOverlay<E, CAP>
where
    E: Copy + Default + LightingEffect<C>,
{
    fn len(&self, _: &RenderInput<'_, Context>) -> usize {
        self.active_len()
    }

    fn slot(&self, index: usize, _: &RenderInput<'_, Context>) -> LedSlot {
        self.slots[self.active_index(index)]
    }

    fn contribution(&mut self, index: usize, input: &RenderInput<'_, Context>) -> Contribution<C> {
        let index = self.active_index(index);
        let expires_ms = self.expires_at(index);
        if expires_ms.is_some_and(|expires| expires <= input.now_ms) {
            Contribution::Transparent { next_change_ms: None }
        } else {
            let mut sample = self.effects[index].sample(input.now_ms);
            sample.next_change_ms = earliest(sample.next_change_ms, expires_ms);
            Contribution::Opaque(sample)
        }
    }

    fn validate_slots(&self, frame_len: usize, _: &RenderInput<'_, Context>) -> Result<(), RenderError> {
        for index in 0..CAP {
            if self.is_active(index) && self.slots[index].index() >= frame_len {
                return Err(RenderError::SlotOutOfRange {
                    slot: self.slots[index],
                    frame_len,
                });
            }
        }
        Ok(())
    }

    fn render_into(&mut self, input: &RenderInput<'_, Context>, target: &mut FrameTarget<'_, C>)
    where
        C: Copy,
    {
        for index in 0..CAP {
            if !self.is_active(index) {
                continue;
            }
            let expires_ms = self.expires_at(index);
            let contribution = if expires_ms.is_some_and(|expires| expires <= input.now_ms) {
                Contribution::Transparent { next_change_ms: None }
            } else {
                let mut sample = self.effects[index].sample(input.now_ms);
                sample.next_change_ms = earliest(sample.next_change_ms, expires_ms);
                Contribution::Opaque(sample)
            };
            target.emit(self.slots[index], contribution);
        }
    }
}

fn earliest(left: Option<u64>, right: Option<u64>) -> Option<u64> {
    match (left, right) {
        (Some(left), Some(right)) => Some(left.min(right)),
        (Some(value), None) | (None, Some(value)) => Some(value),
        (None, None) => None,
    }
}

#[cfg(test)]
mod tests {
    use rmk_types::ble::BleState;
    use rmk_types::connection::ConnectionType;

    use super::super::compositor::RenderPolicy;
    use super::super::{BuiltinEffect, Compositor, LayerState, LightingConnection, LogicalFrame, Rgb8};
    use super::*;
    use crate::types::battery::{BatteryStatus, ChargeState};

    const RED: Rgb8 = Rgb8::new(10, 0, 0);
    const GREEN: Rgb8 = Rgb8::new(0, 10, 0);
    const BLUE: Rgb8 = Rgb8::new(0, 0, 10);

    struct NoBatteries;

    impl BatteryStatusProvider for NoBatteries {
        fn battery_status(&self, _: u8) -> BatteryStatus {
            BatteryStatus::Unavailable
        }
    }

    #[test]
    fn connection_conditions_conjoin_transport_profile_and_ble_state() {
        let mut context = LightingContext {
            connection: LightingConnection {
                active: Some(ConnectionType::Ble),
                usb_ready: true,
                profile: 3,
                ble_state: BleState::Connected,
            },
            ..LightingContext::default()
        };
        let conditions = ConditionSet {
            connection: Some(ConnectionCondition {
                transport: Some(ActiveTransport::Ble),
                profile: Some(3),
                ble_state: Some(BleState::Connected),
                bonded: None,
                usb_connected: None,
            }),
            ..ConditionSet::default()
        };

        assert!(conditions.matches(&context, &NoBatteries, None, None));
        context.connection.active = Some(ConnectionType::Usb);
        assert!(!conditions.matches(&context, &NoBatteries, None, None));

        let usb = ConditionSet {
            connection: Some(ConnectionCondition {
                transport: Some(ActiveTransport::Usb),
                profile: Some(3),
                ble_state: Some(BleState::Connected),
                bonded: None,
                usb_connected: None,
            }),
            ..ConditionSet::default()
        };
        assert!(usb.matches(&context, &NoBatteries, None, None));

        context.connection.profile = 4;
        assert!(!usb.matches(&context, &NoBatteries, None, None));
        context.connection.profile = 3;
        context.connection.ble_state = BleState::Advertising;
        assert!(!usb.matches(&context, &NoBatteries, None, None));
    }

    #[test]
    fn effects_condition_needs_a_source_that_can_answer() {
        let context = LightingContext::default();
        let on = ConditionSet {
            effects: Some(EffectsCondition { enabled: true }),
            layers: None,
            indicators: None,
            ..ConditionSet::default()
        };
        let off = ConditionSet {
            effects: Some(EffectsCondition { enabled: false }),
            layers: None,
            indicators: None,
            ..ConditionSet::default()
        };

        assert!(on.matches(&context, &NoBatteries, None, Some(true)));
        assert!(!on.matches(&context, &NoBatteries, None, Some(false)));
        assert!(off.matches(&context, &NoBatteries, None, Some(false)));
        assert!(!off.matches(&context, &NoBatteries, None, Some(true)));

        // A source with no view of the extension leaves both unsatisfiable,
        // rather than letting one of them fire wherever it cannot be judged.
        assert!(!on.matches(&context, &NoBatteries, None, None));
        assert!(!off.matches(&context, &NoBatteries, None, None));
    }

    #[test]
    fn layers_condition_needs_every_named_layer_state() {
        let context = LightingContext {
            layers: LayerState::new(2, 0, 0b0000_0101),
            ..LightingContext::default()
        };
        let both = ConditionSet {
            layers: Some(LayersCondition {
                active: 0b101,
                inactive: 0,
            }),
            ..ConditionSet::default()
        };
        let missing = ConditionSet {
            layers: Some(LayersCondition {
                active: 0b011,
                inactive: 0,
            }),
            ..ConditionSet::default()
        };
        let excluded = ConditionSet {
            layers: Some(LayersCondition {
                active: 0b100,
                inactive: 0b001,
            }),
            ..ConditionSet::default()
        };
        let excluded_absent = ConditionSet {
            layers: Some(LayersCondition {
                active: 0b100,
                inactive: 0b010,
            }),
            ..ConditionSet::default()
        };

        assert!(both.matches(&context, &NoBatteries, None, None));
        assert!(!missing.matches(&context, &NoBatteries, None, None));
        assert!(!excluded.matches(&context, &NoBatteries, None, None));
        assert!(excluded_absent.matches(&context, &NoBatteries, None, None));
    }

    #[test]
    fn indicator_condition_reads_the_host_lock_state() {
        let mut context = LightingContext::default();
        context.indicators.caps_lock = true;
        let caps_on = ConditionSet {
            indicators: Some(IndicatorCondition {
                caps_lock: Some(true),
                ..IndicatorCondition::default()
            }),
            ..ConditionSet::default()
        };
        let caps_off_num_off = ConditionSet {
            indicators: Some(IndicatorCondition {
                num_lock: Some(false),
                caps_lock: Some(false),
                scroll_lock: None,
            }),
            ..ConditionSet::default()
        };
        let num_off = ConditionSet {
            indicators: Some(IndicatorCondition {
                num_lock: Some(false),
                ..IndicatorCondition::default()
            }),
            ..ConditionSet::default()
        };

        assert!(caps_on.matches(&context, &NoBatteries, None, None));
        assert!(!caps_off_num_off.matches(&context, &NoBatteries, None, None));
        assert!(num_off.matches(&context, &NoBatteries, None, None));
        context.indicators.caps_lock = false;
        assert!(!caps_on.matches(&context, &NoBatteries, None, None));
    }

    #[test]
    fn bonded_slot_condition_reads_the_bitmap_regardless_of_active_profile() {
        let mut context = LightingContext {
            bonded_slots: 0b101,
            ..LightingContext::default()
        };
        let paired = |slot| ConditionSet {
            connection: Some(ConnectionCondition {
                bonded: Some(BondedSlotCondition { slot, bonded: true }),
                ..ConnectionCondition::default()
            }),
            ..ConditionSet::default()
        };
        let empty = |slot| ConditionSet {
            connection: Some(ConnectionCondition {
                bonded: Some(BondedSlotCondition { slot, bonded: false }),
                ..ConnectionCondition::default()
            }),
            ..ConditionSet::default()
        };

        assert!(paired(0).matches(&context, &NoBatteries, None, None));
        assert!(empty(1).matches(&context, &NoBatteries, None, None));
        assert!(paired(2).matches(&context, &NoBatteries, None, None));
        assert!(!paired(1).matches(&context, &NoBatteries, None, None));
        assert!(!empty(0).matches(&context, &NoBatteries, None, None));

        // The active profile plays no part: switching it changes nothing.
        context.connection.profile = 1;
        assert!(paired(0).matches(&context, &NoBatteries, None, None));
        assert!(empty(1).matches(&context, &NoBatteries, None, None));
    }

    #[test]
    fn usb_connected_condition_tracks_readiness_not_active_transport() {
        let mut context = LightingContext::default();
        let plugged = |wanted| ConditionSet {
            connection: Some(ConnectionCondition {
                usb_connected: Some(wanted),
                ..ConnectionCondition::default()
            }),
            ..ConditionSet::default()
        };

        assert!(plugged(false).matches(&context, &NoBatteries, None, None));
        assert!(!plugged(true).matches(&context, &NoBatteries, None, None));

        // Ready but not the active transport: still "connected".
        context.connection.usb_ready = true;
        context.connection.active = Some(ConnectionType::Ble);
        assert!(plugged(true).matches(&context, &NoBatteries, None, None));
        assert!(!plugged(false).matches(&context, &NoBatteries, None, None));
    }

    #[test]
    fn connection_condition_matches_none_active_and_empty_condition() {
        let context = LightingContext {
            connection: LightingConnection {
                active: None,
                usb_ready: false,
                profile: 2,
                ble_state: BleState::Advertising,
            },
            ..LightingContext::default()
        };
        let none_active = ConditionSet {
            connection: Some(ConnectionCondition {
                transport: Some(ActiveTransport::NoneActive),
                profile: Some(2),
                ble_state: Some(BleState::Advertising),
                bonded: None,
                usb_connected: None,
            }),
            ..ConditionSet::default()
        };
        let empty = ConditionSet {
            connection: Some(ConnectionCondition::default()),
            ..ConditionSet::default()
        };

        assert!(none_active.matches(&context, &NoBatteries, None, None));
        assert!(empty.matches(&context, &NoBatteries, None, None));
    }

    #[test]
    fn layer_source_has_sparse_active_stack_fallthrough() {
        let base = [SceneCell {
            slot: LedSlot(0),
            effect: BuiltinEffect::solid(RED),
        }];
        let held = [SceneCell {
            slot: LedSlot(1),
            effect: BuiltinEffect::solid(GREEN),
        }];
        let effective = [SceneCell {
            slot: LedSlot(0),
            effect: BuiltinEffect::solid(BLUE),
        }];
        let scenes = [
            LayerScene { layer: 0, cells: &base },
            LayerScene { layer: 2, cells: &held },
            LayerScene {
                layer: 3,
                cells: &effective,
            },
        ];
        let mut source = LayerScenes {
            scenes: &scenes,
            policy: LayerPolicy::ActiveStack,
        };
        let context = LightingContext {
            layers: LayerState::new(3, 0, 0b1101),
            indicators: Default::default(),
            powered: false,
            local_powered: false,
            connection: Default::default(),
            bonded_slots: 0,
            maintenance_unlocked: false,
            split_transport: Default::default(),
        };
        let compositor = Compositor::<Rgb8, 2>::new(Rgb8::BLACK);
        let mut frame = LogicalFrame::new(Rgb8::BLACK);
        let mut tx = compositor.begin(0, &context, RenderPolicy::default(), Rgb8::BLACK, &mut frame);
        tx.apply(10, &mut source).unwrap();
        tx.finish();
        assert_eq!(frame.as_slice(), &[BLUE, GREEN]);
    }

    #[test]
    fn ttl_overlay_expires_exactly_and_replace_is_atomic() {
        let mut overlay = TtlOverlay::<BuiltinEffect, 2>::new();
        overlay
            .set(
                0,
                OverlayUpdate {
                    slot: LedSlot(0),
                    effect: BuiltinEffect::solid(RED),
                    expires_ms: Some(10),
                },
            )
            .unwrap();
        overlay
            .set(
                0,
                OverlayUpdate {
                    slot: LedSlot(1),
                    effect: BuiltinEffect::solid(GREEN),
                    expires_ms: None,
                },
            )
            .unwrap();
        let before = overlay.active_len();
        assert_eq!(
            overlay.replace(
                0,
                &[
                    OverlayUpdate {
                        slot: LedSlot(0),
                        effect: BuiltinEffect::solid(BLUE),
                        expires_ms: None
                    },
                    OverlayUpdate {
                        slot: LedSlot(0),
                        effect: BuiltinEffect::solid(GREEN),
                        expires_ms: None
                    },
                ]
            ),
            Err(OverlayError::DuplicateSlot { slot: LedSlot(0) })
        );
        assert_eq!(overlay.active_len(), before);

        let compositor = Compositor::<Rgb8, 2>::new(Rgb8::BLACK);
        let mut frame = LogicalFrame::new(Rgb8::BLACK);
        let mut tx = compositor.begin(9, &(), RenderPolicy::default(), Rgb8::BLACK, &mut frame);
        tx.apply(0, &mut overlay).unwrap();
        assert_eq!(tx.finish().next_wake_ms, Some(10));
        let mut tx = compositor.begin(10, &(), RenderPolicy::default(), Rgb8::BLACK, &mut frame);
        tx.apply(0, &mut overlay).unwrap();
        tx.finish();
        assert_eq!(frame.as_slice(), &[Rgb8::BLACK, GREEN]);
    }

    #[test]
    fn ttl_overlay_distinguishes_zero_max_and_no_expiry() {
        let mut overlay = TtlOverlay::<BuiltinEffect, 3>::new();
        let zero = OverlayUpdate {
            slot: LedSlot(0),
            effect: BuiltinEffect::solid(RED),
            expires_ms: Some(0),
        };
        let max = OverlayUpdate {
            slot: LedSlot(1),
            effect: BuiltinEffect::solid(GREEN),
            expires_ms: Some(u64::MAX),
        };
        let forever = OverlayUpdate {
            slot: LedSlot(2),
            effect: BuiltinEffect::solid(BLUE),
            expires_ms: None,
        };
        overlay.set(0, zero).unwrap();
        overlay.set(0, max).unwrap();
        // Second set pruned `zero` (expires_ms == Some(0) <= now_ms == 0).
        assert_eq!(overlay.active_len(), 1);
        overlay.set(0, zero).unwrap();
        overlay.set(0, forever).unwrap();
        // Third set also pruned `zero`; set `zero` last to verify readback of Some(0).
        overlay.set(0, zero).unwrap();
        assert_eq!(overlay.active_updates().collect::<std::vec::Vec<_>>(), [max, forever, zero]);

        let compositor = Compositor::<Rgb8, 3>::new(Rgb8::BLACK);
        let mut frame = LogicalFrame::new(Rgb8::BLACK);
        let mut tx = compositor.begin(0, &(), RenderPolicy::default(), Rgb8::BLACK, &mut frame);
        tx.apply(0, &mut overlay).unwrap();
        assert_eq!(tx.finish().next_wake_ms, Some(u64::MAX));
        assert_eq!(frame.as_slice(), &[Rgb8::BLACK, GREEN, BLUE]);

        overlay.prune_expired(u64::MAX);
        assert_eq!(overlay.active_updates().collect::<std::vec::Vec<_>>(), [forever]);
    }

    #[test]
    fn conditional_scenes_conjoin_live_layer_and_battery_state() {
        struct Batteries;
        impl BatteryStatusProvider for Batteries {
            fn battery_status(&self, node: u8) -> BatteryStatus {
                if node == 0 {
                    BatteryStatus::Available {
                        charge_state: ChargeState::Discharging,
                        level: Some(35),
                    }
                } else {
                    BatteryStatus::Unavailable
                }
            }
        }
        let layer = Some(LayerCondition { layer: 2, active: true });
        let cells = [
            ConditionalSceneCell {
                conditions: ConditionSet {
                    layer,
                    battery: Some(BatteryCondition {
                        node: 0,
                        min_level: Some(1),
                        max_level: None,
                        charge: ChargeCondition::Any,
                    }),
                    connection: None,
                    output_mode: None,
                    effects: None,
                    layers: None,
                    indicators: None,
                    maintenance: None,
                    split_transport: None,
                },
                slot: LedSlot(0),
                effect: BuiltinEffect::solid(GREEN),
            },
            ConditionalSceneCell {
                conditions: ConditionSet {
                    layer,
                    battery: Some(BatteryCondition {
                        node: 0,
                        min_level: Some(41),
                        max_level: None,
                        charge: ChargeCondition::Any,
                    }),
                    connection: None,
                    output_mode: None,
                    effects: None,
                    layers: None,
                    indicators: None,
                    maintenance: None,
                    split_transport: None,
                },
                slot: LedSlot(1),
                effect: BuiltinEffect::solid(BLUE),
            },
            // A later, narrower match overrides the broad green contribution.
            ConditionalSceneCell {
                conditions: ConditionSet {
                    layer,
                    battery: Some(BatteryCondition {
                        node: 0,
                        min_level: Some(1),
                        max_level: Some(40),
                        charge: ChargeCondition::Discharging,
                    }),
                    connection: None,
                    output_mode: None,
                    effects: None,
                    layers: None,
                    indicators: None,
                    maintenance: None,
                    split_transport: None,
                },
                slot: LedSlot(0),
                effect: BuiltinEffect::solid(RED),
            },
        ];
        let batteries = Batteries;
        let mut source = ConditionalScenes::new(&cells, &batteries);
        let context = LightingContext {
            layers: LayerState::new(2, 0, 0b101),
            indicators: Default::default(),
            powered: false,
            local_powered: false,
            connection: Default::default(),
            bonded_slots: 0,
            maintenance_unlocked: false,
            split_transport: Default::default(),
        };
        let compositor = Compositor::<Rgb8, 2>::new(Rgb8::BLACK);
        let mut frame = LogicalFrame::new(Rgb8::BLACK);
        let mut tx = compositor.begin(0, &context, RenderPolicy::default(), Rgb8::BLACK, &mut frame);
        tx.apply(0, &mut source).unwrap();
        tx.finish();
        assert_eq!(frame.as_slice(), &[RED, Rgb8::BLACK]);
    }

    #[test]
    fn indicator_scenes_use_extended_context_provider() {
        #[derive(Default)]
        struct Extended {
            lighting: LightingContext,
            _battery_percent: u8,
        }
        impl LightingContextProvider for Extended {
            fn lighting_context(&self) -> &LightingContext {
                &self.lighting
            }

            fn with_layers(&self, layers: LayerState) -> Self {
                Self {
                    lighting: self.lighting.with_layers(layers),
                    _battery_percent: self._battery_percent,
                }
            }
        }
        let cells = [SceneCell {
            slot: LedSlot(0),
            effect: BuiltinEffect::solid(RED),
        }];
        let scenes = [IndicatorScene {
            indicator: Indicator::CapsLock,
            active: true,
            cells: &cells,
        }];
        let mut source = IndicatorScenes { scenes: &scenes };
        let mut context = Extended::default();
        context.lighting.indicators.caps_lock = true;
        let compositor = Compositor::<Rgb8, 1>::new(Rgb8::BLACK);
        let mut frame = LogicalFrame::new(Rgb8::BLACK);
        let mut tx = compositor.begin(0, &context, RenderPolicy::default(), Rgb8::BLACK, &mut frame);
        tx.apply(0, &mut source).unwrap();
        tx.finish();
        assert_eq!(frame.as_slice(), &[RED]);
    }

    #[test]
    fn maintenance_and_split_transport_conditions_match_context() {
        struct NoBatteries;
        impl BatteryStatusProvider for NoBatteries {
            fn battery_status(&self, _: u8) -> BatteryStatus {
                BatteryStatus::Unavailable
            }
        }

        let mut context = LightingContext {
            maintenance_unlocked: true,
            split_transport: super::super::SplitTransportState {
                auto: true,
                force: SplitForce::Auto,
                wired: true,
            },
            ..LightingContext::default()
        };
        let condition = ConditionSet {
            maintenance: Some(MaintenanceCondition { unlocked: true }),
            split_transport: Some(SplitTransportCondition {
                link: Some(SplitLink::Wired),
                force: Some(SplitForce::Auto),
            }),
            ..ConditionSet::default()
        };
        assert!(condition.matches(&context, &NoBatteries, None, None));

        context.maintenance_unlocked = false;
        assert!(!condition.matches(&context, &NoBatteries, None, None));
        context.maintenance_unlocked = true;
        context.split_transport.wired = false;
        assert!(!condition.matches(&context, &NoBatteries, None, None));
        context.split_transport.wired = true;
        context.split_transport.auto = false;
        assert!(!condition.matches(&context, &NoBatteries, None, None));
    }
}
