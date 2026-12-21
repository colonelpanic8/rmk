use core::cell::RefCell;
use core::fmt;
use core::mem::MaybeUninit;

use embassy_sync::blocking_mutex::Mutex as BlockingMutex;

#[allow(unused_imports)]
use super::*;
use crate::RawMutex;
use crate::lighting::Rgb8;
use crate::lighting::compositor::{
    ExtensionDescriptor, ExtensionLayerState, ExtensionParamSpec, ExtensionState, LightingSource, RenderError,
};
use crate::lighting::context::LightingContext;
use crate::lighting::source::{LayerPolicy, OutputMode, OverlayError};
use crate::lighting::topology::LedSlot;

/// The engine's one chunk-staged atomic scene replacement.
///
/// The overlay replacement stages host-side because a whole overlay batch
/// fits one mailbox command. A scene table is an order of magnitude larger,
/// so its transaction stages inside the engine via bounded chunks instead of
/// forcing kilobyte-sized command payloads through every mailbox.
///
/// The staging table is permanent engine storage that a transaction reopens
/// and commits by swapping with the live table. Building it as a value per
/// transaction put a whole table on the stack each time one began or
/// committed, and that temporary was what overflowed the stack once the
/// tables grew.
pub(super) struct SceneReplace<const CAP: usize> {
    pub(super) open: bool,
    pub(super) id: u32,
    pub(super) expected_revision: u32,
    pub(super) expected_count: u16,
    pub(super) table: SceneTable<CAP>,
    pub(super) last_activity_ms: u64,
}

impl<const CAP: usize> SceneReplace<CAP> {
    pub(super) const fn new() -> Self {
        Self {
            open: false,
            id: 0,
            expected_revision: 0,
            expected_count: 0,
            table: SceneTable::new(),
            last_activity_ms: 0,
        }
    }

    pub(super) unsafe fn init_empty_in_place(dst: *mut Self) {
        let _exhaustive = |this: &Self| {
            let Self {
                open: _,
                id: _,
                expected_revision: _,
                expected_count: _,
                table: _,
                last_activity_ms: _,
            } = this;
        };
        unsafe {
            core::ptr::addr_of_mut!((*dst).open).write(false);
            core::ptr::addr_of_mut!((*dst).id).write(0);
            core::ptr::addr_of_mut!((*dst).expected_revision).write(0);
            core::ptr::addr_of_mut!((*dst).expected_count).write(0);
            SceneTable::init_empty_in_place(core::ptr::addr_of_mut!((*dst).table));
            core::ptr::addr_of_mut!((*dst).last_activity_ms).write(0);
        }
    }
}

/// [`SceneReplace`] for the runtime conditional rules.
pub(super) struct RuntimeConditionalSceneReplace<const CAP: usize> {
    pub(super) open: bool,
    pub(super) id: u32,
    pub(super) expected_revision: u32,
    pub(super) expected_count: u16,
    pub(super) table: RuntimeConditionalSceneTable<CAP>,
    pub(super) last_activity_ms: u64,
}

impl<const CAP: usize> RuntimeConditionalSceneReplace<CAP> {
    pub(super) const fn new() -> Self {
        Self {
            open: false,
            id: 0,
            expected_revision: 0,
            expected_count: 0,
            table: RuntimeConditionalSceneTable::new(),
            last_activity_ms: 0,
        }
    }

    pub(super) unsafe fn init_empty_in_place(dst: *mut Self) {
        let _exhaustive = |this: &Self| {
            let Self {
                open: _,
                id: _,
                expected_revision: _,
                expected_count: _,
                table: _,
                last_activity_ms: _,
            } = this;
        };
        unsafe {
            core::ptr::addr_of_mut!((*dst).open).write(false);
            core::ptr::addr_of_mut!((*dst).id).write(0);
            core::ptr::addr_of_mut!((*dst).expected_revision).write(0);
            core::ptr::addr_of_mut!((*dst).expected_count).write(0);
            RuntimeConditionalSceneTable::init_empty_in_place(core::ptr::addr_of_mut!((*dst).table));
            core::ptr::addr_of_mut!((*dst).last_activity_ms).write(0);
        }
    }
}

// The chunk-carrying variants are the payload of a bounded no_std channel;
// there is no allocator to box them behind.
#[allow(clippy::large_enum_variant)]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum StandardCommand<const OVERLAY_CAP: usize, const SCENE_CAP: usize = 0, const RULE_CAP: usize = 0> {
    SetOutputEnabled(bool),
    SetOutputModeIfRevision {
        expected_revision: u32,
        mode: OutputMode,
    },
    /// Replace the wake-layer mask; see [`LightingControls::wake_layers`].
    SetWakeLayersIfRevision {
        expected_revision: u32,
        layers: u64,
    },
    SetOutputBrightness(u8),
    SetBackground(BackgroundState),
    PatchBackground(BackgroundPatch),
    SetStateIfRevision {
        expected_revision: u32,
        state: StandardMutableState,
    },
    SetOverlay(OverlayCell),
    SetOverlayIfRevision {
        expected_revision: u32,
        cell: OverlayCell,
    },
    UnsetOverlay(LedSlot),
    UnsetOverlayIfRevision {
        expected_revision: u32,
        slot: LedSlot,
    },
    ClearOverlay,
    ClearOverlayIfRevision {
        expected_revision: u32,
    },
    ReplaceOverlay(OverlayBatch<OVERLAY_CAP>),
    ReplaceOverlayIfRevision {
        expected_revision: u32,
        batch: OverlayBatch<OVERLAY_CAP>,
    },
    /// Atomically export all state needed by a renderer replica. The larger
    /// snapshot moves through the referenced slot so it does not inflate
    /// every element of the bounded command queue.
    ExportReplica(&'static StandardReplicaSlot<OVERLAY_CAP, SCENE_CAP, RULE_CAP>),
    /// Atomically install a snapshot previously placed in the referenced
    /// slot. Intended for a renderer replica, not a second authority.
    ApplyReplica(&'static StandardReplicaSlot<OVERLAY_CAP, SCENE_CAP, RULE_CAP>),
    ReadState,
    /// Descriptor and current selection of the extension source, if any.
    ReadExtension,
    SetExtensionIfRevision {
        expected_revision: u32,
        state: ExtensionState,
    },
    ReadExtensionLayers,
    SetExtensionLayersIfRevision {
        expected_revision: u32,
        state: ExtensionLayerState,
    },
    /// One page of the addressed effect's parameter specs paired with the
    /// source's live values.
    ReadExtensionParams {
        effect: u8,
        offset: u8,
    },
    SetExtensionParamIfRevision {
        expected_revision: u32,
        effect: u8,
        index: u8,
        value: u8,
    },
    /// One atomically sampled page of the transient overlay.
    ReadOverlay {
        offset: u16,
    },
    /// One page of the last frame the output presented. Paged because a whole
    /// frame is `N` RGB triples, far past any single reply's size budget.
    ReadFrame {
        offset: u16,
    },
    SetSceneCellIfRevision {
        expected_revision: u32,
        cell: SceneTableCell,
    },
    UnsetSceneCellIfRevision {
        expected_revision: u32,
        layer: u8,
        slot: LedSlot,
    },
    SetLayerPolicyIfRevision {
        expected_revision: u32,
        policy: LayerPolicy,
    },
    /// Reserve the engine's single scene-staging transaction. The expected
    /// revision is recorded here and enforced atomically at commit.
    BeginSceneReplace {
        expected_revision: u32,
        cell_count: u16,
    },
    PutSceneChunk {
        transaction_id: u32,
        offset: u16,
        cells: SceneChunk,
    },
    CommitSceneReplace {
        transaction_id: u32,
    },
    AbortSceneReplace {
        transaction_id: u32,
    },
    /// One page of the stored scene table starting at `offset`.
    ReadScenes {
        offset: u16,
    },
    /// One page of the immutable board-compiled layer scenes.
    ReadCompiledScenes {
        offset: u16,
    },
    ReadRuntimeConditionalScenes {
        offset: u16,
    },
    BeginRuntimeConditionalSceneReplace {
        expected_revision: u32,
        cell_count: u16,
    },
    PutRuntimeConditionalSceneChunk {
        transaction_id: u32,
        offset: u16,
        cells: RuntimeConditionalSceneChunk,
    },
    CommitRuntimeConditionalSceneReplace {
        transaction_id: u32,
    },
    AbortRuntimeConditionalSceneReplace {
        transaction_id: u32,
    },
}

/// Mutable standard state excluding the transient overlay contents and the
/// engine-owned optimistic-concurrency revision.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct StandardMutableState {
    /// An unchanged effective value preserves the output policy. Use the output-mode command to pin a policy.
    pub output_enabled: bool,
    pub output_brightness: u8,
    pub background: BackgroundState,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct StandardState {
    pub revision: u32,
    pub output_enabled: bool,
    pub output_mode: OutputMode,
    pub powered: bool,
    pub wake_active: bool,
    pub wake_layers: u64,
    pub output_brightness: u8,
    pub background: BackgroundState,
    pub overlay_len: usize,
    pub scene_len: usize,
    pub scene_policy: LayerPolicy,
    pub runtime_conditional_scene_len: usize,
    /// What the LEDs are currently showing. `None` until the output accepts
    /// its first frame.
    pub presented: Option<PresentedFrame>,
}

/// Provenance of one frame the output presented: the engine revision it was
/// rendered at and the lighting context it was rendered from.
///
/// Recorded at render time and promoted when the output acknowledges the
/// write, so it describes what the LEDs show rather than what the engine now
/// holds. While a released wake layer lingers this is the linger-adjusted
/// context the sources rendered from, not the snapshot the engine was handed.
/// On a split renderer replica the context is the *replicated* one, so
/// comparing it against the authority's is how a stale replica becomes
/// visible instead of merely suspected.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct PresentedFrame {
    pub revision: u32,
    pub context: LightingContext,
}

/// Frame cells carried by one [`FramePage`]. Kept equal to the wire chunk
/// size so protocol adapters forward pages without re-batching.
pub const FRAME_CHUNK_SIZE: usize = 24;

/// One page of the last presented frame's logical slots.
///
/// Slot order is the compositor's, which is meaningful only against a
/// validated topology; routing readback maps each slot to its node, output,
/// and physical index.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct FramePage {
    /// Engine revision the presented frame was rendered at. `None` before the
    /// output has presented anything, when `cells` is still the fill color.
    pub revision: Option<u32>,
    /// Slots in the engine's logical frame.
    pub total: u16,
    /// Index of `cells[0]` within that frame.
    pub start: u16,
    /// Populated entries of `cells`; the rest are padding.
    pub len: u8,
    pub cells: [Rgb8; FRAME_CHUNK_SIZE],
}

impl FramePage {
    /// The populated cells, in slot order from [`Self::start`].
    pub fn cells(&self) -> &[Rgb8] {
        &self.cells[..(self.len as usize).min(FRAME_CHUNK_SIZE)]
    }
}

/// One page of transient overlay cells with remaining TTLs.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct OverlayPage {
    pub revision: u32,
    pub total: u16,
    pub cells: OverlayBatch<OVERLAY_CHUNK_SIZE>,
}

/// One page of stored scene cells with the revision it was read under.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ScenePage {
    pub revision: u32,
    pub total: u16,
    pub cells: SceneChunk,
}

/// Extension-source readback: selectable content plus current selection.
/// `descriptor`/`state` are `None` when the engine's extension band is not
/// user-selectable (e.g. `EmptySource`).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ExtensionPage {
    pub revision: u32,
    pub descriptor: Option<ExtensionDescriptor>,
    pub state: Option<ExtensionState>,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ExtensionLayersPage {
    pub revision: u32,
    pub state: Option<ExtensionLayerState>,
}

/// Number of extension parameters carried by one [`ExtensionParamsPage`].
pub const EXTENSION_PARAM_CHUNK: usize = 8;

/// One extension parameter: its static spec plus the source's live value.
/// The value falls back to the spec's default when the source does not
/// report one.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ExtensionParamValue {
    pub spec: ExtensionParamSpec,
    pub value: u8,
}

/// One page of an extension effect's parameters. Pinned to the engine
/// revision like every other mutable readback.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ExtensionParamsPage {
    pub revision: u32,
    /// Total parameters the addressed effect advertises.
    pub total: u8,
    /// Rows starting at the request's offset; trailing entries are `None`.
    pub items: [Option<ExtensionParamValue>; EXTENSION_PARAM_CHUNK],
}

impl ExtensionParamsPage {
    /// The populated rows, in order.
    pub fn items(&self) -> impl Iterator<Item = ExtensionParamValue> + '_ {
        self.items.iter().copied().flatten()
    }
}

/// The active effect's live parameter values, carried in a replica snapshot
/// so a split renderer tracks the authority's tuning.
///
/// Only the active effect travels: it is the only one a replica renders, and
/// bounding the row at [`EXTENSION_PARAM_CHUNK`] keeps the snapshot `Copy`
/// with a fixed RAM cost. Parameters of inactive effects ride along when
/// that effect becomes active, since export always reads live values.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ExtensionReplicaParams {
    pub effect: u8,
    pub len: u8,
    pub values: [u8; EXTENSION_PARAM_CHUNK],
}

impl ExtensionReplicaParams {
    /// The populated values, in parameter order.
    pub fn values(&self) -> &[u8] {
        &self.values[..(self.len as usize).min(EXTENSION_PARAM_CHUNK)]
    }
}

/// The parameter specs an extension source advertises for `effect`.
///
/// A free function because the callers live in the engine's `LightingEngine`
/// impl, where `Context` is in scope but no inherent impl carries the
/// [`LightingSource`] bound.
pub(super) fn extension_param_specs<C, Context, S>(
    source: &S,
    effect: u8,
) -> Result<&'static [ExtensionParamSpec], StandardError>
where
    S: LightingSource<C, Context> + ?Sized,
{
    source
        .extension_descriptor()
        .and_then(|descriptor| descriptor.effect_params(effect))
        .ok_or(StandardError::ExtensionUnsupported)
}

/// Check one parameter's address and its spec's range without applying it.
///
/// Split from the apply so replica application can validate a whole batch
/// before mutating anything, the way the overlay is validated first.
pub(super) fn check_extension_param<C, Context, S>(
    source: &S,
    effect: u8,
    index: u8,
    value: u8,
) -> Result<(), StandardError>
where
    S: LightingSource<C, Context> + ?Sized,
{
    let specs = extension_param_specs::<C, Context, S>(source, effect)?;
    let spec = specs.get(index as usize).ok_or(StandardError::ExtensionUnsupported)?;
    if value < spec.min || value > spec.max {
        return Err(StandardError::ExtensionUnsupported);
    }
    Ok(())
}

/// Validate one parameter against its spec, then offer it to the source.
///
/// Shared by the host-facing set command and replica application so both
/// reject the same addresses and the same out-of-range values.
pub(super) fn apply_extension_param_checked<C, Context, S>(
    source: &mut S,
    effect: u8,
    index: u8,
    value: u8,
) -> Result<(), StandardError>
where
    S: LightingSource<C, Context> + ?Sized,
{
    check_extension_param::<C, Context, S>(source, effect, index, value)?;
    if !source.apply_extension_param(effect, index, value) {
        return Err(StandardError::ExtensionUnsupported);
    }
    Ok(())
}

/// One page of immutable board-compiled layer scenes.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct CompiledScenePage {
    pub total: u16,
    pub policy: LayerPolicy,
    pub cells: SceneChunk,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct RuntimeConditionalScenePage {
    pub revision: u32,
    pub total: u16,
    pub cells: RuntimeConditionalSceneChunk,
}

/// Protocol-independent readback for [`StandardCommand`]s. Most commands
/// answer with authoritative [`StandardState`]; scene reads and transaction
/// reservation carry their own shapes.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum StandardReply {
    State(StandardState),
    OverlayPage(OverlayPage),
    FramePage(FramePage),
    ScenesPage(ScenePage),
    CompiledScenesPage(CompiledScenePage),
    SceneTransaction { id: u32, cell_count: u16 },
    Extension(ExtensionPage),
    ExtensionLayers(ExtensionLayersPage),
    ExtensionParams(ExtensionParamsPage),
    RuntimeConditionalScenesPage(RuntimeConditionalScenePage),
    RuntimeConditionalSceneTransaction { id: u32, cell_count: u16 },
}

impl StandardReply {
    /// The state readback carried by state-shaped replies.
    pub const fn state(self) -> Option<StandardState> {
        match self {
            Self::State(state) => Some(state),
            _ => None,
        }
    }
}

/// Complete declarative state needed by a standard-engine renderer replica.
///
/// `sample_time_ms` is the authority's animation clock at snapshot time.
/// Applying the snapshot anchors the replica's local monotonic clock to that
/// value; subsequent animation frames are sampled locally without link
/// traffic. Overlay TTLs are remaining lifetimes at the same instant.
///
/// The runtime scene table travels with the snapshot: replicas must render
/// host-configured per-layer scenes exactly like the authority, and they
/// never receive the incremental scene mutation commands themselves.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct StandardReplicaState<const OVERLAY_CAP: usize, const SCENE_CAP: usize = 0, const RULE_CAP: usize = 0> {
    pub revision: u32,
    pub mutable: StandardMutableState,
    pub output_mode: OutputMode,
    pub wake_layers: u64,
    pub overlay: OverlayBatch<OVERLAY_CAP>,
    pub scenes: SceneTable<SCENE_CAP>,
    pub runtime_conditional_scenes: RuntimeConditionalSceneTable<RULE_CAP>,
    pub context: LightingContext,
    pub sample_time_ms: u64,
    /// Extension-source selection, carried so split renderer replicas track
    /// the authority's animated band. `None` when the authority has no
    /// selectable extension.
    pub extension: Option<ExtensionState>,
    /// Optional second effect rendered over `extension`.
    pub extension_layers: Option<ExtensionLayerState>,
    /// The active effect's live parameter values. `None` when the authority
    /// has no selectable extension or the active effect has no parameters.
    pub extension_params: Option<ExtensionReplicaParams>,
    /// Overlay effect parameters when it has a distinct parameter row.
    pub extension_overlay_params: Option<ExtensionReplicaParams>,
}

impl<const OVERLAY_CAP: usize, const SCENE_CAP: usize, const RULE_CAP: usize>
    StandardReplicaState<OVERLAY_CAP, SCENE_CAP, RULE_CAP>
{
    unsafe fn init_empty_in_place(dst: *mut Self) {
        let _exhaustive = |this: &Self| {
            let Self {
                revision: _,
                mutable: _,
                output_mode: _,
                wake_layers: _,
                overlay: _,
                scenes: _,
                runtime_conditional_scenes: _,
                context: _,
                sample_time_ms: _,
                extension: _,
                extension_layers: _,
                extension_params: _,
                extension_overlay_params: _,
            } = this;
        };
        unsafe {
            core::ptr::addr_of_mut!((*dst).revision).write(0);
            core::ptr::addr_of_mut!((*dst).mutable).write(StandardMutableState {
                output_enabled: true,
                output_brightness: u8::MAX,
                background: BackgroundState::default(),
            });
            core::ptr::addr_of_mut!((*dst).output_mode).write(OutputMode::AlwaysOn);
            core::ptr::addr_of_mut!((*dst).wake_layers).write(0);
            OverlayBatch::init_empty_in_place(core::ptr::addr_of_mut!((*dst).overlay));
            SceneTable::init_empty_in_place(core::ptr::addr_of_mut!((*dst).scenes));
            RuntimeConditionalSceneTable::init_empty_in_place(core::ptr::addr_of_mut!(
                (*dst).runtime_conditional_scenes
            ));
            core::ptr::addr_of_mut!((*dst).context).write(LightingContext::default());
            core::ptr::addr_of_mut!((*dst).sample_time_ms).write(0);
            core::ptr::addr_of_mut!((*dst).extension).write(None);
            core::ptr::addr_of_mut!((*dst).extension_layers).write(None);
            core::ptr::addr_of_mut!((*dst).extension_params).write(None);
            core::ptr::addr_of_mut!((*dst).extension_overlay_params).write(None);
        }
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ReplicaSlotError {
    Busy,
    Empty,
}

struct ReplicaSlotStorage<const OVERLAY_CAP: usize, const SCENE_CAP: usize, const RULE_CAP: usize> {
    occupied: bool,
    initialized: bool,
    state: MaybeUninit<StandardReplicaState<OVERLAY_CAP, SCENE_CAP, RULE_CAP>>,
}

/// One statically allocated hand-off slot for a replica snapshot.
///
/// The lighting mailbox serializes access. Keeping the large snapshot out of
/// [`StandardCommand`] prevents command-channel capacity from multiplying its
/// RAM cost on small MCUs.
pub struct StandardReplicaSlot<const OVERLAY_CAP: usize, const SCENE_CAP: usize = 0, const RULE_CAP: usize = 0> {
    // Uninitialized payload storage stays in BSS with no flash initializer.
    value: BlockingMutex<RawMutex, RefCell<ReplicaSlotStorage<OVERLAY_CAP, SCENE_CAP, RULE_CAP>>>,
}

impl<const OVERLAY_CAP: usize, const SCENE_CAP: usize, const RULE_CAP: usize>
    StandardReplicaSlot<OVERLAY_CAP, SCENE_CAP, RULE_CAP>
{
    pub const fn new() -> Self {
        Self {
            value: BlockingMutex::new(RefCell::new(ReplicaSlotStorage {
                occupied: false,
                initialized: false,
                state: MaybeUninit::uninit(),
            })),
        }
    }

    pub fn put(&self, state: StandardReplicaState<OVERLAY_CAP, SCENE_CAP, RULE_CAP>) -> Result<(), ReplicaSlotError> {
        self.value.lock(|value| {
            let storage = &mut *value.borrow_mut();
            if storage.occupied {
                return Err(ReplicaSlotError::Busy);
            }
            storage.state.write(state);
            storage.initialized = true;
            storage.occupied = true;
            Ok(())
        })
    }

    pub fn take(&self) -> Result<StandardReplicaState<OVERLAY_CAP, SCENE_CAP, RULE_CAP>, ReplicaSlotError> {
        self.value.lock(|value| {
            let storage = &mut *value.borrow_mut();
            if !storage.occupied {
                return Err(ReplicaSlotError::Empty);
            }
            storage.occupied = false;
            // Safety: `occupied == true` guarantees `storage.state` was initialized,
            // and `StandardReplicaState` is `Copy`.
            Ok(unsafe { storage.state.assume_init_read() })
        })
    }

    /// Initialize and populate the slot directly in static storage without
    /// staging a multi-KB `StandardReplicaState` on the stack. Rolls back to
    /// empty if `f` returns `Err`.
    pub(crate) fn try_put_with<E: From<ReplicaSlotError>>(
        &self,
        f: impl FnOnce(&mut StandardReplicaState<OVERLAY_CAP, SCENE_CAP, RULE_CAP>) -> Result<(), E>,
    ) -> Result<(), E> {
        self.value.lock(|value| {
            let storage = &mut *value.borrow_mut();
            if storage.occupied {
                return Err(ReplicaSlotError::Busy.into());
            }
            if !storage.initialized {
                // Safety: `storage.state` points to writable storage for `StandardReplicaState`.
                unsafe { StandardReplicaState::init_empty_in_place(storage.state.as_mut_ptr()) };
                storage.initialized = true;
            }
            // Safety: `storage.initialized` is true so `storage.state` is fully initialized.
            let state = unsafe { storage.state.assume_init_mut() };
            match f(state) {
                Ok(()) => {
                    storage.occupied = true;
                    Ok(())
                }
                Err(error) => {
                    storage.occupied = false;
                    Err(error)
                }
            }
        })
    }

    /// Borrow the stored snapshot directly from static storage and clear the
    /// slot before returning, matching [`Self::take`] semantics even on `Err`.
    pub(crate) fn try_take_with<R, E>(
        &self,
        f: impl FnOnce(&StandardReplicaState<OVERLAY_CAP, SCENE_CAP, RULE_CAP>) -> Result<R, E>,
    ) -> Result<Option<R>, E> {
        struct ClearOnDrop<'a>(&'a mut bool);
        impl Drop for ClearOnDrop<'_> {
            fn drop(&mut self) {
                *self.0 = false;
            }
        }

        self.value.lock(|value| {
            let storage = &mut *value.borrow_mut();
            if !storage.occupied {
                return Ok(None);
            }
            let _clear = ClearOnDrop(&mut storage.occupied);
            // Safety: `occupied == true` guarantees `storage.state` is initialized.
            let state = unsafe { storage.state.assume_init_ref() };
            f(state).map(Some)
        })
    }
}

impl<const OVERLAY_CAP: usize, const SCENE_CAP: usize, const RULE_CAP: usize> Default
    for StandardReplicaSlot<OVERLAY_CAP, SCENE_CAP, RULE_CAP>
{
    fn default() -> Self {
        Self::new()
    }
}

impl<const OVERLAY_CAP: usize, const SCENE_CAP: usize, const RULE_CAP: usize> fmt::Debug
    for StandardReplicaSlot<OVERLAY_CAP, SCENE_CAP, RULE_CAP>
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StandardReplicaSlot").finish_non_exhaustive()
    }
}

impl<const OVERLAY_CAP: usize, const SCENE_CAP: usize, const RULE_CAP: usize> PartialEq
    for StandardReplicaSlot<OVERLAY_CAP, SCENE_CAP, RULE_CAP>
{
    fn eq(&self, other: &Self) -> bool {
        core::ptr::eq(self, other)
    }
}

impl<const OVERLAY_CAP: usize, const SCENE_CAP: usize, const RULE_CAP: usize> Eq
    for StandardReplicaSlot<OVERLAY_CAP, SCENE_CAP, RULE_CAP>
{
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum StandardError {
    Render(RenderError),
    Overlay(OverlayError),
    DeadlineOverflow,
    ReplicaSlot(ReplicaSlotError),
    RevisionConflict {
        expected: u32,
        current: u32,
    },
    SceneFull {
        capacity: usize,
    },
    SceneSlotOutOfRange {
        slot: LedSlot,
    },
    /// Malformed scene request: bad chunk order, count overflow, or a
    /// duplicate `(layer, slot)` within one staged replacement.
    InvalidSceneRequest,
    /// The extension source declined the state (none installed, or an index
    /// out of its descriptor's range).
    ExtensionUnsupported,
    SceneTransactionBusy,
    InvalidSceneTransaction,
    SceneTransactionExpired,
    SceneTransactionIncomplete {
        expected: u16,
        received: u16,
    },
    ConditionalSceneFull {
        capacity: usize,
    },
    InvalidConditionalSceneRequest,
    ConditionalSceneTransactionBusy,
    InvalidConditionalSceneTransaction,
    ConditionalSceneTransactionExpired,
    ConditionalSceneTransactionIncomplete {
        expected: u16,
        received: u16,
    },
}

impl From<RenderError> for StandardError {
    fn from(value: RenderError) -> Self {
        Self::Render(value)
    }
}

impl From<OverlayError> for StandardError {
    fn from(value: OverlayError) -> Self {
        Self::Overlay(value)
    }
}

impl From<ReplicaSlotError> for StandardError {
    fn from(value: ReplicaSlotError) -> Self {
        Self::ReplicaSlot(value)
    }
}
