//! Type-erased Rynk lighting binding and standard-engine mailbox bridge.
//!
//! `RynkService` deliberately stays non-generic so existing USB/BLE/UART
//! orchestration does not acquire lighting-engine type parameters. A small
//! protocol mailbox erases those parameters; [`StandardRynkLightingAdapter`]
//! is the only bridge from that mailbox to the standard engine's authoritative
//! mailbox.

use core::cell::{Cell, RefCell};
use core::num::NonZeroU32;

use embassy_sync::blocking_mutex::Mutex as BlockingMutex;
use embassy_sync::channel::{Channel, TrySendError};
use embassy_sync::mutex::Mutex;
use embassy_sync::signal::Signal;
use heapless::{String, Vec};
use postcard::experimental::max_size::MaxSize;
#[cfg(feature = "lighting_legacy_conditional_scenes")]
use rmk_types::protocol::rynk::{
    LIGHTING_ADVANCED_CONDITIONAL_SCENE_CHUNK_SIZE,
    LightingAdvancedConditionalSceneCell as WireAdvancedConditionalSceneCell,
    LightingAdvancedRuntimeConditionalScenesPage, LightingRuntimeConditionalScenesPage,
};
use rmk_types::protocol::rynk::{
    LIGHTING_EXTENSION_NAME_CHUNK, LIGHTING_EXTENSION_NAME_SIZE, LIGHTING_EXTENSION_PARAM_CHUNK,
    LIGHTING_OVERLAY_CHUNK_SIZE, LIGHTING_SCENE_CHUNK_SIZE, LightingBackgroundMode, LightingBackgroundState,
    LightingCompiledScenesPage, LightingConditionalSceneCell as WireConditionalSceneCell,
    LightingControls as WireLightingControls, LightingError, LightingExtension, LightingExtensionLayers,
    LightingExtensionNameKind, LightingExtensionNamesPage, LightingExtensionParam, LightingExtensionParamsPage,
    LightingExtensionState as WireExtensionState, LightingLayerPolicy, LightingMutableState,
    LightingOutputMode as WireLightingOutputMode, LightingOutputModeIndicator as WireLightingOutputModeIndicator,
    LightingOutputModeState, LightingOverlayCell, LightingOverlayPage, LightingOverlayTransaction,
    LightingOverlayTransactionResult, LightingResult, LightingRgb8, LightingRule,
    LightingRulesPage, LightingRuntimeConditionalSceneTransaction, LightingSceneCell, LightingSceneTransaction,
    LightingScenesPage, LightingState, LightingUnitResult,
};

use crate::RawMutex;
use crate::core_traits::Runnable;
use crate::lighting::packed::PackedRules;
use crate::lighting::{
    BackgroundMode, BackgroundState, BuiltinEffect, ConditionalSceneCell, FramePage, LayerPolicy, LayerState, LedId,
    LightingControls, LightingMailbox, LightingNodeId, LightingRouting, LightingTopology, OVERLAY_CHUNK_SIZE,
    OutputMode, OverlayBatch, OverlayCell, OverlayError, Rgb8, RuntimeConditionalSceneCell,
    RuntimeConditionalSceneChunk, SceneChunk, SceneTableCell, StandardCommand, StandardError, StandardLightingEngine,
    StandardMutableState, StandardReply, StandardState,
};

const _: () = core::assert!(
    crate::lighting::SCENE_CHUNK_SIZE == LIGHTING_SCENE_CHUNK_SIZE,
    "engine scene chunk must match the wire chunk so adapters forward chunks unmodified"
);
const _: () = core::assert!(
    OVERLAY_CHUNK_SIZE == LIGHTING_OVERLAY_CHUNK_SIZE,
    "engine overlay page must match the wire chunk so adapters forward pages unmodified"
);
const _: () = core::assert!(
    crate::lighting::standard::EXTENSION_PARAM_CHUNK == LIGHTING_EXTENSION_PARAM_CHUNK,
    "engine extension-param page must match the wire chunk so adapters forward pages unmodified"
);

/// Maximum number of cells staged by one Rynk overlay replacement.
///
/// A concrete engine may advertise a smaller capacity. Keeping the protocol
/// staging bound independent of the engine's const generic avoids making the
/// host service and every transport generic.
pub const RYNK_LIGHTING_TRANSACTION_CAPACITY: usize = 64;

pub(super) const OVERLAY_TRANSACTION_TIMEOUT_MS: u64 = 5_000;

const RYNK_LIGHTING_COMMAND_CAPACITY: usize = 1;

/// How long a remote-frame fetch waits before reporting the node unavailable.
///
/// Boards may need several bounded split-packet round trips to assemble a
/// page. Keep this outer deadline long enough for that recovery while still
/// bounding a host request when the remote half is gone.
const REMOTE_FRAME_TIMEOUT_MS: u64 = 1_000;

/// One node's presented-frame page plus how stale it is.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct RemoteFrame {
    /// The page as the remote node's engine reported it. `page.start` must
    /// echo the request's offset; `page.total` is the remote frame's length,
    /// which need not match the local one.
    pub page: FramePage,
    /// Milliseconds between the remote capture and this answer.
    pub age_ms: u32,
}

/// One outstanding fetch on a [`RemoteFramePort`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct RemoteFrameRequest {
    /// Correlation token. Answer with exactly this id: an answer to a fetch
    /// that already timed out is then discarded rather than mistaken for the
    /// answer to the next one.
    pub id: u32,
    pub node: LightingNodeId,
    /// First logical frame slot wanted. Answering with fewer than
    /// [`crate::lighting::FRAME_CHUNK_SIZE`] cells is fine; answering with a
    /// different `start` is not.
    pub offset: u16,
}

struct RemoteFrameResponse {
    id: u32,
    frame: Option<RemoteFrame>,
}

/// Board-provided source for another lighting node's presented frame.
///
/// RMK owns no split transport for frames, so the port is a rendezvous: the
/// Rynk handler parks on it, a board task takes the request, performs
/// whatever round trip its link needs, and answers. It is shaped like
/// [`RynkLightingMailbox`] for the same reasons — it lives in a `static`, so
/// an ordinary embassy task holds `&'static Self` with no allocation, and no
/// generic parameter reaches [`super::RynkService`].
pub struct RemoteFramePort {
    request: Signal<RawMutex, RemoteFrameRequest>,
    response: Signal<RawMutex, RemoteFrameResponse>,
    caller: Mutex<RawMutex, ()>,
    next_id: BlockingMutex<RawMutex, Cell<u32>>,
}

impl RemoteFramePort {
    pub const fn new() -> Self {
        Self {
            request: Signal::new(),
            response: Signal::new(),
            caller: Mutex::new(()),
            next_id: BlockingMutex::new(Cell::new(0)),
        }
    }

    /// Board side: wait for the next fetch. Cancel-safe.
    pub async fn receive(&self) -> RemoteFrameRequest {
        self.request.wait().await
    }

    /// Board side: answer the fetch identified by `id`. `None` reports that
    /// the node could not answer — link down, no reply, or a malformed one —
    /// and surfaces to the host as `NodeUnavailable`. Answering late is safe;
    /// the correlation token makes the stale answer inert.
    pub fn reply(&self, id: u32, frame: Option<RemoteFrame>) {
        self.response.signal(RemoteFrameResponse { id, frame });
    }

    /// Protocol side: fetch one page, or `None` on failure or timeout.
    async fn fetch(&self, node: LightingNodeId, offset: u16) -> Option<RemoteFrame> {
        let _caller = self.caller.lock().await;
        let id = self.next_id.lock(|next| {
            let id = next.get();
            next.set(id.wrapping_add(1));
            id
        });
        self.request.signal(RemoteFrameRequest { id, node, offset });
        embassy_time::with_timeout(embassy_time::Duration::from_millis(REMOTE_FRAME_TIMEOUT_MS), async {
            loop {
                let response = self.response.wait().await;
                if response.id == id {
                    return response.frame;
                }
            }
        })
        .await
        .ok()
        .flatten()
    }
}

impl Default for RemoteFramePort {
    fn default() -> Self {
        Self::new()
    }
}

/// Canonical digests of one durable replica projection.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ReplicaDigests {
    pub schema: u8,
    pub revision: u32,
    pub settings: u32,
    pub overlay: u32,
    pub scenes: u32,
    pub conditional_scenes: u32,
}

/// Recovery state reported by the board's replication machine.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub enum ReplicationHealth {
    #[default]
    Healthy,
    Resynchronizing,
    Stale,
    Diverged,
    Halted,
}

/// Central-side state of the split lighting replication machine.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct ReplicationMachineState {
    /// Last revision a peripheral acknowledged, or `None` since boot.
    pub last_acked_revision: Option<u32>,
    /// A snapshot is in flight and unacknowledged.
    pub awaiting_ack: bool,
    /// Bumped whenever replication restarts, so a host can tell a resend
    /// apart from a retry that is stuck.
    pub generation: u8,
    pub link_up: bool,
    pub durable_dirty: bool,
    pub context_dirty: bool,
    pub health: ReplicationHealth,
    pub expected_digests: Option<ReplicaDigests>,
    pub last_attested_age_ms: Option<u32>,
    pub mismatch_count: u8,
}

/// The last renderer state a peripheral reported.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct PeripheralReplicaStatus {
    /// Central revision whose snapshot the peripheral last applied.
    pub applied_revision: Option<u32>,
    /// The peripheral engine's own revision, which also advances locally.
    pub engine_revision: u32,
    /// Layer state the peripheral is rendering from — the replicated
    /// context, so a divergence from the central's is the stale-replica
    /// symptom made visible.
    pub layers: LayerState,
    pub powered: bool,
    pub wake_active: bool,
    pub effective_output_enabled: bool,
    /// Age of this report at the time it is read.
    pub age_ms: u32,
    /// Digests recomputed from the applied durable state. `None` means the
    /// peer has not supplied attestation data.
    pub digests: Option<ReplicaDigests>,
}

/// Board-provided view of the split lighting replication handshake.
///
/// Synchronous on purpose: the board keeps this in a `static` its split
/// tasks update, and reads answer from the last thing heard rather than
/// blocking on the link. A read that blocked could not distinguish a slow
/// link from a dead one, which is the distinction being debugged.
pub trait LightingReplicationStatus {
    /// Ask the board to refresh its cached peripheral view without blocking
    /// this protocol read. Implementations should coalesce requests; a host
    /// that needs the freshest value can reread after one bounded round trip.
    fn request_refresh(&self) {}

    fn central(&self) -> ReplicationMachineState;

    /// The last status heard from `node`, or `None` if none ever arrived.
    fn peripheral(&self, node: LightingNodeId) -> Option<PeripheralReplicaStatus>;
}

/// Board-provided store for the effect program its extension effects run.
///
/// RMK carries the bytes between the host and the board and nothing more:
/// the format, validation, persistence and what runs it are the board's.
/// Synchronous, like [`LightingReplicationStatus`]: the board keeps the
/// program in a `static` and does any slow work (flash, the other half) from
/// its own tasks after a commit.
pub trait LightingProgramStore {
    /// Largest program accepted, in bytes.
    fn capacity(&self) -> u16;
    /// Length and CRC-32 of the loaded program; `(0, 0)` when none is loaded.
    fn loaded(&self) -> (u16, u32);
    /// Copy loaded bytes from `offset` into `out`, returning how many were copied.
    fn read(&self, offset: u16, out: &mut [u8]) -> usize;
    /// Stage `bytes` at `offset` of the next program; `false` past capacity.
    fn stage(&self, offset: u16, bytes: &[u8]) -> bool;
    /// Load the first `len` staged bytes if their CRC-32 is `crc`, `len` `0`
    /// unloading the program; `false` leaves the loaded program in place.
    fn commit(&self, len: u16, crc: u32) -> bool;
}

#[derive(Clone, Copy)]
pub struct RynkLightingDescriptor<'a> {
    pub topology_revision: u32,
    pub topology: LightingTopology<'a>,
    pub routing: LightingRouting<'a>,
}

/// Concrete, type-erased lighting attachment carried by [`super::RynkService`].
#[derive(Clone, Copy)]
pub struct RynkLightingController<'a> {
    pub(super) descriptor: RynkLightingDescriptor<'a>,
    pub(super) overlay_capacity: u16,
    /// Advertised runtime scene-cell capacity. `0` means the board did not
    /// wire a scene table; hosts gate on it and every scene endpoint rejects
    /// with `Unsupported`.
    pub(super) scene_capacity: u16,
    pub(super) runtime_conditional_scene_capacity: u16,
    pub(super) conditional_scenes: PackedRules<'a>,
    pub(super) controls: LightingControls,
    /// Whether the board wired a host-selectable extension source; gates the
    /// `EXTENSION_EFFECTS` capability bit and the extension endpoints.
    pub(super) extension_effects: bool,
    pub(super) extension_layering: bool,
    /// Which routing node this half renders locally.
    pub(super) local_node: LightingNodeId,
    pub(super) remote_frames: Option<&'a RemoteFramePort>,
    pub(super) replication: Option<&'a dyn LightingReplicationStatus>,
    pub(super) program: Option<&'a dyn LightingProgramStore>,
    mailbox: &'a RynkLightingMailbox,
}

impl<'a> RynkLightingController<'a> {
    pub const fn new(
        mailbox: &'a RynkLightingMailbox,
        descriptor: RynkLightingDescriptor<'a>,
        overlay_capacity: u16,
    ) -> Self {
        let staged_capacity = RYNK_LIGHTING_TRANSACTION_CAPACITY as u16;
        Self {
            descriptor,
            // The single advertised limit must be valid for both incremental
            // updates and atomic replacement.
            overlay_capacity: if overlay_capacity < staged_capacity {
                overlay_capacity
            } else {
                staged_capacity
            },
            scene_capacity: 0,
            runtime_conditional_scene_capacity: 0,
            conditional_scenes: PackedRules::EMPTY,
            controls: LightingControls {
                output_toggle_user_action: None,
                output_mode_cycle_user_action: None,
                wake_layers: 0,
                wake_linger_ms: 0,
                initial_output_mode: crate::lighting::OutputMode::AlwaysOn,
                powered_only_scope: crate::lighting::PoweredOnlyScope::Authority,
                output_mode_indicator: None,
            },
            extension_effects: false,
            extension_layering: false,
            local_node: LightingNodeId(0),
            remote_frames: None,
            replication: None,
            program: None,
            mailbox,
        }
    }

    /// Name the routing node this half renders. Frame reads for it are served
    /// from the local engine; every other known node goes through
    /// [`Self::with_remote_frames`]. Defaults to node `0`.
    pub const fn with_local_node(mut self, node: LightingNodeId) -> Self {
        self.local_node = node;
        self
    }

    /// Wire a board source for other nodes' presented frames. Without it,
    /// reading a remote node's frame answers `Unsupported`.
    pub const fn with_remote_frames(mut self, port: &'a RemoteFramePort) -> Self {
        self.remote_frames = Some(port);
        self
    }

    /// Wire the board's view of the replication handshake. Without it, the
    /// replica-status read still reports the central's own engine, and the
    /// machine and peripheral halves are absent rather than fabricated.
    pub const fn with_replication_status(mut self, status: &'a dyn LightingReplicationStatus) -> Self {
        self.replication = Some(status);
        self
    }

    /// Wire the board's effect-program store. Without it, every program
    /// endpoint answers `Unsupported`.
    pub const fn with_program_store(mut self, store: &'a dyn LightingProgramStore) -> Self {
        self.program = Some(store);
        self
    }

    /// Fetch one page of `node`'s presented frame, resolving local versus
    /// remote. `age_ms` is `0` for the local node, which has no round trip.
    pub(super) async fn frame_page(&self, node: LightingNodeId, offset: u16) -> LightingResult<(FramePage, u32)> {
        if node == self.local_node {
            return match self.request(RynkLightingCommand::ReadFrame { offset }).await? {
                RynkLightingReadback::FramePage(page) => Ok((page, 0)),
                _ => Err(LightingError::InvalidRequest),
            };
        }
        let wire_node = rmk_types::protocol::rynk::LightingNodeId(node.0);
        if !self.descriptor.routing.outputs.iter().any(|output| output.node == node) {
            return Err(LightingError::UnknownNode { node: wire_node });
        }
        let port = self.remote_frames.ok_or(LightingError::Unsupported)?;
        let remote = port
            .fetch(node, offset)
            .await
            .ok_or(LightingError::NodeUnavailable { node: wire_node })?;
        Ok((remote.page, remote.age_ms))
    }

    /// The first routing node that is not this half — the peripheral whose
    /// replica status the handshake read reports.
    pub(super) fn peripheral_node(&self) -> Option<LightingNodeId> {
        self.descriptor
            .routing
            .outputs
            .iter()
            .map(|output| output.node)
            .find(|node| *node != self.local_node)
    }

    /// Advertise the engine's host-selectable animated extension source.
    /// Boards whose extension band is not user-selectable skip this call.
    pub const fn with_extension_effects(mut self) -> Self {
        self.extension_effects = true;
        self
    }

    /// Advertise an optional second effect from the extension's same list.
    pub const fn with_extension_layering(mut self) -> Self {
        self.extension_layering = true;
        self
    }

    /// Advertise runtime scene support. Pass the engine's scene capacity;
    /// boards without a scene table simply skip this call.
    pub const fn with_scene_capacity(mut self, scene_capacity: u16) -> Self {
        self.scene_capacity = scene_capacity;
        self
    }

    /// Advertise an ordered runtime conditional table.
    pub const fn with_runtime_conditional_scene_capacity(mut self, capacity: u16) -> Self {
        self.runtime_conditional_scene_capacity = capacity;
        self
    }

    /// Advertise immutable conditional scenes compiled from board config.
    pub const fn with_conditional_scenes(mut self, scenes: PackedRules<'a>) -> Self {
        self.conditional_scenes = scenes;
        self
    }

    pub const fn with_controls(mut self, controls: LightingControls) -> Self {
        self.controls = controls;
        self
    }

    pub(super) const fn controls_to_wire(&self, wake_layers: u64) -> WireLightingControls {
        WireLightingControls {
            output_toggle_user_action: self.controls.output_toggle_user_action,
            wake_layers,
        }
    }

    pub(super) fn output_mode_to_wire(&self, state: StandardState) -> LightingOutputModeState {
        LightingOutputModeState {
            mode: output_mode_to_wire(state.output_mode),
            powered: state.powered,
            wake_active: state.wake_active,
            effective_enabled: state.output_enabled,
            powered_only_scope: match self.controls.powered_only_scope {
                crate::lighting::PoweredOnlyScope::Authority => {
                    rmk_types::protocol::rynk::LightingPoweredOnlyScope::Authority
                }
                crate::lighting::PoweredOnlyScope::Local => rmk_types::protocol::rynk::LightingPoweredOnlyScope::Local,
            },
            cycle_user_action: self.controls.output_mode_cycle_user_action,
            wake_layers: state.wake_layers,
            indicator: self.controls.output_mode_indicator.and_then(|indicator| {
                self.descriptor
                    .topology
                    .led(indicator.slot)
                    .map(|led| WireLightingOutputModeIndicator {
                        led_id: rmk_types::protocol::rynk::LightingLedId(led.id.0),
                        always_on: effect_to_wire(indicator.always_on),
                        always_off: effect_to_wire(indicator.always_off),
                        powered_only: effect_to_wire(indicator.powered_only),
                    })
            }),
        }
    }

    pub const fn descriptor(&self) -> RynkLightingDescriptor<'a> {
        self.descriptor
    }

    pub const fn overlay_capacity(&self) -> u16 {
        self.overlay_capacity
    }

    pub const fn scene_capacity(&self) -> u16 {
        self.scene_capacity
    }

    pub(super) fn conditional_scene_cell_to_wire(
        &self,
        cell: ConditionalSceneCell<BuiltinEffect>,
    ) -> Option<WireConditionalSceneCell> {
        let led = self.descriptor.topology.led(cell.slot)?;
        Some(WireConditionalSceneCell {
            conditions: condition_set_to_wire(cell.conditions),
            led_id: rmk_types::protocol::rynk::LightingLedId(led.id.0),
            effect: effect_to_wire(cell.effect),
        })
    }

    pub(super) fn request(
        &self,
        command: RynkLightingCommand,
    ) -> impl Future<Output = LightingResult<RynkLightingReadback>> {
        self.mailbox.request(command)
    }

    /// Request expecting authoritative state readback.
    pub(super) fn request_state(
        &self,
        command: RynkLightingCommand,
    ) -> impl Future<Output = LightingResult<LightingState>> {
        futures::FutureExt::map(self.mailbox.request(command), expect_state)
    }

    pub(super) fn begin_overlay(
        &self,
        expected_revision: u32,
        cell_count: u16,
        now_ms: u64,
    ) -> LightingOverlayTransactionResult {
        self.mailbox
            .begin_overlay(expected_revision, cell_count, self.overlay_capacity, now_ms)
    }

    pub(super) fn put_overlay_chunk(
        &self,
        transaction_id: u32,
        offset: u16,
        cells: &[LightingOverlayCell],
        now_ms: u64,
    ) -> LightingUnitResult {
        self.mailbox.put_overlay_chunk(transaction_id, offset, cells, now_ms)
    }

    pub(super) async fn commit_overlay(&self, transaction_id: u32, now_ms: u64) -> LightingResult<LightingState> {
        self.mailbox.commit_overlay(transaction_id, now_ms).await
    }

    pub(super) fn abort_overlay(&self, transaction_id: u32, now_ms: u64) -> LightingUnitResult {
        self.mailbox.abort_overlay(transaction_id, now_ms)
    }
}

/// Typed readback carried by the protocol mailbox. Most commands answer with
/// wire state; scene reads and transaction reservation have their own shapes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RynkLightingReadback {
    State(LightingState),
    OutputMode(StandardState),
    OverlayPage(LightingOverlayPage),
    /// The engine's page of the frame it last presented, forwarded
    /// unconverted so remote and local pages share one shape.
    FramePage(FramePage),
    SceneStatus {
        revision: u32,
        scene_len: u16,
        policy: LightingLayerPolicy,
    },
    RuntimeConditionalSceneStatus {
        revision: u32,
        cell_len: u16,
    },
    ScenesPage(LightingScenesPage),
    CompiledSceneStatus {
        scene_len: u16,
        policy: LightingLayerPolicy,
    },
    CompiledScenesPage(LightingCompiledScenesPage),
    SceneTransaction(LightingSceneTransaction),
    Extension(LightingExtension),
    ExtensionLayers(LightingExtensionLayers),
    ExtensionNamesPage(LightingExtensionNamesPage),
    ExtensionParamsPage(LightingExtensionParamsPage),
    #[cfg(feature = "lighting_legacy_conditional_scenes")]
    RuntimeConditionalScenesPage(LightingRuntimeConditionalScenesPage),
    #[cfg(feature = "lighting_legacy_conditional_scenes")]
    AdvancedRuntimeConditionalScenesPage(LightingAdvancedRuntimeConditionalScenesPage),
    RulesPage(LightingRulesPage),
    RuntimeConditionalSceneTransaction(LightingRuntimeConditionalSceneTransaction),
    Unit,
}

fn expect_state(result: LightingResult<RynkLightingReadback>) -> LightingResult<LightingState> {
    match result? {
        RynkLightingReadback::State(state) => Ok(state),
        _ => {
            debug_assert!(false, "adapter answered a state command with a non-state readback");
            Err(LightingError::InvalidRequest)
        }
    }
}

/// Fixed protocol-facing mailbox. Its adapter forwards every request to the
/// standard engine mailbox; it never owns renderer or compositor state.
pub struct RynkLightingMailbox {
    requests: Channel<RawMutex, MailboxRequest, RYNK_LIGHTING_COMMAND_CAPACITY>,
    response: Signal<RawMutex, Vec<MailboxResponse, 1>>,
    caller: Mutex<RawMutex, ()>,
    next_id: BlockingMutex<RawMutex, Cell<u32>>,
    overlay: BlockingMutex<RawMutex, RefCell<LightingTransactionState>>,
    replacement_ready: Signal<RawMutex, ()>,
    replacement_available: Signal<RawMutex, ()>,
}

pub(in crate::host::rynk) struct ActiveOverlayTransaction {
    pub(in crate::host::rynk) id: u32,
    pub(in crate::host::rynk) expected_revision: u32,
    pub(in crate::host::rynk) expected_count: u16,
    pub(in crate::host::rynk) last_activity_ms: u64,
}

#[derive(Clone, Copy)]
struct CachedCommit {
    id: u32,
    state: LightingState,
}

/// Overlay replacement transaction state and its single staging buffer, shared
/// directly with the mailbox adapter so sessions carry no overlay storage and
/// commits never copy the cell buffer across `.await`.
pub(in crate::host::rynk) struct LightingTransactionState {
    next_id: u32,
    pub(in crate::host::rynk) active: Option<ActiveOverlayTransaction>,
    in_flight_request: Option<u32>,
    cells: Vec<LightingOverlayCell, RYNK_LIGHTING_TRANSACTION_CAPACITY>,
    cached_commit: Option<CachedCommit>,
    expired_id: Option<u32>,
}

impl LightingTransactionState {
    pub(in crate::host::rynk) const fn new() -> Self {
        Self {
            next_id: 1,
            active: None,
            in_flight_request: None,
            cells: Vec::new(),
            cached_commit: None,
            expired_id: None,
        }
    }

    pub(in crate::host::rynk) fn expire(&mut self, now_ms: u64) {
        if self.active.as_ref().is_some_and(|transaction| {
            now_ms.saturating_sub(transaction.last_activity_ms) >= OVERLAY_TRANSACTION_TIMEOUT_MS
        }) {
            self.expired_id = self.active.as_ref().map(|transaction| transaction.id);
            self.active = None;
            if self.in_flight_request.is_none() {
                self.cells.clear();
            }
        }
    }

    pub(in crate::host::rynk) fn transaction_error(&self, id: u32) -> LightingError {
        if self.expired_id == Some(id) {
            LightingError::TransactionExpired
        } else {
            LightingError::InvalidTransaction
        }
    }
}

pub(in crate::host::rynk) struct MailboxRequest {
    pub(in crate::host::rynk) id: u32,
    pub(in crate::host::rynk) command: RynkLightingCommand,
}

struct MailboxResponse {
    id: u32,
    result: LightingResult<RynkLightingReadback>,
}

impl RynkLightingMailbox {
    pub const fn new() -> Self {
        Self {
            requests: Channel::new(),
            response: Signal::new(),
            caller: Mutex::new(()),
            next_id: BlockingMutex::new(Cell::new(0)),
            overlay: BlockingMutex::new(RefCell::new(LightingTransactionState::new())),
            replacement_ready: Signal::new(),
            replacement_available: Signal::new(),
        }
    }

    /// Send `command` to the adapter and wait for its reply.
    /// Not an `async fn`, and no `Channel::send` future: either would hold a
    /// duplicate copy of `RynkLightingCommand` in the state machine.
    #[allow(clippy::manual_async_fn)]
    fn request(&self, mut command: RynkLightingCommand) -> impl Future<Output = LightingResult<RynkLightingReadback>> {
        async move {
            let _caller = self.caller.lock().await;
            let id = self.allocate_id();
            loop {
                core::future::poll_fn(|cx| self.requests.poll_ready_to_send(cx)).await;
                match self.requests.try_send(MailboxRequest { id, command }) {
                    Ok(()) => break,
                    Err(TrySendError::Full(rejected)) => command = rejected.command,
                }
            }
            self.wait_for_reply(id).await
        }
    }

    fn begin_overlay(
        &self,
        expected_revision: u32,
        cell_count: u16,
        capacity: u16,
        now_ms: u64,
    ) -> LightingOverlayTransactionResult {
        let capacity = capacity.min(RYNK_LIGHTING_TRANSACTION_CAPACITY as u16);
        if cell_count > capacity {
            return Err(LightingError::OverlayFull { capacity });
        }
        self.overlay.lock(|overlay| {
            let mut overlay = overlay.borrow_mut();
            if overlay.in_flight_request.is_some() {
                return Err(LightingError::TransactionBusy);
            }
            overlay.expire(now_ms);
            if overlay.active.is_some() {
                return Err(LightingError::TransactionBusy);
            }
            let id = overlay.next_id;
            overlay.next_id = overlay.next_id.wrapping_add(1).max(1);
            overlay.expired_id = None;
            overlay.cells.clear();
            overlay.active = Some(ActiveOverlayTransaction {
                id,
                expected_revision,
                expected_count: cell_count,
                last_activity_ms: now_ms,
            });
            Ok(LightingOverlayTransaction { id, cell_count })
        })
    }

    fn put_overlay_chunk(
        &self,
        transaction_id: u32,
        offset: u16,
        cells: &[LightingOverlayCell],
        now_ms: u64,
    ) -> LightingUnitResult {
        for cell in cells {
            cell.validate()?;
        }
        self.overlay.lock(|overlay| {
            let mut overlay = overlay.borrow_mut();
            if overlay.in_flight_request.is_some() {
                return Err(LightingError::TransactionBusy);
            }
            overlay.expire(now_ms);
            let error = overlay.transaction_error(transaction_id);
            let Some(expected_count) = overlay
                .active
                .as_ref()
                .filter(|transaction| transaction.id == transaction_id)
                .map(|transaction| transaction.expected_count)
            else {
                return Err(error);
            };
            if offset as usize != overlay.cells.len() || overlay.cells.len() + cells.len() > expected_count as usize {
                return Err(LightingError::InvalidRequest);
            }
            overlay
                .cells
                .extend_from_slice(cells)
                .map_err(|_| LightingError::OverlayFull {
                    capacity: RYNK_LIGHTING_TRANSACTION_CAPACITY as u16,
                })?;
            if let Some(transaction) = overlay.active.as_mut() {
                transaction.last_activity_ms = now_ms;
            }
            Ok(())
        })
    }

    async fn commit_overlay(&self, transaction_id: u32, now_ms: u64) -> LightingResult<LightingState> {
        if let Some(early) = self.overlay.lock(|overlay| {
            let mut overlay = overlay.borrow_mut();
            if overlay.in_flight_request.is_none() {
                overlay.expire(now_ms);
            }
            if let Some(cached) = overlay.cached_commit.filter(|cached| cached.id == transaction_id) {
                return Some(Ok(cached.state));
            }
            let error = overlay.transaction_error(transaction_id);
            let Some(transaction) = overlay
                .active
                .as_ref()
                .filter(|transaction| transaction.id == transaction_id)
            else {
                return Some(Err(error));
            };
            if overlay.cells.len() != transaction.expected_count as usize {
                return Some(Err(LightingError::TransactionIncomplete {
                    expected: transaction.expected_count,
                    received: overlay.cells.len() as u16,
                }));
            }
            None
        }) {
            return early;
        }

        let _caller = self.caller.lock().await;
        while self
            .overlay
            .lock(|overlay| overlay.borrow().in_flight_request.is_some())
        {
            self.replacement_available.wait().await;
        }

        let id = self.allocate_id();
        loop {
            core::future::poll_fn(|cx| self.requests.poll_ready_to_send(cx)).await;
            let ready = self.overlay.lock(|overlay| {
                let mut overlay = overlay.borrow_mut();
                overlay.expire(now_ms);
                if let Some(cached) = overlay.cached_commit.filter(|cached| cached.id == transaction_id) {
                    return Err(Ok(cached.state));
                }
                let error = overlay.transaction_error(transaction_id);
                let Some(transaction) = overlay
                    .active
                    .as_ref()
                    .filter(|transaction| transaction.id == transaction_id)
                else {
                    return Err(Err(error));
                };
                if overlay.cells.len() != transaction.expected_count as usize {
                    return Err(Err(LightingError::TransactionIncomplete {
                        expected: transaction.expected_count,
                        received: overlay.cells.len() as u16,
                    }));
                }
                let expected_revision = transaction.expected_revision;
                // Enqueue and publish `in_flight_request` together so cancellation
                // can never leave an orphaned stage without a matching command.
                match self.requests.try_send(MailboxRequest {
                    id,
                    command: RynkLightingCommand::ReplaceOverlay { expected_revision },
                }) {
                    Ok(()) => {
                        debug_assert!(
                            overlay.in_flight_request.is_none(),
                            "replacement slot was checked before enqueue"
                        );
                        overlay.in_flight_request = Some(id);
                        Ok(true)
                    }
                    Err(_) => Ok(false),
                }
            });
            match ready {
                Ok(true) => break,
                Ok(false) => continue,
                Err(early) => return early,
            }
        }
        self.replacement_ready.signal(());
        let result = expect_state(self.wait_for_reply(id).await);
        if let Ok(state_value) = result {
            self.overlay.lock(|overlay| {
                let mut overlay = overlay.borrow_mut();
                if overlay
                    .active
                    .as_ref()
                    .is_some_and(|active| active.id == transaction_id)
                {
                    overlay.active = None;
                    if overlay.in_flight_request.is_none() {
                        overlay.cells.clear();
                    }
                    overlay.cached_commit = Some(CachedCommit {
                        id: transaction_id,
                        state: state_value,
                    });
                    overlay.expired_id = None;
                }
            });
        }
        result
    }

    fn abort_overlay(&self, transaction_id: u32, now_ms: u64) -> LightingUnitResult {
        self.overlay.lock(|overlay| {
            let mut overlay = overlay.borrow_mut();
            if overlay.in_flight_request.is_none() {
                overlay.expire(now_ms);
            }
            if overlay
                .active
                .as_ref()
                .is_some_and(|active| active.id == transaction_id)
            {
                overlay.active = None;
                if overlay.in_flight_request.is_none() {
                    overlay.cells.clear();
                }
                return Ok(());
            }
            Err(overlay.transaction_error(transaction_id))
        })
    }

    #[cfg(test)]
    async fn request_replace(
        &self,
        expected_revision: u32,
        cells: &[LightingOverlayCell],
    ) -> LightingResult<RynkLightingReadback> {
        let _caller = self.caller.lock().await;
        while self
            .overlay
            .lock(|overlay| overlay.borrow().in_flight_request.is_some())
        {
            self.replacement_available.wait().await;
        }

        let id = self.allocate_id();
        self.requests
            .send(MailboxRequest {
                id,
                command: RynkLightingCommand::ReplaceOverlay { expected_revision },
            })
            .await;
        self.overlay.lock(|overlay| {
            let mut overlay = overlay.borrow_mut();
            debug_assert!(
                overlay.in_flight_request.is_none(),
                "replacement slot was checked before enqueue"
            );
            overlay.cells.clear();
            overlay.cells.extend_from_slice(cells).expect("replacement fits capacity");
            overlay.in_flight_request = Some(id);
        });
        self.replacement_ready.signal(());
        self.wait_for_reply(id).await
    }

    fn allocate_id(&self) -> u32 {
        self.next_id.lock(|next| {
            let id = next.get();
            next.set(id.wrapping_add(1));
            id
        })
    }

    async fn wait_for_reply(&self, id: u32) -> LightingResult<RynkLightingReadback> {
        loop {
            let response = self.response.wait().await.pop().expect("mailbox reply is present");
            if response.id == id {
                return response.result;
            }
        }
    }

    pub(in crate::host::rynk) async fn receive(&self) -> MailboxRequest {
        self.requests.receive().await
    }

    pub(in crate::host::rynk) fn reply(&self, id: u32, result: LightingResult<RynkLightingReadback>) {
        self.response.signal(Vec::from_array([MailboxResponse { id, result }]));
    }

    pub(in crate::host::rynk) async fn with_replacement<R>(
        &self,
        id: u32,
        f: impl FnOnce(&[LightingOverlayCell]) -> R,
    ) -> R {
        let mut f = Some(f);
        loop {
            let result = self.overlay.lock(|overlay| {
                let mut overlay = overlay.borrow_mut();
                if overlay.in_flight_request == Some(id) {
                    let out = f.take().expect("callback runs once")(overlay.cells.as_slice());
                    overlay.in_flight_request = None;
                    if overlay.active.is_none() {
                        overlay.cells.clear();
                    }
                    Some(out)
                } else {
                    None
                }
            });
            if let Some(out) = result {
                self.replacement_available.signal(());
                return out;
            }
            self.replacement_ready.wait().await;
        }
    }
}

impl Default for RynkLightingMailbox {
    fn default() -> Self {
        Self::new()
    }
}

pub(super) enum RynkLightingCommand {
    ReadState,
    ReadOutputMode,
    SetOutputMode {
        expected_revision: u32,
        mode: WireLightingOutputMode,
    },
    SetWakeLayers {
        expected_revision: u32,
        layers: u64,
    },
    ReadOverlay {
        expected_revision: u32,
        offset: u16,
    },
    ReadFrame {
        offset: u16,
    },
    ReadSceneStatus,
    ReadScenes {
        expected_revision: u32,
        offset: u16,
    },
    ReadCompiledSceneStatus,
    ReadCompiledScenes {
        offset: u16,
    },
    ReadExtension,
    ReadExtensionNames {
        kind: LightingExtensionNameKind,
        offset: u8,
    },
    SetExtensionState {
        expected_revision: u32,
        state: WireExtensionState,
    },
    ReadExtensionLayers,
    SetExtensionLayers {
        expected_revision: u32,
        overlay: Option<u8>,
    },
    ReadExtensionParams {
        effect: u8,
        offset: u8,
    },
    SetExtensionParam {
        expected_revision: u32,
        effect: u8,
        index: u8,
        value: u8,
    },
    ReadRuntimeConditionalSceneStatus,
    #[cfg(feature = "lighting_legacy_conditional_scenes")]
    ReadRuntimeConditionalScenes {
        expected_revision: u32,
        offset: u16,
    },
    #[cfg(feature = "lighting_legacy_conditional_scenes")]
    ReadAdvancedRuntimeConditionalScenes {
        expected_revision: u32,
        offset: u16,
    },
    ReadRules {
        expected_revision: u32,
        offset: u16,
    },
    BeginRuntimeConditionalSceneReplace {
        expected_revision: u32,
        cell_count: u16,
    },
    #[cfg(feature = "lighting_legacy_conditional_scenes")]
    PutRuntimeConditionalSceneChunk {
        transaction_id: u32,
        offset: u16,
        cells: Vec<WireConditionalSceneCell, { rmk_types::protocol::rynk::LIGHTING_CONDITIONAL_SCENE_CHUNK_SIZE }>,
    },
    #[cfg(feature = "lighting_legacy_conditional_scenes")]
    PutAdvancedRuntimeConditionalSceneChunk {
        transaction_id: u32,
        offset: u16,
        cells: Vec<
            WireAdvancedConditionalSceneCell,
            { rmk_types::protocol::rynk::LIGHTING_ADVANCED_CONDITIONAL_SCENE_CHUNK_SIZE },
        >,
    },
    PutRuleChunk {
        transaction_id: u32,
        offset: u16,
        count: u8,
        rules: Vec<u8, { rmk_types::protocol::rynk::LIGHTING_RULE_PAGE_BYTES }>,
    },
    CommitRuntimeConditionalSceneReplace {
        transaction_id: u32,
    },
    AbortRuntimeConditionalSceneReplace {
        transaction_id: u32,
    },
    SetSceneCell {
        expected_revision: u32,
        cell: LightingSceneCell,
    },
    UnsetSceneCell {
        expected_revision: u32,
        layer: u8,
        led_id: rmk_types::protocol::rynk::LightingLedId,
    },
    SetLayerPolicy {
        expected_revision: u32,
        policy: LightingLayerPolicy,
    },
    BeginSceneReplace {
        expected_revision: u32,
        cell_count: u16,
    },
    PutSceneChunk {
        transaction_id: u32,
        offset: u16,
        cells: Vec<LightingSceneCell, LIGHTING_SCENE_CHUNK_SIZE>,
    },
    CommitSceneReplace {
        transaction_id: u32,
    },
    AbortSceneReplace {
        transaction_id: u32,
    },
    SetState {
        expected_revision: u32,
        state: LightingMutableState,
    },
    SetOverlay {
        expected_revision: u32,
        cell: LightingOverlayCell,
    },
    UnsetOverlay {
        expected_revision: u32,
        led_id: rmk_types::protocol::rynk::LightingLedId,
    },
    ClearOverlay {
        expected_revision: u32,
    },
    ReplaceOverlay {
        expected_revision: u32,
    },
}

/// Bridges type-erased Rynk commands into one concrete standard lighting
/// mailbox. Boards spawn this alongside `LightingProcessor`.
pub struct StandardRynkLightingAdapter<
    'a,
    const OVERLAY_CAPACITY: usize,
    const CORE_COMMAND_CAPACITY: usize,
    const SCENE_CAP: usize = 0,
    const RULE_CAP: usize = 0,
> {
    protocol: &'a RynkLightingMailbox,
    core: &'a LightingMailbox<
        StandardCommand<OVERLAY_CAPACITY, SCENE_CAP, RULE_CAP>,
        StandardReply,
        StandardError,
        CORE_COMMAND_CAPACITY,
    >,
    topology: LightingTopology<'a>,
}

impl<
    'a,
    const OVERLAY_CAPACITY: usize,
    const CORE_COMMAND_CAPACITY: usize,
    const SCENE_CAP: usize,
    const RULE_CAP: usize,
> StandardRynkLightingAdapter<'a, OVERLAY_CAPACITY, CORE_COMMAND_CAPACITY, SCENE_CAP, RULE_CAP>
{
    pub const fn new(
        protocol: &'a RynkLightingMailbox,
        core: &'a LightingMailbox<
            StandardCommand<OVERLAY_CAPACITY, SCENE_CAP, RULE_CAP>,
            StandardReply,
            StandardError,
            CORE_COMMAND_CAPACITY,
        >,
        topology: LightingTopology<'a>,
    ) -> Self {
        Self {
            protocol,
            core,
            topology,
        }
    }

    /// Process one protocol command. Exposed for board-specific executors and
    /// deterministic tests; [`Runnable`] simply repeats it forever.
    pub async fn process_next(&mut self) {
        let request = self.protocol.receive().await;
        let result = crate::poll_separately(core::pin::pin!(self.dispatch(request.id, request.command))).await;
        self.protocol.reply(request.id, result);
    }

    fn request_core(
        &self,
        command: StandardCommand<OVERLAY_CAPACITY, SCENE_CAP, RULE_CAP>,
    ) -> impl Future<Output = LightingResult<StandardReply>> {
        futures::FutureExt::map(self.core.request(command), |result| {
            result.map_err(|error| map_standard_error(error, OVERLAY_CAPACITY))
        })
    }

    fn request_core_state(
        &self,
        command: StandardCommand<OVERLAY_CAPACITY, SCENE_CAP, RULE_CAP>,
    ) -> impl Future<Output = LightingResult<StandardState>> {
        futures::FutureExt::map(self.core.request(command), |result| match result {
            Ok(StandardReply::State(state)) => Ok(state),
            Ok(_) => Err(LightingError::InvalidRequest),
            Err(error) => Err(map_standard_error(error, OVERLAY_CAPACITY)),
        })
    }

    /// Extension readback shared by discovery and name paging. `None`
    /// descriptor/state (e.g. `EmptySource`) is not selectable → `Unsupported`.
    async fn request_extension_page(&self) -> LightingResult<crate::lighting::standard::ExtensionPage> {
        match self.request_core(StandardCommand::ReadExtension).await? {
            StandardReply::Extension(page) => Ok(page),
            _ => Err(LightingError::InvalidRequest),
        }
    }

    /// Run a scene mutation, then persist the whole authoritative scene
    /// configuration. Persisting by readback keeps the engine the single
    /// source of truth instead of mirroring its insertion algorithm here.
    async fn scene_mutation(
        &self,
        command: StandardCommand<OVERLAY_CAPACITY, SCENE_CAP, RULE_CAP>,
    ) -> LightingResult<StandardState> {
        let state = self.request_core_state(command).await?;
        self.persist_scenes(&state).await;
        Ok(state)
    }

    /// Run an extension-band mutation and persist the resulting selection, so
    /// the effect a user picked is what the board comes up on after a power
    /// cycle instead of the compiled-in default.
    async fn extension_mutation(
        &self,
        command: StandardCommand<OVERLAY_CAPACITY, SCENE_CAP, RULE_CAP>,
    ) -> LightingResult<StandardState> {
        let state = self.request_core_state(command).await?;
        self.persist_extension().await;
        Ok(state)
    }

    /// Persist by readback rather than from the request, so a mutation the
    /// engine clamped or partially declined stores what actually took effect.
    #[cfg(feature = "storage")]
    async fn persist_extension(&self) {
        use crate::storage::{
            FlashOperationMessage, LightingExtensionOverlayRecord, LightingExtensionRecord, send_unchecked,
        };

        let Ok(page) = self.request_extension_page().await else {
            return;
        };
        let Some(state) = page.state else {
            return;
        };

        // Only the selected effect's parameters are persisted; `record.effect`
        // is what they belong to.
        let mut params = [0u8; LIGHTING_EXTENSION_PARAM_CHUNK];
        let mut param_len = 0u8;
        if let Ok(StandardReply::ExtensionParams(page)) = self
            .request_core(StandardCommand::ReadExtensionParams {
                effect: state.effect,
                offset: 0,
            })
            .await
        {
            for (slot, entry) in params.iter_mut().zip(page.items()) {
                *slot = entry.value;
                param_len += 1;
            }
        }

        send_unchecked(FlashOperationMessage::LightingExtensionState(LightingExtensionRecord {
            effect: state.effect,
            palette: state.palette,
            value: state.value,
            speed: state.speed,
            param_len,
            params,
        }))
        .await;

        let overlay = match self.request_core(StandardCommand::ReadExtensionLayers).await {
            Ok(StandardReply::ExtensionLayers(page)) => page.state.and_then(|state| state.overlay),
            _ => None,
        };
        let mut overlay_params = [0u8; LIGHTING_EXTENSION_PARAM_CHUNK];
        let mut overlay_param_len = 0u8;
        if let Some(effect) = overlay
            && let Ok(StandardReply::ExtensionParams(page)) = self
                .request_core(StandardCommand::ReadExtensionParams { effect, offset: 0 })
                .await
        {
            for (slot, entry) in overlay_params.iter_mut().zip(page.items()) {
                *slot = entry.value;
                overlay_param_len += 1;
            }
        }
        send_unchecked(FlashOperationMessage::LightingExtensionOverlay(
            LightingExtensionOverlayRecord {
                effect: overlay,
                param_len: overlay_param_len,
                params: overlay_params,
            },
        ))
        .await;
    }

    #[cfg(not(feature = "storage"))]
    async fn persist_extension(&self) {}

    /// Persist the records a lighting key can change: the extension selection
    /// (`RgbTog` zeroes its value) and the output mode.
    #[cfg(feature = "storage")]
    async fn persist_key_lighting(&self) {
        self.persist_extension().await;
        if let Ok(state) = self.request_core_state(StandardCommand::ReadState).await {
            crate::storage::send_unchecked(crate::storage::FlashOperationMessage::LightingOutputMode(
                output_record(&state),
            ))
            .await;
        }
    }

    #[cfg(feature = "storage")]
    async fn persist_extension_params(&self, effect: u8, index: u8) {
        let offset = index / LIGHTING_EXTENSION_PARAM_CHUNK as u8 * LIGHTING_EXTENSION_PARAM_CHUNK as u8;
        if let Ok(StandardReply::ExtensionParams(page)) = self
            .request_core(StandardCommand::ReadExtensionParams { effect, offset })
            .await
        {
            let mut record = crate::storage::LightingExtensionParamsRecord {
                effect,
                offset,
                len: 0,
                values: [0; LIGHTING_EXTENSION_PARAM_CHUNK],
            };
            for (value, entry) in record.values.iter_mut().zip(page.items()) {
                *value = entry.value;
                record.len += 1;
            }
            crate::storage::send_unchecked(crate::storage::FlashOperationMessage::LightingExtensionParams(record))
                .await;
        }
    }

    #[cfg(not(feature = "storage"))]
    async fn persist_extension_params(&self, _effect: u8, _index: u8) {}

    async fn runtime_conditional_scene_mutation(
        &self,
        command: StandardCommand<OVERLAY_CAPACITY, SCENE_CAP, RULE_CAP>,
    ) -> LightingResult<StandardState> {
        let state = self.request_core_state(command).await?;
        self.persist_runtime_conditional_scenes(&state).await;
        Ok(state)
    }

    #[cfg(feature = "storage")]
    async fn persist_scenes(&self, state: &StandardState) {
        use crate::storage::{FlashOperationMessage, send_unchecked};

        let mut total = state.scene_len.min(u16::MAX as usize) as u16;
        let mut offset: u16 = 0;
        let mut shard: u8 = 0;
        while offset < total {
            let (wire_cells, count, page_total) = {
                let Ok(StandardReply::ScenesPage(page)) =
                    self.request_core(StandardCommand::ReadScenes { offset }).await
                else {
                    return;
                };
                let cells = page.cells.as_slice();
                if cells.is_empty() {
                    break;
                }
                let mut wire_cells: Vec<LightingSceneCell, LIGHTING_SCENE_CHUNK_SIZE> = Vec::new();
                for cell in cells {
                    let Some(wire) = self.scene_cell_to_wire(*cell) else {
                        return;
                    };
                    let _ = wire_cells.push(wire);
                }
                (wire_cells, cells.len() as u16, page.total)
            };
            send_unchecked(FlashOperationMessage::LightingSceneShard {
                index: shard,
                cells: wire_cells,
            })
            .await;
            offset += count;
            shard = shard.saturating_add(1);
            total = page_total;
        }
        send_unchecked(FlashOperationMessage::LightingSceneCommit {
            len: offset,
            policy: policy_to_wire(state.scene_policy),
        })
        .await;
    }

    #[cfg(not(feature = "storage"))]
    async fn persist_scenes(&self, _state: &StandardState) {}

    #[cfg(feature = "storage")]
    async fn persist_runtime_conditional_scenes(&self, state: &StandardState) {
        use crate::storage::{FlashOperationMessage, LIGHTING_RULE_SHARD_BYTES, send_unchecked};

        let mut total = state.runtime_conditional_scene_len.min(u16::MAX as usize) as u16;
        let mut offset: u16 = 0;
        let mut shard: u8 = 0;
        let mut rules = Vec::<u8, LIGHTING_RULE_SHARD_BYTES>::new();
        while offset < total {
            let mut flush = false;
            let empty = {
                let Ok(StandardReply::RuntimeConditionalScenesPage(page)) = self
                    .request_core(StandardCommand::ReadRuntimeConditionalScenes { offset })
                    .await
                else {
                    return;
                };
                let cells = page.cells.as_slice();
                if cells.is_empty() {
                    true
                } else {
                    for cell in cells {
                        let Some(rule) = self.runtime_conditional_scene_cell_to_rule(*cell) else {
                            return;
                        };
                        let mut scratch = [0; LightingRule::POSTCARD_MAX_SIZE];
                        let Ok(encoded) = postcard::to_slice(&rule, &mut scratch) else {
                            return;
                        };
                        if rules.len() + encoded.len() > rules.capacity() {
                            if rules.is_empty() {
                                return;
                            }
                            flush = true;
                            break;
                        }
                        if rules.extend_from_slice(encoded).is_err() {
                            return;
                        }
                        offset += 1;
                    }
                    total = page.total;
                    false
                }
            };
            if empty {
                break;
            }
            if flush {
                send_unchecked(FlashOperationMessage::LightingRuleShard {
                    index: shard,
                    rules: core::mem::take(&mut rules),
                })
                .await;
                shard = shard.saturating_add(1);
            }
        }
        if !rules.is_empty() {
            send_unchecked(FlashOperationMessage::LightingRuleShard { index: shard, rules }).await;
        }
        send_unchecked(FlashOperationMessage::LightingRuntimeConditionalSceneCommit { len: offset }).await;
    }

    #[cfg(not(feature = "storage"))]
    async fn persist_runtime_conditional_scenes(&self, _state: &StandardState) {}

    async fn dispatch(&self, request_id: u32, command: RynkLightingCommand) -> LightingResult<RynkLightingReadback> {
        let core_command = match command {
            RynkLightingCommand::ReadState => StandardCommand::ReadState,
            RynkLightingCommand::ReadOutputMode => {
                let state = self.request_core_state(StandardCommand::ReadState).await?;
                return Ok(RynkLightingReadback::OutputMode(state));
            }
            RynkLightingCommand::SetOutputMode {
                expected_revision,
                mode,
            } => {
                let state = self
                    .request_core_state(StandardCommand::SetOutputModeIfRevision {
                        expected_revision,
                        mode: output_mode_from_wire(mode),
                    })
                    .await?;
                #[cfg(feature = "storage")]
                crate::storage::send_unchecked(crate::storage::FlashOperationMessage::LightingOutputMode(
                    output_record(&state),
                ))
                .await;
                return Ok(RynkLightingReadback::OutputMode(state));
            }
            RynkLightingCommand::SetWakeLayers {
                expected_revision,
                layers,
            } => {
                let state = self
                    .request_core_state(StandardCommand::SetWakeLayersIfRevision {
                        expected_revision,
                        layers,
                    })
                    .await?;
                #[cfg(feature = "storage")]
                crate::storage::send_unchecked(crate::storage::FlashOperationMessage::LightingWakeLayers(layers)).await;
                return Ok(RynkLightingReadback::OutputMode(state));
            }
            RynkLightingCommand::ReadOverlay {
                expected_revision,
                offset,
            } => {
                let page = match self.request_core(StandardCommand::ReadOverlay { offset }).await? {
                    StandardReply::OverlayPage(page) => page,
                    _ => return Err(LightingError::InvalidRequest),
                };
                if page.revision != expected_revision {
                    return Err(LightingError::StateRevisionConflict {
                        expected: expected_revision,
                        current: page.revision,
                    });
                }
                let mut items: Vec<LightingOverlayCell, LIGHTING_OVERLAY_CHUNK_SIZE> = Vec::new();
                for cell in page.cells.as_slice() {
                    items
                        .push(self.overlay_cell_to_wire(*cell).ok_or(LightingError::InvalidRequest)?)
                        .map_err(|_| LightingError::InvalidRequest)?;
                }
                return Ok(RynkLightingReadback::OverlayPage(LightingOverlayPage {
                    revision: page.revision,
                    total_count: page.total,
                    items,
                }));
            }
            RynkLightingCommand::ReadFrame { offset } => {
                // Unpinned: a frame read observes whatever is on the LEDs,
                // and rejecting a stale one would hide the very divergence
                // this endpoint exists to show.
                return match self.request_core(StandardCommand::ReadFrame { offset }).await? {
                    StandardReply::FramePage(page) => Ok(RynkLightingReadback::FramePage(page)),
                    _ => Err(LightingError::InvalidRequest),
                };
            }
            RynkLightingCommand::ReadSceneStatus => {
                let state = self.request_core_state(StandardCommand::ReadState).await?;
                return Ok(RynkLightingReadback::SceneStatus {
                    revision: state.revision,
                    scene_len: state.scene_len.min(u16::MAX as usize) as u16,
                    policy: policy_to_wire(state.scene_policy),
                });
            }
            RynkLightingCommand::ReadScenes {
                expected_revision,
                offset,
            } => {
                let page = match self.request_core(StandardCommand::ReadScenes { offset }).await? {
                    StandardReply::ScenesPage(page) => page,
                    _ => return Err(LightingError::InvalidRequest),
                };
                // The page is read atomically by the engine; pinning only has
                // to compare the revision it was served under.
                if page.revision != expected_revision {
                    return Err(LightingError::StateRevisionConflict {
                        expected: expected_revision,
                        current: page.revision,
                    });
                }
                let mut items: Vec<LightingSceneCell, LIGHTING_SCENE_CHUNK_SIZE> = Vec::new();
                for cell in page.cells.as_slice() {
                    let wire = self.scene_cell_to_wire(*cell).ok_or(LightingError::InvalidRequest)?;
                    items.push(wire).map_err(|_| LightingError::InvalidRequest)?;
                }
                return Ok(RynkLightingReadback::ScenesPage(LightingScenesPage {
                    revision: page.revision,
                    total_count: page.total,
                    items,
                }));
            }
            RynkLightingCommand::ReadCompiledSceneStatus => {
                let page = match self
                    .request_core(StandardCommand::ReadCompiledScenes { offset: 0 })
                    .await?
                {
                    StandardReply::CompiledScenesPage(page) => page,
                    _ => return Err(LightingError::InvalidRequest),
                };
                return Ok(RynkLightingReadback::CompiledSceneStatus {
                    scene_len: page.total,
                    policy: policy_to_wire(page.policy),
                });
            }
            RynkLightingCommand::ReadCompiledScenes { offset } => {
                let page = match self
                    .request_core(StandardCommand::ReadCompiledScenes { offset })
                    .await?
                {
                    StandardReply::CompiledScenesPage(page) => page,
                    _ => return Err(LightingError::InvalidRequest),
                };
                let mut items: Vec<LightingSceneCell, LIGHTING_SCENE_CHUNK_SIZE> = Vec::new();
                for cell in page.cells.as_slice() {
                    items
                        .push(self.scene_cell_to_wire(*cell).ok_or(LightingError::InvalidRequest)?)
                        .map_err(|_| LightingError::InvalidRequest)?;
                }
                return Ok(RynkLightingReadback::CompiledScenesPage(LightingCompiledScenesPage {
                    topology_revision: 0,
                    total_count: page.total,
                    items,
                }));
            }
            RynkLightingCommand::ReadExtension => {
                let page = self.request_extension_page().await?;
                let (Some(descriptor), Some(state)) = (page.descriptor, page.state) else {
                    return Err(LightingError::Unsupported);
                };
                if descriptor.effects.len() > u8::MAX as usize || descriptor.palettes.len() > u8::MAX as usize {
                    return Err(LightingError::InvalidRequest);
                }
                return Ok(RynkLightingReadback::Extension(LightingExtension {
                    revision: page.revision,
                    effect_count: descriptor.effects.len() as u8,
                    palette_count: descriptor.palettes.len() as u8,
                    state: WireExtensionState {
                        effect: state.effect,
                        palette: state.palette,
                        value: state.value,
                        speed: state.speed,
                    },
                }));
            }
            RynkLightingCommand::ReadExtensionNames { kind, offset } => {
                let page = self.request_extension_page().await?;
                let Some(descriptor) = page.descriptor else {
                    return Err(LightingError::Unsupported);
                };
                if descriptor.effects.len() > u8::MAX as usize || descriptor.palettes.len() > u8::MAX as usize {
                    return Err(LightingError::InvalidRequest);
                }
                let names = match kind {
                    LightingExtensionNameKind::Effects => descriptor.effects,
                    LightingExtensionNameKind::Palettes => descriptor.palettes,
                };
                let start = (offset as usize).min(names.len());
                let end = (start + LIGHTING_EXTENSION_NAME_CHUNK).min(names.len());
                let mut items: Vec<String<LIGHTING_EXTENSION_NAME_SIZE>, LIGHTING_EXTENSION_NAME_CHUNK> = Vec::new();
                for name in &names[start..end] {
                    items.push(super::truncated(name)).expect("page is bounded");
                }
                return Ok(RynkLightingReadback::ExtensionNamesPage(LightingExtensionNamesPage {
                    total: names.len() as u8,
                    items,
                }));
            }
            RynkLightingCommand::SetExtensionState {
                expected_revision,
                state,
            } => {
                let state = self
                    .extension_mutation(StandardCommand::SetExtensionIfRevision {
                        expected_revision,
                        state: crate::lighting::compositor::ExtensionState {
                            effect: state.effect,
                            palette: state.palette,
                            value: state.value,
                            speed: state.speed,
                        },
                    })
                    .await?;
                return Ok(RynkLightingReadback::State(state_to_wire(state)));
            }
            RynkLightingCommand::ReadExtensionLayers => {
                let page = match self.request_core(StandardCommand::ReadExtensionLayers).await? {
                    StandardReply::ExtensionLayers(page) => page,
                    _ => return Err(LightingError::InvalidRequest),
                };
                let Some(state) = page.state else {
                    return Err(LightingError::Unsupported);
                };
                return Ok(RynkLightingReadback::ExtensionLayers(LightingExtensionLayers {
                    revision: page.revision,
                    overlay: state.overlay,
                }));
            }
            RynkLightingCommand::SetExtensionLayers {
                expected_revision,
                overlay,
            } => {
                let state = self
                    .extension_mutation(StandardCommand::SetExtensionLayersIfRevision {
                        expected_revision,
                        state: crate::lighting::compositor::ExtensionLayerState { overlay },
                    })
                    .await?;
                return Ok(RynkLightingReadback::State(state_to_wire(state)));
            }
            RynkLightingCommand::ReadExtensionParams { effect, offset } => {
                let page = match self
                    .request_core(StandardCommand::ReadExtensionParams { effect, offset })
                    .await?
                {
                    StandardReply::ExtensionParams(page) => page,
                    _ => return Err(LightingError::InvalidRequest),
                };
                let mut items: Vec<LightingExtensionParam, LIGHTING_EXTENSION_PARAM_CHUNK> = Vec::new();
                for entry in page.items() {
                    items
                        .push(LightingExtensionParam {
                            name: super::truncated(entry.spec.name),
                            min: entry.spec.min,
                            max: entry.spec.max,
                            default: entry.spec.default,
                            value: entry.value,
                        })
                        .map_err(|_| LightingError::InvalidRequest)?;
                }
                return Ok(RynkLightingReadback::ExtensionParamsPage(LightingExtensionParamsPage {
                    revision: page.revision,
                    total: page.total,
                    items,
                }));
            }
            RynkLightingCommand::SetExtensionParam {
                expected_revision,
                effect,
                index,
                value,
            } => {
                let state = self
                    .request_core_state(StandardCommand::SetExtensionParamIfRevision {
                        expected_revision,
                        effect,
                        index,
                        value,
                    })
                    .await?;
                self.persist_extension_params(effect, index).await;
                return Ok(RynkLightingReadback::State(state_to_wire(state)));
            }
            RynkLightingCommand::ReadRuntimeConditionalSceneStatus => {
                let state = self.request_core_state(StandardCommand::ReadState).await?;
                return Ok(RynkLightingReadback::RuntimeConditionalSceneStatus {
                    revision: state.revision,
                    cell_len: state.runtime_conditional_scene_len.min(u16::MAX as usize) as u16,
                });
            }
            #[cfg(feature = "lighting_legacy_conditional_scenes")]
            RynkLightingCommand::ReadRuntimeConditionalScenes {
                expected_revision,
                offset,
            } => {
                let page = match self
                    .request_core(StandardCommand::ReadRuntimeConditionalScenes { offset })
                    .await?
                {
                    StandardReply::RuntimeConditionalScenesPage(page) => page,
                    _ => return Err(LightingError::InvalidRequest),
                };
                if page.revision != expected_revision {
                    return Err(LightingError::StateRevisionConflict {
                        expected: expected_revision,
                        current: page.revision,
                    });
                }
                let mut items = Vec::new();
                for cell in page.cells.as_slice() {
                    if cell.conditions.connection.is_some()
                        || cell.conditions.effects.is_some()
                        || cell.conditions.layers.is_some()
                        || cell.conditions.indicators.is_some()
                        || cell.conditions.maintenance.is_some()
                        || cell.conditions.split_transport.is_some()
                    {
                        return Err(LightingError::Unsupported);
                    }
                    items
                        .push(
                            self.runtime_conditional_scene_cell_to_wire(*cell)
                                .ok_or(LightingError::InvalidRequest)?,
                        )
                        .map_err(|_| LightingError::InvalidRequest)?;
                }
                return Ok(RynkLightingReadback::RuntimeConditionalScenesPage(
                    LightingRuntimeConditionalScenesPage {
                        revision: page.revision,
                        total_count: page.total,
                        items,
                    },
                ));
            }
            #[cfg(feature = "lighting_legacy_conditional_scenes")]
            RynkLightingCommand::ReadAdvancedRuntimeConditionalScenes {
                expected_revision,
                offset,
            } => {
                let page = match self
                    .request_core(StandardCommand::ReadRuntimeConditionalScenes { offset })
                    .await?
                {
                    StandardReply::RuntimeConditionalScenesPage(page) => page,
                    _ => return Err(LightingError::InvalidRequest),
                };
                if page.revision != expected_revision {
                    return Err(LightingError::StateRevisionConflict {
                        expected: expected_revision,
                        current: page.revision,
                    });
                }
                let mut items = Vec::new();
                for cell in page
                    .cells
                    .as_slice()
                    .iter()
                    .take(LIGHTING_ADVANCED_CONDITIONAL_SCENE_CHUNK_SIZE)
                {
                    if cell.conditions.maintenance.is_some() || cell.conditions.split_transport.is_some() {
                        return Err(LightingError::Unsupported);
                    }
                    items
                        .push(
                            self.runtime_conditional_scene_cell_to_extended_wire(*cell)
                                .ok_or(LightingError::InvalidRequest)?,
                        )
                        .map_err(|_| LightingError::InvalidRequest)?;
                }
                return Ok(RynkLightingReadback::AdvancedRuntimeConditionalScenesPage(
                    LightingAdvancedRuntimeConditionalScenesPage {
                        revision: page.revision,
                        total_count: page.total,
                        items,
                    },
                ));
            }
            RynkLightingCommand::ReadRules {
                expected_revision,
                offset,
            } => {
                let mut rules = Vec::new();
                let mut count = 0_u8;
                let mut next = offset;
                let total_count = loop {
                    let page = match self
                        .request_core(StandardCommand::ReadRuntimeConditionalScenes { offset: next })
                        .await?
                    {
                        StandardReply::RuntimeConditionalScenesPage(page) => page,
                        _ => return Err(LightingError::InvalidRequest),
                    };
                    if page.revision != expected_revision {
                        return Err(LightingError::StateRevisionConflict {
                            expected: expected_revision,
                            current: page.revision,
                        });
                    }
                    let total_count = page.total;
                    if page.cells.as_slice().is_empty() {
                        break total_count;
                    }
                    let mut full = false;
                    for cell in page.cells.as_slice() {
                        let rule = self
                            .runtime_conditional_scene_cell_to_rule(*cell)
                            .ok_or(LightingError::InvalidRequest)?;
                        let mut scratch = [0; LightingRule::POSTCARD_MAX_SIZE];
                        let encoded =
                            postcard::to_slice(&rule, &mut scratch).map_err(|_| LightingError::InvalidRequest)?;
                        if rules.len() + encoded.len() > rules.capacity() {
                            full = true;
                            break;
                        }
                        rules
                            .extend_from_slice(encoded)
                            .map_err(|_| LightingError::InvalidRequest)?;
                        count = count.checked_add(1).ok_or(LightingError::InvalidRequest)?;
                        next = next.checked_add(1).ok_or(LightingError::InvalidRequest)?;
                    }
                    if full || next >= total_count {
                        break total_count;
                    }
                };
                return Ok(RynkLightingReadback::RulesPage(LightingRulesPage {
                    revision: expected_revision,
                    total_count,
                    offset,
                    count,
                    rules,
                }));
            }
            RynkLightingCommand::BeginRuntimeConditionalSceneReplace {
                expected_revision,
                cell_count,
            } => {
                let reply = self
                    .request_core(StandardCommand::BeginRuntimeConditionalSceneReplace {
                        expected_revision,
                        cell_count,
                    })
                    .await?;
                return match reply {
                    StandardReply::RuntimeConditionalSceneTransaction { id, cell_count } => {
                        Ok(RynkLightingReadback::RuntimeConditionalSceneTransaction(
                            LightingRuntimeConditionalSceneTransaction { id, cell_count },
                        ))
                    }
                    _ => Err(LightingError::InvalidRequest),
                };
            }
            #[cfg(feature = "lighting_legacy_conditional_scenes")]
            RynkLightingCommand::PutRuntimeConditionalSceneChunk {
                transaction_id,
                offset,
                cells,
            } => {
                let mut chunk = RuntimeConditionalSceneChunk::new();
                for cell in &cells {
                    chunk
                        .push(self.runtime_conditional_scene_cell_from_wire(*cell)?)
                        .map_err(|error| map_standard_error(error, OVERLAY_CAPACITY))?;
                }
                self.request_core_state(StandardCommand::PutRuntimeConditionalSceneChunk {
                    transaction_id,
                    offset,
                    cells: chunk,
                })
                .await?;
                return Ok(RynkLightingReadback::Unit);
            }
            #[cfg(feature = "lighting_legacy_conditional_scenes")]
            RynkLightingCommand::PutAdvancedRuntimeConditionalSceneChunk {
                transaction_id,
                offset,
                cells,
            } => {
                let mut chunk = RuntimeConditionalSceneChunk::new();
                for cell in &cells {
                    chunk
                        .push(self.runtime_conditional_scene_cell_from_extended_wire(*cell)?)
                        .map_err(|error| map_standard_error(error, OVERLAY_CAPACITY))?;
                }
                self.request_core_state(StandardCommand::PutRuntimeConditionalSceneChunk {
                    transaction_id,
                    offset,
                    cells: chunk,
                })
                .await?;
                return Ok(RynkLightingReadback::Unit);
            }
            RynkLightingCommand::PutRuleChunk {
                transaction_id,
                offset,
                count,
                rules,
            } => {
                let mut remaining = rules.as_slice();
                for _ in 0..count {
                    let (rule, rest) = postcard::take_from_bytes::<LightingRule>(remaining)
                        .map_err(|_| LightingError::InvalidRequest)?;
                    Self::runtime_conditional_scene_cell_from_rule(self.topology, rule)?;
                    remaining = rest;
                }
                if !remaining.is_empty() {
                    return Err(LightingError::InvalidRequest);
                }

                let mut remaining = rules.as_slice();
                let mut received = 0_u16;
                while received < count as u16 {
                    let chunk_offset = offset.checked_add(received).ok_or(LightingError::InvalidRequest)?;
                    let mut chunk = RuntimeConditionalSceneChunk::new();
                    while chunk.as_slice().len() < rmk_types::protocol::rynk::LIGHTING_CONDITIONAL_SCENE_CHUNK_SIZE
                        && received < count as u16
                    {
                        let (rule, rest) = postcard::take_from_bytes::<LightingRule>(remaining)
                            .map_err(|_| LightingError::InvalidRequest)?;
                        chunk
                            .push(Self::runtime_conditional_scene_cell_from_rule(self.topology, rule)?)
                            .map_err(|error| map_standard_error(error, OVERLAY_CAPACITY))?;
                        remaining = rest;
                        received += 1;
                    }
                    self.request_core_state(StandardCommand::PutRuntimeConditionalSceneChunk {
                        transaction_id,
                        offset: chunk_offset,
                        cells: chunk,
                    })
                    .await?;
                }
                return Ok(RynkLightingReadback::Unit);
            }
            RynkLightingCommand::CommitRuntimeConditionalSceneReplace { transaction_id } => {
                let state = self
                    .runtime_conditional_scene_mutation(StandardCommand::CommitRuntimeConditionalSceneReplace {
                        transaction_id,
                    })
                    .await?;
                return Ok(RynkLightingReadback::State(state_to_wire(state)));
            }
            RynkLightingCommand::AbortRuntimeConditionalSceneReplace { transaction_id } => {
                self.request_core_state(StandardCommand::AbortRuntimeConditionalSceneReplace { transaction_id })
                    .await?;
                return Ok(RynkLightingReadback::Unit);
            }
            RynkLightingCommand::SetSceneCell {
                expected_revision,
                cell,
            } => {
                let cell = self.scene_cell_from_wire(cell)?;
                let state = self
                    .scene_mutation(StandardCommand::SetSceneCellIfRevision {
                        expected_revision,
                        cell,
                    })
                    .await?;
                return Ok(RynkLightingReadback::State(state_to_wire(state)));
            }
            RynkLightingCommand::UnsetSceneCell {
                expected_revision,
                layer,
                led_id,
            } => {
                let slot = self
                    .topology
                    .slot(LedId(led_id.0))
                    .ok_or(LightingError::UnknownLed { led_id })?;
                let state = self
                    .scene_mutation(StandardCommand::UnsetSceneCellIfRevision {
                        expected_revision,
                        layer,
                        slot,
                    })
                    .await?;
                return Ok(RynkLightingReadback::State(state_to_wire(state)));
            }
            RynkLightingCommand::SetLayerPolicy {
                expected_revision,
                policy,
            } => {
                let state = self
                    .scene_mutation(StandardCommand::SetLayerPolicyIfRevision {
                        expected_revision,
                        policy: policy_from_wire(policy),
                    })
                    .await?;
                return Ok(RynkLightingReadback::State(state_to_wire(state)));
            }
            RynkLightingCommand::BeginSceneReplace {
                expected_revision,
                cell_count,
            } => {
                let reply = self
                    .request_core(StandardCommand::BeginSceneReplace {
                        expected_revision,
                        cell_count,
                    })
                    .await?;
                return match reply {
                    StandardReply::SceneTransaction { id, cell_count } => {
                        Ok(RynkLightingReadback::SceneTransaction(LightingSceneTransaction {
                            id,
                            cell_count,
                        }))
                    }
                    _ => Err(LightingError::InvalidRequest),
                };
            }
            RynkLightingCommand::PutSceneChunk {
                transaction_id,
                offset,
                cells,
            } => {
                let mut chunk = SceneChunk::new();
                for cell in &cells {
                    chunk
                        .push(self.scene_cell_from_wire(*cell)?)
                        .map_err(|error| map_standard_error(error, OVERLAY_CAPACITY))?;
                }
                self.request_core_state(StandardCommand::PutSceneChunk {
                    transaction_id,
                    offset,
                    cells: chunk,
                })
                .await?;
                return Ok(RynkLightingReadback::Unit);
            }
            RynkLightingCommand::CommitSceneReplace { transaction_id } => {
                let state = self
                    .scene_mutation(StandardCommand::CommitSceneReplace { transaction_id })
                    .await?;
                return Ok(RynkLightingReadback::State(state_to_wire(state)));
            }
            RynkLightingCommand::AbortSceneReplace { transaction_id } => {
                self.request_core_state(StandardCommand::AbortSceneReplace { transaction_id })
                    .await?;
                return Ok(RynkLightingReadback::Unit);
            }
            RynkLightingCommand::SetState {
                expected_revision,
                state,
            } => StandardCommand::SetStateIfRevision {
                expected_revision,
                state: mutable_state_from_wire(state),
            },
            RynkLightingCommand::SetOverlay {
                expected_revision,
                cell,
            } => StandardCommand::SetOverlayIfRevision {
                expected_revision,
                cell: self.overlay_cell(cell)?,
            },
            RynkLightingCommand::UnsetOverlay {
                expected_revision,
                led_id,
            } => StandardCommand::UnsetOverlayIfRevision {
                expected_revision,
                slot: self
                    .topology
                    .slot(LedId(led_id.0))
                    .ok_or(LightingError::UnknownLed { led_id })?,
            },
            RynkLightingCommand::ClearOverlay { expected_revision } => {
                StandardCommand::ClearOverlayIfRevision { expected_revision }
            }
            RynkLightingCommand::ReplaceOverlay { expected_revision } => {
                let batch = self
                    .protocol
                    .with_replacement(request_id, |cells| {
                        let mut batch = OverlayBatch::new();
                        for &cell in cells {
                            let cell = self.overlay_cell(cell)?;
                            if batch.as_slice().iter().any(|existing| existing.slot == cell.slot) {
                                return Err(LightingError::InvalidRequest);
                            }
                            batch
                                .push(cell)
                                .map_err(|error| map_overlay_error(error, OVERLAY_CAPACITY))?;
                        }
                        Ok(batch)
                    })
                    .await?;
                StandardCommand::ReplaceOverlayIfRevision {
                    expected_revision,
                    batch,
                }
            }
        };

        // A host turning the lights on or off, or dimming them, outlasts a restart just as a
        // lighting key's change does.
        #[cfg(feature = "storage")]
        let persist = matches!(core_command, StandardCommand::SetStateIfRevision { .. });
        let state = self.request_core_state(core_command).await?;
        #[cfg(feature = "storage")]
        if persist {
            crate::storage::send_unchecked(crate::storage::FlashOperationMessage::LightingOutputMode(
                output_record(&state),
            ))
            .await;
        }
        Ok(RynkLightingReadback::State(state_to_wire(state)))
    }

    #[inline(never)]
    fn overlay_cell(&self, cell: LightingOverlayCell) -> LightingResult<OverlayCell> {
        cell.validate()?;
        let slot = self
            .topology
            .slot(LedId(cell.led_id.0))
            .ok_or(LightingError::UnknownLed { led_id: cell.led_id })?;
        Ok(OverlayCell {
            slot,
            effect: effect_from_wire(cell.effect),
            ttl_ms: cell.ttl_ms.and_then(NonZeroU32::new),
        })
    }

    fn overlay_cell_to_wire(&self, cell: OverlayCell) -> Option<LightingOverlayCell> {
        let led = self.topology.led(cell.slot)?;
        Some(LightingOverlayCell {
            led_id: rmk_types::protocol::rynk::LightingLedId(led.id.0),
            effect: effect_to_wire(cell.effect),
            ttl_ms: cell.ttl_ms.map(NonZeroU32::get),
        })
    }

    #[inline(never)]
    fn scene_cell_from_wire(&self, cell: LightingSceneCell) -> LightingResult<SceneTableCell> {
        cell.validate()?;
        let slot = self
            .topology
            .slot(LedId(cell.led_id.0))
            .ok_or(LightingError::UnknownLed { led_id: cell.led_id })?;
        Ok(SceneTableCell {
            layer: cell.layer,
            slot,
            effect: effect_from_wire(cell.effect),
        })
    }

    fn scene_cell_to_wire(&self, cell: SceneTableCell) -> Option<LightingSceneCell> {
        let led = self.topology.led(cell.slot)?;
        Some(LightingSceneCell {
            layer: cell.layer,
            led_id: rmk_types::protocol::rynk::LightingLedId(led.id.0),
            effect: effect_to_wire(cell.effect),
        })
    }

    #[cfg(feature = "lighting_legacy_conditional_scenes")]
    fn runtime_conditional_scene_cell_from_wire(
        &self,
        cell: WireConditionalSceneCell,
    ) -> LightingResult<RuntimeConditionalSceneCell> {
        self.runtime_conditional_scene_cell_from_extended_wire(WireAdvancedConditionalSceneCell {
            cell,
            connection: None,
            effects: None,
            layers: None,
            indicators: None,
        })
    }

    #[cfg(feature = "lighting_legacy_conditional_scenes")]
    #[inline(never)]
    fn runtime_conditional_scene_cell_from_extended_wire(
        &self,
        cell: WireAdvancedConditionalSceneCell,
    ) -> LightingResult<RuntimeConditionalSceneCell> {
        cell.validate()?;
        let slot = self
            .topology
            .slot(LedId(cell.cell.led_id.0))
            .ok_or(LightingError::UnknownLed {
                led_id: cell.cell.led_id,
            })?;
        let mut conditions = condition_set_from_wire(cell.cell.conditions);
        conditions.connection = cell.connection.map(connection_condition_from_wire);
        conditions.effects = cell.effects.map(|effects| crate::lighting::EffectsCondition {
            enabled: effects.enabled,
        });
        conditions.layers = cell.layers.map(|layers| crate::lighting::LayersCondition {
            active: layers.active,
            inactive: layers.inactive,
        });
        conditions.indicators = cell.indicators.map(|indicators| crate::lighting::IndicatorCondition {
            num_lock: indicators.num_lock,
            caps_lock: indicators.caps_lock,
            scroll_lock: indicators.scroll_lock,
        });
        Ok(RuntimeConditionalSceneCell {
            conditions,
            slot,
            effect: effect_from_wire(cell.cell.effect),
        })
    }

    #[cfg(feature = "lighting_legacy_conditional_scenes")]
    fn runtime_conditional_scene_cell_to_wire(
        &self,
        cell: RuntimeConditionalSceneCell,
    ) -> Option<WireConditionalSceneCell> {
        Some(self.runtime_conditional_scene_cell_to_extended_wire(cell)?.cell)
    }

    #[cfg(feature = "lighting_legacy_conditional_scenes")]
    #[inline(never)]
    fn runtime_conditional_scene_cell_to_extended_wire(
        &self,
        cell: RuntimeConditionalSceneCell,
    ) -> Option<WireAdvancedConditionalSceneCell> {
        let led = self.topology.led(cell.slot)?;
        Some(WireAdvancedConditionalSceneCell {
            cell: WireConditionalSceneCell {
                conditions: condition_set_to_wire(cell.conditions),
                led_id: rmk_types::protocol::rynk::LightingLedId(led.id.0),
                effect: effect_to_wire(cell.effect),
            },
            connection: cell.conditions.connection.map(connection_condition_to_wire),
            effects: cell
                .conditions
                .effects
                .map(|effects| rmk_types::protocol::rynk::LightingEffectsCondition {
                    enabled: effects.enabled,
                }),
            layers: cell
                .conditions
                .layers
                .map(|layers| rmk_types::protocol::rynk::LightingLayersCondition {
                    active: layers.active,
                    inactive: layers.inactive,
                }),
            indicators: cell.conditions.indicators.map(|indicators| {
                rmk_types::protocol::rynk::LightingIndicatorCondition {
                    num_lock: indicators.num_lock,
                    caps_lock: indicators.caps_lock,
                    scroll_lock: indicators.scroll_lock,
                }
            }),
        })
    }

    #[inline(never)]
    fn runtime_conditional_scene_cell_from_rule(
        topology: LightingTopology<'_>,
        rule: LightingRule,
    ) -> LightingResult<RuntimeConditionalSceneCell> {
        use rmk_types::protocol::rynk::*;

        rule.validate()?;
        let slot = topology
            .slot(LedId(rule.led_id.0))
            .ok_or(LightingError::UnknownLed { led_id: rule.led_id })?;
        let mut conditions = crate::lighting::ConditionSet::default();
        for predicate in &rule.predicates {
            match predicate.tag {
                LIGHTING_PREDICATE_LAYER => {
                    let value: LightingLayerCondition = decode_predicate_body(&predicate.body)?;
                    conditions.layer = Some(crate::lighting::LayerCondition {
                        layer: value.layer,
                        active: value.active,
                    });
                }
                LIGHTING_PREDICATE_BATTERY => {
                    let value: LightingBatteryCondition = decode_predicate_body(&predicate.body)?;
                    if value.min_level.is_some_and(|level| level > 100)
                        || value.max_level.is_some_and(|level| level > 100)
                        || matches!((value.min_level, value.max_level), (Some(min), Some(max)) if min > max)
                    {
                        return Err(LightingError::InvalidRequest);
                    }
                    conditions.battery = Some(crate::lighting::BatteryCondition {
                        node: value.node.0,
                        min_level: value.min_level,
                        max_level: value.max_level,
                        charge: match value.charge {
                            LightingChargeCondition::Any => crate::lighting::ChargeCondition::Any,
                            LightingChargeCondition::Charging => crate::lighting::ChargeCondition::Charging,
                            LightingChargeCondition::Discharging => crate::lighting::ChargeCondition::Discharging,
                            LightingChargeCondition::Unknown => crate::lighting::ChargeCondition::Unknown,
                        },
                    });
                }
                LIGHTING_PREDICATE_OUTPUT_MODE => {
                    let value: LightingOutputMode = decode_predicate_body(&predicate.body)?;
                    conditions.output_mode = Some(output_mode_from_wire(value));
                }
                LIGHTING_PREDICATE_CONNECTION => {
                    let value: LightingConnectionCondition = decode_predicate_body(&predicate.body)?;
                    #[cfg(feature = "_ble")]
                    if value
                        .profile
                        .is_some_and(|profile| profile as usize >= crate::NUM_BLE_PROFILES)
                        || value
                            .bonded
                            .is_some_and(|bonded| bonded.slot as usize >= crate::NUM_BLE_PROFILES)
                    {
                        return Err(LightingError::InvalidRequest);
                    }
                    conditions.connection = Some(connection_condition_from_wire(value));
                }
                LIGHTING_PREDICATE_EFFECTS => {
                    let value: LightingEffectsCondition = decode_predicate_body(&predicate.body)?;
                    conditions.effects = Some(crate::lighting::EffectsCondition { enabled: value.enabled });
                }
                LIGHTING_PREDICATE_LAYERS => {
                    let value: LightingLayersCondition = decode_predicate_body(&predicate.body)?;
                    if value.active & value.inactive != 0 {
                        return Err(LightingError::InvalidRequest);
                    }
                    conditions.layers = Some(crate::lighting::LayersCondition {
                        active: value.active,
                        inactive: value.inactive,
                    });
                }
                LIGHTING_PREDICATE_INDICATORS => {
                    let value: LightingIndicatorCondition = decode_predicate_body(&predicate.body)?;
                    conditions.indicators = Some(crate::lighting::IndicatorCondition {
                        num_lock: value.num_lock,
                        caps_lock: value.caps_lock,
                        scroll_lock: value.scroll_lock,
                    });
                }
                LIGHTING_PREDICATE_MAINTENANCE => {
                    let value: LightingMaintenanceCondition = decode_predicate_body(&predicate.body)?;
                    conditions.maintenance = Some(crate::lighting::MaintenanceCondition {
                        unlocked: value.unlocked,
                    });
                }
                LIGHTING_PREDICATE_SPLIT_TRANSPORT => {
                    let value: LightingSplitTransportCondition = decode_predicate_body(&predicate.body)?;
                    conditions.split_transport = Some(crate::lighting::SplitTransportCondition {
                        link: value.link.map(|link| match link {
                            LightingSplitLink::Wired => crate::lighting::SplitLink::Wired,
                            LightingSplitLink::Ble => crate::lighting::SplitLink::Ble,
                        }),
                        force: value.force.map(|force| match force {
                            LightingSplitForce::Auto => crate::lighting::SplitForce::Auto,
                            LightingSplitForce::Wired => crate::lighting::SplitForce::Wired,
                            LightingSplitForce::Ble => crate::lighting::SplitForce::Ble,
                        }),
                    });
                }
                tag => return Err(LightingError::UnknownPredicate { tag }),
            }
        }
        Ok(RuntimeConditionalSceneCell {
            conditions,
            slot,
            effect: effect_from_wire(rule.effect),
        })
    }

    #[inline(never)]
    fn runtime_conditional_scene_cell_to_rule(&self, cell: RuntimeConditionalSceneCell) -> Option<LightingRule> {
        use rmk_types::protocol::rynk::*;

        let led = self.topology.led(cell.slot)?;
        let mut predicates = Vec::new();
        if let Some(value) = cell.conditions.layer {
            push_predicate(
                &mut predicates,
                LIGHTING_PREDICATE_LAYER,
                &LightingLayerCondition {
                    layer: value.layer,
                    active: value.active,
                },
            )?;
        }
        if let Some(value) = cell.conditions.battery {
            push_predicate(
                &mut predicates,
                LIGHTING_PREDICATE_BATTERY,
                &LightingBatteryCondition {
                    node: LightingNodeId(value.node),
                    min_level: value.min_level,
                    max_level: value.max_level,
                    charge: match value.charge {
                        crate::lighting::ChargeCondition::Any => LightingChargeCondition::Any,
                        crate::lighting::ChargeCondition::Charging => LightingChargeCondition::Charging,
                        crate::lighting::ChargeCondition::Discharging => LightingChargeCondition::Discharging,
                        crate::lighting::ChargeCondition::Unknown => LightingChargeCondition::Unknown,
                    },
                },
            )?;
        }
        if let Some(value) = cell.conditions.output_mode {
            push_predicate(
                &mut predicates,
                LIGHTING_PREDICATE_OUTPUT_MODE,
                &match value {
                    OutputMode::AlwaysOn => LightingOutputMode::AlwaysOn,
                    OutputMode::AlwaysOff => LightingOutputMode::AlwaysOff,
                    OutputMode::PoweredOnly => LightingOutputMode::PoweredOnly,
                },
            )?;
        }
        if let Some(value) = cell.conditions.connection {
            push_predicate(
                &mut predicates,
                LIGHTING_PREDICATE_CONNECTION,
                &connection_condition_to_wire(value),
            )?;
        }
        if let Some(value) = cell.conditions.effects {
            push_predicate(
                &mut predicates,
                LIGHTING_PREDICATE_EFFECTS,
                &LightingEffectsCondition { enabled: value.enabled },
            )?;
        }
        if let Some(value) = cell.conditions.layers {
            push_predicate(
                &mut predicates,
                LIGHTING_PREDICATE_LAYERS,
                &LightingLayersCondition {
                    active: value.active,
                    inactive: value.inactive,
                },
            )?;
        }
        if let Some(value) = cell.conditions.indicators {
            push_predicate(
                &mut predicates,
                LIGHTING_PREDICATE_INDICATORS,
                &LightingIndicatorCondition {
                    num_lock: value.num_lock,
                    caps_lock: value.caps_lock,
                    scroll_lock: value.scroll_lock,
                },
            )?;
        }
        if let Some(value) = cell.conditions.maintenance {
            push_predicate(
                &mut predicates,
                LIGHTING_PREDICATE_MAINTENANCE,
                &LightingMaintenanceCondition {
                    unlocked: value.unlocked,
                },
            )?;
        }
        if let Some(value) = cell.conditions.split_transport {
            push_predicate(
                &mut predicates,
                LIGHTING_PREDICATE_SPLIT_TRANSPORT,
                &LightingSplitTransportCondition {
                    link: value.link.map(|link| match link {
                        crate::lighting::SplitLink::Wired => LightingSplitLink::Wired,
                        crate::lighting::SplitLink::Ble => LightingSplitLink::Ble,
                    }),
                    force: value.force.map(|force| match force {
                        crate::lighting::SplitForce::Auto => LightingSplitForce::Auto,
                        crate::lighting::SplitForce::Wired => LightingSplitForce::Wired,
                        crate::lighting::SplitForce::Ble => LightingSplitForce::Ble,
                    }),
                },
            )?;
        }
        Some(LightingRule {
            led_id: LightingLedId(led.id.0),
            effect: effect_to_wire(cell.effect),
            predicates,
        })
    }
}

fn decode_predicate_body<T>(body: &[u8]) -> LightingResult<T>
where
    T: serde::de::DeserializeOwned,
{
    let (value, rest) = postcard::take_from_bytes(body).map_err(|_| LightingError::InvalidRequest)?;
    if !rest.is_empty() {
        return Err(LightingError::InvalidRequest);
    }
    Ok(value)
}

#[inline(never)]
fn push_predicate<T>(
    predicates: &mut Vec<
        rmk_types::protocol::rynk::LightingPredicate,
        { rmk_types::protocol::rynk::LIGHTING_RULE_MAX_PREDICATES },
    >,
    tag: u8,
    value: &T,
) -> Option<()>
where
    T: serde::Serialize,
{
    let mut scratch = [0; rmk_types::protocol::rynk::LIGHTING_PREDICATE_BODY_MAX];
    let body = postcard::to_slice(value, &mut scratch).ok()?;
    let body = Vec::from_slice(body).ok()?;
    predicates
        .push(rmk_types::protocol::rynk::LightingPredicate { tag, body })
        .ok()
}

/// Install persisted scene configuration into a standard engine at startup,
/// before the engine begins serving commands. Cells whose stable LED id no
/// longer resolves against the current topology are skipped rather than
/// failing the boot.
pub fn install_lighting_scenes<
    Extension,
    Status,
    const N: usize,
    const OVERLAY_CAP: usize,
    const SCENE_CAP: usize,
    const RULE_CAP: usize,
>(
    engine: &mut StandardLightingEngine<'_, Extension, Status, N, OVERLAY_CAP, SCENE_CAP, RULE_CAP>,
    topology: &LightingTopology<'_>,
    cells: &[LightingSceneCell],
    policy: Option<LightingLayerPolicy>,
) {
    if let Some(policy) = policy {
        engine.install_scene_policy(policy_from_wire(policy));
    }
    for cell in cells {
        if cell.validate().is_err() {
            continue;
        }
        let Some(slot) = topology.slot(LedId(cell.led_id.0)) else {
            continue;
        };
        let _ = engine.install_scene_cell(SceneTableCell {
            layer: cell.layer,
            slot,
            effect: effect_from_wire(cell.effect),
        });
    }
}

/// Install the persisted ordered runtime conditional source at startup.
#[cfg(feature = "lighting_legacy_conditional_scenes")]
pub fn install_lighting_runtime_conditional_scenes<
    Extension,
    Status,
    const N: usize,
    const OVERLAY_CAP: usize,
    const SCENE_CAP: usize,
    const RULE_CAP: usize,
>(
    engine: &mut StandardLightingEngine<'_, Extension, Status, N, OVERLAY_CAP, SCENE_CAP, RULE_CAP>,
    topology: &LightingTopology<'_>,
    cells: &[WireAdvancedConditionalSceneCell],
) {
    for cell in cells {
        if cell.validate().is_err() {
            continue;
        }
        let Some(slot) = topology.slot(LedId(cell.cell.led_id.0)) else {
            continue;
        };
        let mut conditions = condition_set_from_wire(cell.cell.conditions);
        conditions.connection = cell.connection.map(connection_condition_from_wire);
        conditions.effects = cell.effects.map(|effects| crate::lighting::EffectsCondition {
            enabled: effects.enabled,
        });
        conditions.layers = cell.layers.map(|layers| crate::lighting::LayersCondition {
            active: layers.active,
            inactive: layers.inactive,
        });
        conditions.indicators = cell.indicators.map(|indicators| crate::lighting::IndicatorCondition {
            num_lock: indicators.num_lock,
            caps_lock: indicators.caps_lock,
            scroll_lock: indicators.scroll_lock,
        });
        let _ = engine.install_runtime_conditional_scene_cell(RuntimeConditionalSceneCell {
            conditions,
            slot,
            effect: effect_from_wire(cell.cell.effect),
        });
    }
}

/// Install one persisted self-describing rule. Invalid rules and LED ids that
/// no longer exist in the compiled topology are ignored at boot.
pub fn install_lighting_rule<
    Extension,
    Status,
    const N: usize,
    const OVERLAY_CAP: usize,
    const SCENE_CAP: usize,
    const RULE_CAP: usize,
>(
    engine: &mut StandardLightingEngine<'_, Extension, Status, N, OVERLAY_CAP, SCENE_CAP, RULE_CAP>,
    topology: LightingTopology<'_>,
    rule: LightingRule,
) {
    if let Ok(cell) = StandardRynkLightingAdapter::<1, 1, 1>::runtime_conditional_scene_cell_from_rule(topology, rule) {
        let _ = engine.install_runtime_conditional_scene_cell(cell);
    }
}

impl<const OVERLAY_CAPACITY: usize, const CORE_COMMAND_CAPACITY: usize, const SCENE_CAP: usize, const RULE_CAP: usize>
    Runnable for StandardRynkLightingAdapter<'_, OVERLAY_CAPACITY, CORE_COMMAND_CAPACITY, SCENE_CAP, RULE_CAP>
{
    #[cfg(not(feature = "storage"))]
    async fn run(&mut self) -> ! {
        loop {
            self.process_next().await;
        }
    }

    /// Key-originated lighting changes are saved once presses settle, so a
    /// run of brightness steps costs one flash write and a toggle survives a
    /// power cycle.
    #[cfg(feature = "storage")]
    async fn run(&mut self) -> ! {
        use embassy_futures::select::{Either3, select3};
        use embassy_time::{Duration, Instant, Timer};

        const KEY_LIGHTING_PERSIST_DELAY: Duration = Duration::from_secs(1);

        let mut persist_at: Option<Instant> = None;
        loop {
            let settled = async {
                match persist_at {
                    Some(at) => Timer::at(at).await,
                    None => core::future::pending().await,
                }
            };
            match select3(
                self.protocol.receive(),
                crate::lighting::wait_light_action_applied(),
                settled,
            )
            .await
            {
                Either3::First(request) => {
                    let result =
                        crate::poll_separately(core::pin::pin!(self.dispatch(request.id, request.command))).await;
                    self.protocol.reply(request.id, result);
                }
                Either3::Second(()) => persist_at = Some(Instant::now() + KEY_LIGHTING_PERSIST_DELAY),
                Either3::Third(()) => {
                    persist_at = None;
                    self.persist_key_lighting().await;
                }
            }
        }
    }
}

fn mutable_state_from_wire(state: LightingMutableState) -> StandardMutableState {
    StandardMutableState {
        output_enabled: state.output_enabled,
        output_brightness: state.output_brightness,
        background: BackgroundState {
            enabled: state.background.enabled,
            hue: state.background.hue,
            saturation: state.background.saturation,
            value: state.background.value,
            speed: state.background.speed,
            mode: match state.background.mode {
                LightingBackgroundMode::Solid => BackgroundMode::Solid,
                LightingBackgroundMode::Breathe => BackgroundMode::Breathe,
            },
        },
    }
}

pub(super) fn state_to_wire(state: StandardState) -> LightingState {
    LightingState {
        revision: state.revision,
        output_enabled: state.output_enabled,
        output_brightness: state.output_brightness,
        background: LightingBackgroundState {
            enabled: state.background.enabled,
            hue: state.background.hue,
            saturation: state.background.saturation,
            value: state.background.value,
            speed: state.background.speed,
            mode: match state.background.mode {
                BackgroundMode::Solid => LightingBackgroundMode::Solid,
                BackgroundMode::Breathe => LightingBackgroundMode::Breathe,
            },
        },
        overlay_len: state.overlay_len.min(u16::MAX as usize) as u16,
    }
}

fn effect_from_wire(effect: rmk_types::protocol::rynk::LightingEffect) -> BuiltinEffect {
    use rmk_types::protocol::rynk::LightingEffect;

    match effect {
        LightingEffect::Solid { color } => BuiltinEffect::Solid {
            color: rgb_from_wire(color),
        },
        LightingEffect::Blink {
            color,
            period_ms,
            phase_ms,
            duty,
        } => BuiltinEffect::Blink {
            color: rgb_from_wire(color),
            period_ms,
            phase_ms,
            duty,
        },
        LightingEffect::Breathe {
            color,
            period_ms,
            phase_ms,
            step_ms,
        } => BuiltinEffect::Breathe {
            color: rgb_from_wire(color),
            period_ms,
            phase_ms,
            step_ms,
        },
    }
}

const fn rgb_from_wire(color: LightingRgb8) -> Rgb8 {
    Rgb8::new(color.r, color.g, color.b)
}

const fn rgb_to_wire(color: Rgb8) -> LightingRgb8 {
    LightingRgb8 {
        r: color.r,
        g: color.g,
        b: color.b,
    }
}

fn effect_to_wire(effect: BuiltinEffect) -> rmk_types::protocol::rynk::LightingEffect {
    use rmk_types::protocol::rynk::LightingEffect;

    match effect {
        BuiltinEffect::Solid { color } => LightingEffect::Solid {
            color: rgb_to_wire(color),
        },
        BuiltinEffect::Blink {
            color,
            period_ms,
            phase_ms,
            duty,
        } => LightingEffect::Blink {
            color: rgb_to_wire(color),
            period_ms,
            phase_ms,
            duty,
        },
        BuiltinEffect::Breathe {
            color,
            period_ms,
            phase_ms,
            step_ms,
        } => LightingEffect::Breathe {
            color: rgb_to_wire(color),
            period_ms,
            phase_ms,
            step_ms,
        },
    }
}

fn condition_set_to_wire(conditions: crate::lighting::ConditionSet) -> rmk_types::protocol::rynk::LightingConditionSet {
    use rmk_types::protocol::rynk::{
        LightingBatteryCondition, LightingChargeCondition, LightingConditionSet, LightingLayerCondition,
        LightingNodeId, LightingOutputMode,
    };

    use crate::lighting::ChargeCondition;

    LightingConditionSet {
        layer: conditions.layer.map(|condition| LightingLayerCondition {
            layer: condition.layer,
            active: condition.active,
        }),
        battery: conditions.battery.map(|condition| LightingBatteryCondition {
            node: LightingNodeId(condition.node),
            min_level: condition.min_level,
            max_level: condition.max_level,
            charge: match condition.charge {
                ChargeCondition::Any => LightingChargeCondition::Any,
                ChargeCondition::Charging => LightingChargeCondition::Charging,
                ChargeCondition::Discharging => LightingChargeCondition::Discharging,
                ChargeCondition::Unknown => LightingChargeCondition::Unknown,
            },
        }),
        output_mode: conditions.output_mode.map(|mode| match mode {
            crate::lighting::OutputMode::AlwaysOn => LightingOutputMode::AlwaysOn,
            crate::lighting::OutputMode::AlwaysOff => LightingOutputMode::AlwaysOff,
            crate::lighting::OutputMode::PoweredOnly => LightingOutputMode::PoweredOnly,
        }),
    }
}

fn condition_set_from_wire(
    conditions: rmk_types::protocol::rynk::LightingConditionSet,
) -> crate::lighting::ConditionSet {
    use rmk_types::protocol::rynk::LightingChargeCondition;

    use crate::lighting::{BatteryCondition, ChargeCondition, ConditionSet, LayerCondition};

    ConditionSet {
        layer: conditions.layer.map(|condition| LayerCondition {
            layer: condition.layer,
            active: condition.active,
        }),
        battery: conditions.battery.map(|condition| BatteryCondition {
            node: condition.node.0,
            min_level: condition.min_level,
            max_level: condition.max_level,
            charge: match condition.charge {
                LightingChargeCondition::Any => ChargeCondition::Any,
                LightingChargeCondition::Charging => ChargeCondition::Charging,
                LightingChargeCondition::Discharging => ChargeCondition::Discharging,
                LightingChargeCondition::Unknown => ChargeCondition::Unknown,
            },
        }),
        connection: None,
        effects: None,
        layers: None,
        indicators: None,
        maintenance: None,
        split_transport: None,
        output_mode: conditions.output_mode.map(|mode| match mode {
            rmk_types::protocol::rynk::LightingOutputMode::AlwaysOn => crate::lighting::OutputMode::AlwaysOn,
            rmk_types::protocol::rynk::LightingOutputMode::AlwaysOff => crate::lighting::OutputMode::AlwaysOff,
            rmk_types::protocol::rynk::LightingOutputMode::PoweredOnly => crate::lighting::OutputMode::PoweredOnly,
        }),
    }
}

fn connection_condition_to_wire(
    condition: crate::lighting::ConnectionCondition,
) -> rmk_types::protocol::rynk::LightingConnectionCondition {
    use rmk_types::protocol::rynk::{
        LightingActiveTransport, LightingBondedSlotCondition, LightingConnectionCondition,
    };

    LightingConnectionCondition {
        transport: condition.transport.map(|transport| match transport {
            crate::lighting::ActiveTransport::Usb => LightingActiveTransport::Usb,
            crate::lighting::ActiveTransport::Ble => LightingActiveTransport::Ble,
            crate::lighting::ActiveTransport::NoneActive => LightingActiveTransport::NoneActive,
        }),
        profile: condition.profile,
        ble_state: condition.ble_state,
        bonded: condition.bonded.map(|bonded| LightingBondedSlotCondition {
            slot: bonded.slot,
            bonded: bonded.bonded,
        }),
        usb_connected: condition.usb_connected,
    }
}

fn connection_condition_from_wire(
    condition: rmk_types::protocol::rynk::LightingConnectionCondition,
) -> crate::lighting::ConnectionCondition {
    use rmk_types::protocol::rynk::LightingActiveTransport;

    crate::lighting::ConnectionCondition {
        transport: condition.transport.map(|transport| match transport {
            LightingActiveTransport::Usb => crate::lighting::ActiveTransport::Usb,
            LightingActiveTransport::Ble => crate::lighting::ActiveTransport::Ble,
            LightingActiveTransport::NoneActive => crate::lighting::ActiveTransport::NoneActive,
        }),
        profile: condition.profile,
        ble_state: condition.ble_state,
        bonded: condition.bonded.map(|bonded| crate::lighting::BondedSlotCondition {
            slot: bonded.slot,
            bonded: bonded.bonded,
        }),
        usb_connected: condition.usb_connected,
    }
}

#[cfg(feature = "storage")]
const fn output_record(state: &StandardState) -> crate::storage::LightingOutputRecord {
    crate::storage::LightingOutputRecord {
        mode: output_mode_to_wire(state.output_mode),
        #[cfg(feature = "lighting_persist_brightness")]
        brightness: state.output_brightness,
    }
}

const fn output_mode_to_wire(mode: OutputMode) -> WireLightingOutputMode {
    match mode {
        OutputMode::AlwaysOn => WireLightingOutputMode::AlwaysOn,
        OutputMode::AlwaysOff => WireLightingOutputMode::AlwaysOff,
        OutputMode::PoweredOnly => WireLightingOutputMode::PoweredOnly,
    }
}

const fn output_mode_from_wire(mode: WireLightingOutputMode) -> OutputMode {
    match mode {
        WireLightingOutputMode::AlwaysOn => OutputMode::AlwaysOn,
        WireLightingOutputMode::AlwaysOff => OutputMode::AlwaysOff,
        WireLightingOutputMode::PoweredOnly => OutputMode::PoweredOnly,
    }
}

pub(super) const fn policy_from_wire(policy: LightingLayerPolicy) -> LayerPolicy {
    match policy {
        LightingLayerPolicy::EffectiveOnly => LayerPolicy::EffectiveOnly,
        LightingLayerPolicy::ActiveStack => LayerPolicy::ActiveStack,
    }
}

pub(super) const fn policy_to_wire(policy: LayerPolicy) -> LightingLayerPolicy {
    match policy {
        LayerPolicy::EffectiveOnly => LightingLayerPolicy::EffectiveOnly,
        LayerPolicy::ActiveStack => LightingLayerPolicy::ActiveStack,
    }
}

fn map_standard_error(error: StandardError, capacity: usize) -> LightingError {
    match error {
        StandardError::RevisionConflict { expected, current } => {
            LightingError::StateRevisionConflict { expected, current }
        }
        StandardError::Overlay(error) => map_overlay_error(error, capacity),
        StandardError::DeadlineOverflow => LightingError::InvalidTtl,
        StandardError::ReplicaSlot(_) => LightingError::Unsupported,
        StandardError::Render(_) => LightingError::Unsupported,
        StandardError::SceneFull { capacity } => LightingError::SceneFull {
            capacity: capacity.min(u16::MAX as usize) as u16,
        },
        StandardError::SceneSlotOutOfRange { .. } | StandardError::InvalidSceneRequest => LightingError::InvalidRequest,
        StandardError::SceneTransactionBusy => LightingError::TransactionBusy,
        StandardError::InvalidSceneTransaction => LightingError::InvalidTransaction,
        StandardError::SceneTransactionExpired => LightingError::TransactionExpired,
        StandardError::SceneTransactionIncomplete { expected, received } => {
            LightingError::TransactionIncomplete { expected, received }
        }
        StandardError::ExtensionUnsupported => LightingError::Unsupported,
        StandardError::ConditionalSceneFull { capacity } => LightingError::ConditionalSceneFull {
            capacity: capacity.min(u16::MAX as usize) as u16,
        },
        StandardError::InvalidConditionalSceneRequest => LightingError::InvalidRequest,
        StandardError::ConditionalSceneTransactionBusy => LightingError::TransactionBusy,
        StandardError::InvalidConditionalSceneTransaction => LightingError::InvalidTransaction,
        StandardError::ConditionalSceneTransactionExpired => LightingError::TransactionExpired,
        StandardError::ConditionalSceneTransactionIncomplete { expected, received } => {
            LightingError::TransactionIncomplete { expected, received }
        }
    }
}

fn map_overlay_error(error: OverlayError, capacity: usize) -> LightingError {
    match error {
        OverlayError::Full | OverlayError::TooManyEntries { .. } => LightingError::OverlayFull {
            capacity: capacity.min(u16::MAX as usize) as u16,
        },
        OverlayError::DuplicateSlot { .. } => LightingError::InvalidRequest,
    }
}

#[cfg(test)]
mod tests {
    use embassy_futures::join::join;
    use embassy_futures::select::{Either, select};
    use embassy_futures::yield_now;
    use rmk_types::protocol::rynk::{
        LightingBackgroundMode, LightingBackgroundState, LightingEffect, LightingLedId, LightingOverlayCell,
        LightingRgb8,
    };

    use super::*;
    use crate::lighting::{FRAME_CHUNK_SIZE, LedMetadata, MatrixSize, ZoneSpan};
    use crate::physical_layout::PhysicalLayout;
    use crate::test_support::test_block_on as block_on;

    static TEST_LEDS: [LedMetadata; 1] = [LedMetadata {
        id: LedId(10),
        key: None,
        position: None,
        zones: ZoneSpan::new(0, 0),
    }];

    fn topology() -> LightingTopology<'static> {
        LightingTopology {
            matrix: MatrixSize::new(0, 0),
            keys: &[],
            physical_layout: PhysicalLayout::EMPTY,
            leds: &TEST_LEDS,
            zones: &[],
            zone_memberships: &[],
        }
    }

    fn cell(id: u16) -> LightingOverlayCell {
        LightingOverlayCell {
            led_id: LightingLedId(id),
            effect: LightingEffect::Solid {
                color: LightingRgb8 { r: 1, g: 2, b: 3 },
            },
            ttl_ms: None,
        }
    }

    fn state(revision: u32) -> LightingState {
        LightingState {
            revision,
            output_enabled: true,
            output_brightness: 255,
            background: LightingBackgroundState {
                enabled: true,
                hue: 0,
                saturation: 0,
                value: 1,
                speed: 0,
                mode: LightingBackgroundMode::Solid,
            },
            overlay_len: 1,
        }
    }

    #[test]
    fn cancelled_replacement_cannot_be_overwritten_by_the_next_caller() {
        let mailbox = RynkLightingMailbox::new();
        let cancelled = block_on(select(mailbox.request_replace(0, &[cell(10)]), async {
            yield_now().await;
        }));
        assert!(matches!(cancelled, Either::Second(())));

        let (reply, ()) = block_on(join(mailbox.request_replace(1, &[cell(20)]), async {
            let abandoned = mailbox.receive().await;
            assert!(matches!(
                abandoned.command,
                RynkLightingCommand::ReplaceOverlay { expected_revision: 0 }
            ));
            mailbox
                .with_replacement(abandoned.id, |cells| {
                    assert_eq!(cells, &[cell(10)]);
                })
                .await;
            mailbox.reply(abandoned.id, Ok(RynkLightingReadback::State(state(1))));

            let current = mailbox.receive().await;
            assert!(matches!(
                current.command,
                RynkLightingCommand::ReplaceOverlay { expected_revision: 1 }
            ));
            mailbox
                .with_replacement(current.id, |cells| {
                    assert_eq!(cells, &[cell(20)]);
                })
                .await;
            mailbox.reply(current.id, Ok(RynkLightingReadback::State(state(2))));
        }));
        assert_eq!(reply, Ok(RynkLightingReadback::State(state(2))));
    }

    static TEST_OUTPUTS: [crate::lighting::OutputMetadata; 2] = [
        crate::lighting::OutputMetadata {
            node: LightingNodeId(0),
            id: crate::lighting::OutputId(0),
            pixel_count: 1,
            capabilities: crate::lighting::OutputCapabilities::RGB,
            coverage: crate::lighting::OutputCoverage::Complete,
        },
        crate::lighting::OutputMetadata {
            node: LightingNodeId(1),
            id: crate::lighting::OutputId(0),
            pixel_count: 1,
            capabilities: crate::lighting::OutputCapabilities::RGB,
            coverage: crate::lighting::OutputCoverage::Complete,
        },
    ];

    fn controller<'a>(mailbox: &'a RynkLightingMailbox) -> RynkLightingController<'a> {
        RynkLightingController::new(
            mailbox,
            RynkLightingDescriptor {
                topology_revision: 1,
                topology: topology(),
                routing: LightingRouting {
                    outputs: &TEST_OUTPUTS,
                    routes: &[],
                },
            },
            2,
        )
    }

    fn frame_page(start: u16, red: u8) -> FramePage {
        let mut cells = [Rgb8::BLACK; FRAME_CHUNK_SIZE];
        cells[0] = Rgb8::new(red, 0, 0);
        FramePage {
            revision: Some(7),
            total: 2,
            start,
            len: 1,
            cells,
        }
    }

    #[test]
    fn local_frame_reads_come_from_the_engine_with_no_age() {
        let mailbox = RynkLightingMailbox::new();
        let controller = controller(&mailbox);
        let (result, ()) = block_on(join(controller.frame_page(LightingNodeId(0), 24), async {
            let request = mailbox.receive().await;
            assert!(matches!(request.command, RynkLightingCommand::ReadFrame { offset: 24 }));
            mailbox.reply(request.id, Ok(RynkLightingReadback::FramePage(frame_page(24, 5))));
        }));
        assert_eq!(result, Ok((frame_page(24, 5), 0)));
    }

    #[test]
    fn remote_frame_reads_separate_unknown_unwired_and_unreachable_nodes() {
        let mailbox = RynkLightingMailbox::new();
        let bare = controller(&mailbox);

        // A node with no output in routing does not exist at all.
        assert_eq!(
            block_on(bare.frame_page(LightingNodeId(9), 0)),
            Err(LightingError::UnknownNode {
                node: rmk_types::protocol::rynk::LightingNodeId(9)
            }),
        );
        // A real node the board wired no source for is never answerable.
        assert_eq!(
            block_on(bare.frame_page(LightingNodeId(1), 0)),
            Err(LightingError::Unsupported),
        );

        // A wired node that does not answer is unavailable, not unsupported:
        // the distinction is whether retrying is worth anything.
        let port = RemoteFramePort::new();
        let wired = controller(&mailbox).with_remote_frames(&port);
        let (result, ()) = block_on(join(wired.frame_page(LightingNodeId(1), 0), async {
            let request = port.receive().await;
            port.reply(request.id, None);
        }));
        assert_eq!(
            result,
            Err(LightingError::NodeUnavailable {
                node: rmk_types::protocol::rynk::LightingNodeId(1)
            }),
        );

        let (result, ()) = block_on(join(wired.frame_page(LightingNodeId(1), 24), async {
            let request = port.receive().await;
            assert_eq!((request.node, request.offset), (LightingNodeId(1), 24));
            port.reply(
                request.id,
                Some(RemoteFrame {
                    page: frame_page(24, 9),
                    age_ms: 42,
                }),
            );
        }));
        assert_eq!(result, Ok((frame_page(24, 9), 42)));
    }

    #[test]
    fn a_silent_remote_node_times_out_and_its_late_answer_is_inert() {
        let port = RemoteFramePort::new();
        // Nobody answers: the fetch must not park forever behind a dead half.
        let (fetched, id) = block_on(join(port.fetch(LightingNodeId(1), 0), async {
            port.receive().await.id
        }));
        assert_eq!(fetched, None);

        // The abandoned answer arrives after the fact. The next fetch carries
        // a fresh token, so it waits for its own answer instead of taking it.
        port.reply(
            id,
            Some(RemoteFrame {
                page: frame_page(0, 1),
                age_ms: 0,
            }),
        );
        let (fetched, ()) = block_on(join(port.fetch(LightingNodeId(1), 0), async {
            let request = port.receive().await;
            assert_ne!(request.id, id);
            port.reply(
                request.id,
                Some(RemoteFrame {
                    page: frame_page(0, 2),
                    age_ms: 3,
                }),
            );
        }));
        assert_eq!(
            fetched,
            Some(RemoteFrame {
                page: frame_page(0, 2),
                age_ms: 3
            }),
        );
    }

    #[test]
    fn replacement_rejects_duplicate_stable_ids_before_reaching_the_core() {
        let protocol = RynkLightingMailbox::new();
        let core = LightingMailbox::<StandardCommand<2>, StandardReply, StandardError, 1>::new();
        let mut adapter = StandardRynkLightingAdapter::new(&protocol, &core, topology());
        let (reply, ()) = block_on(join(
            protocol.request_replace(0, &[cell(10), cell(10)]),
            adapter.process_next(),
        ));
        assert_eq!(reply, Err(LightingError::InvalidRequest));
    }

    static TEST_EFFECT_NAMES: &[&str] = &["Gradient", "Flow", "ABCDEFGHIJKLMNOé tail"];
    static TEST_PALETTE_NAMES: &[&str] = &["P0", "P1", "P2", "P3", "P4", "P5", "P6", "P7", "P8", "P9"];
    static TOO_MANY_EFFECT_NAMES: [&str; 256] = ["Effect"; 256];
    /// Effect 0 advertises parameters; the remaining effects do not, and the
    /// outer slice is deliberately shorter than `TEST_EFFECT_NAMES` so the
    /// "missing tail means no parameters" rule is exercised.
    static TEST_EFFECT_PARAMS: &[&[crate::lighting::compositor::ExtensionParamSpec]] = &[&[
        crate::lighting::compositor::ExtensionParamSpec {
            name: "Density",
            min: 1,
            max: 8,
            default: 3,
        },
        crate::lighting::compositor::ExtensionParamSpec {
            name: "Fade",
            min: 0,
            max: 255,
            default: 128,
        },
    ]];

    /// Zero-target source whose only job is serving the extension hooks.
    struct TestExtensionSource {
        state: crate::lighting::compositor::ExtensionState,
        params: [u8; 2],
    }

    impl<Context> crate::lighting::compositor::LightingSource<Rgb8, Context> for TestExtensionSource {
        fn len(&self, _: &crate::lighting::compositor::RenderInput<'_, Context>) -> usize {
            0
        }

        fn slot(
            &self,
            _: usize,
            _: &crate::lighting::compositor::RenderInput<'_, Context>,
        ) -> crate::lighting::LedSlot {
            unreachable!("test extension source has no targets")
        }

        fn contribution(
            &mut self,
            _: usize,
            _: &crate::lighting::compositor::RenderInput<'_, Context>,
        ) -> crate::lighting::compositor::Contribution<Rgb8> {
            unreachable!("test extension source has no samples")
        }

        fn extension_descriptor(&self) -> Option<crate::lighting::compositor::ExtensionDescriptor> {
            Some(crate::lighting::compositor::ExtensionDescriptor {
                effects: TEST_EFFECT_NAMES,
                palettes: TEST_PALETTE_NAMES,
                params: TEST_EFFECT_PARAMS,
            })
        }

        fn extension_state(&self) -> Option<crate::lighting::compositor::ExtensionState> {
            Some(self.state)
        }

        fn apply_extension_state(&mut self, state: crate::lighting::compositor::ExtensionState) -> bool {
            self.state = state;
            true
        }

        fn extension_param(&self, effect: u8, index: u8) -> Option<u8> {
            if effect != 0 {
                return None;
            }
            self.params.get(index as usize).copied()
        }

        fn apply_extension_param(&mut self, effect: u8, index: u8, value: u8) -> bool {
            if effect != 0 {
                return false;
            }
            match self.params.get_mut(index as usize) {
                Some(slot) => {
                    *slot = value;
                    true
                }
                None => false,
            }
        }
    }

    struct TooManyNamesSource(TestExtensionSource);

    impl<Context> crate::lighting::compositor::LightingSource<Rgb8, Context> for TooManyNamesSource {
        fn len(&self, _: &crate::lighting::compositor::RenderInput<'_, Context>) -> usize {
            0
        }

        fn slot(
            &self,
            _: usize,
            _: &crate::lighting::compositor::RenderInput<'_, Context>,
        ) -> crate::lighting::LedSlot {
            unreachable!("test extension source has no targets")
        }

        fn contribution(
            &mut self,
            _: usize,
            _: &crate::lighting::compositor::RenderInput<'_, Context>,
        ) -> crate::lighting::compositor::Contribution<Rgb8> {
            unreachable!("test extension source has no samples")
        }

        fn extension_descriptor(&self) -> Option<crate::lighting::compositor::ExtensionDescriptor> {
            Some(crate::lighting::compositor::ExtensionDescriptor {
                effects: &TOO_MANY_EFFECT_NAMES,
                palettes: TEST_PALETTE_NAMES,
                params: &[],
            })
        }

        fn extension_state(&self) -> Option<crate::lighting::compositor::ExtensionState> {
            Some(self.0.state)
        }
    }

    /// Serve `client` against a live adapter + engine built around `extension`.
    fn run_extension_flow<Extension, T>(extension: Extension, client: impl AsyncFnOnce(&RynkLightingMailbox) -> T) -> T
    where
        Extension: crate::lighting::compositor::LightingSource<Rgb8, crate::lighting::LightingContext>,
    {
        use embassy_futures::select::{Either3, select3};

        use crate::lighting::{
            BackgroundState, EmptySource, LayerPolicy, LayerScenes, LightingContext, LightingEngine,
            StandardLightingEngine,
        };

        block_on(async {
            let protocol = RynkLightingMailbox::new();
            let core = LightingMailbox::<StandardCommand<2>, StandardReply, StandardError, 1>::new();
            let mut adapter = StandardRynkLightingAdapter::<2, 1>::new(&protocol, &core, topology());
            let mut engine: StandardLightingEngine<'static, Extension, EmptySource, 1, 2, 0> =
                StandardLightingEngine::new(
                    BackgroundState::default(),
                    LayerScenes {
                        scenes: &[],
                        policy: LayerPolicy::EffectiveOnly,
                    },
                    extension,
                    EmptySource,
                );

            let adapter_loop = async {
                loop {
                    adapter.process_next().await;
                }
            };
            let context = LightingContext::default();
            let engine_loop = async {
                loop {
                    let (id, command) = core.receive_request().await;
                    let result = engine.handle_command(0, command, &context).map(|outcome| outcome.reply);
                    core.publish_reply(id, result);
                }
            };
            match select3(client(&protocol), adapter_loop, engine_loop).await {
                Either3::First(value) => value,
                _ => panic!("service loops must not finish"),
            }
        })
    }

    #[test]
    fn extension_flow_reads_pages_truncates_and_guards_revision() {
        run_extension_flow(
            TestExtensionSource {
                state: crate::lighting::compositor::ExtensionState {
                    effect: 0,
                    palette: 1,
                    value: 128,
                    speed: 20,
                },
                params: [3, 128],
            },
            async |protocol| {
                let extension = match protocol.request(RynkLightingCommand::ReadExtension).await {
                    Ok(RynkLightingReadback::Extension(extension)) => extension,
                    other => panic!("expected extension readback, got {other:?}"),
                };
                assert_eq!(extension.revision, 0);
                assert_eq!(extension.effect_count, 3);
                assert_eq!(extension.palette_count, 10);
                assert_eq!(
                    extension.state,
                    WireExtensionState {
                        effect: 0,
                        palette: 1,
                        value: 128,
                        speed: 20,
                    }
                );

                // Overlong names are truncated to the wire size on a char
                // boundary: the multi-byte 'é' straddling byte 16 is dropped.
                let effects = match protocol
                    .request(RynkLightingCommand::ReadExtensionNames {
                        kind: LightingExtensionNameKind::Effects,
                        offset: 0,
                    })
                    .await
                {
                    Ok(RynkLightingReadback::ExtensionNamesPage(page)) => page,
                    other => panic!("expected names page, got {other:?}"),
                };
                assert_eq!(effects.total, 3);
                assert_eq!(effects.items.len(), 3);
                assert_eq!(effects.items[0].as_str(), "Gradient");
                assert_eq!(effects.items[2].as_str(), "ABCDEFGHIJKLMNO");

                // Ten palettes page as one full chunk plus a two-name tail;
                // an out-of-range offset yields an empty page, correct total.
                for (offset, expected) in [
                    (0u8, &TEST_PALETTE_NAMES[..8]),
                    (8, &TEST_PALETTE_NAMES[8..]),
                    (32, &[][..]),
                ] {
                    let page = match protocol
                        .request(RynkLightingCommand::ReadExtensionNames {
                            kind: LightingExtensionNameKind::Palettes,
                            offset,
                        })
                        .await
                    {
                        Ok(RynkLightingReadback::ExtensionNamesPage(page)) => page,
                        other => panic!("expected names page, got {other:?}"),
                    };
                    assert_eq!(page.total, 10);
                    assert_eq!(page.items.len(), expected.len());
                    for (item, name) in page.items.iter().zip(expected) {
                        assert_eq!(item.as_str(), *name);
                    }
                }

                let selected = WireExtensionState {
                    effect: 2,
                    palette: 9,
                    value: 7,
                    speed: 3,
                };
                let state = match protocol
                    .request(RynkLightingCommand::SetExtensionState {
                        expected_revision: 0,
                        state: selected,
                    })
                    .await
                {
                    Ok(RynkLightingReadback::State(state)) => state,
                    other => panic!("expected state readback, got {other:?}"),
                };
                assert_eq!(state.revision, 1);

                let extension = match protocol.request(RynkLightingCommand::ReadExtension).await {
                    Ok(RynkLightingReadback::Extension(extension)) => extension,
                    other => panic!("expected extension readback, got {other:?}"),
                };
                assert_eq!(extension.revision, 1);
                assert_eq!(extension.state, selected);

                let stale = protocol
                    .request(RynkLightingCommand::SetExtensionState {
                        expected_revision: 0,
                        state: selected,
                    })
                    .await;
                assert_eq!(
                    stale,
                    Err(LightingError::StateRevisionConflict {
                        expected: 0,
                        current: 1,
                    })
                );
            },
        );
    }

    #[test]
    fn extension_param_flow_reads_pages_sets_values_and_rejects_bad_addresses() {
        run_extension_flow(
            TestExtensionSource {
                state: crate::lighting::compositor::ExtensionState {
                    effect: 0,
                    palette: 1,
                    value: 128,
                    speed: 20,
                },
                params: [3, 128],
            },
            async |protocol| {
                let page = match protocol
                    .request(RynkLightingCommand::ReadExtensionParams { effect: 0, offset: 0 })
                    .await
                {
                    Ok(RynkLightingReadback::ExtensionParamsPage(page)) => page,
                    other => panic!("expected params readback, got {other:?}"),
                };
                assert_eq!(page.revision, 0);
                assert_eq!(page.total, 2);
                assert_eq!(page.items.len(), 2);
                assert_eq!(page.items[0].name.as_str(), "Density");
                assert_eq!((page.items[0].min, page.items[0].max, page.items[0].default), (1, 8, 3));
                assert_eq!(page.items[0].value, 3);
                assert_eq!(page.items[1].name.as_str(), "Fade");
                assert_eq!(page.items[1].value, 128);

                // Paging past the end yields an empty page, not an error.
                let tail = match protocol
                    .request(RynkLightingCommand::ReadExtensionParams { effect: 0, offset: 2 })
                    .await
                {
                    Ok(RynkLightingReadback::ExtensionParamsPage(page)) => page,
                    other => panic!("expected params readback, got {other:?}"),
                };
                assert_eq!(tail.total, 2);
                assert!(tail.items.is_empty());

                // An effect past the `params` tail simply has none.
                let none = match protocol
                    .request(RynkLightingCommand::ReadExtensionParams { effect: 1, offset: 0 })
                    .await
                {
                    Ok(RynkLightingReadback::ExtensionParamsPage(page)) => page,
                    other => panic!("expected params readback, got {other:?}"),
                };
                assert_eq!(none.total, 0);
                assert!(none.items.is_empty());

                // An unknown effect index is declined.
                assert_eq!(
                    protocol
                        .request(RynkLightingCommand::ReadExtensionParams { effect: 9, offset: 0 })
                        .await,
                    Err(LightingError::Unsupported)
                );

                // A successful set advances the revision.
                let state = match protocol
                    .request(RynkLightingCommand::SetExtensionParam {
                        expected_revision: 0,
                        effect: 0,
                        index: 0,
                        value: 7,
                    })
                    .await
                {
                    Ok(RynkLightingReadback::State(state)) => state,
                    other => panic!("expected state readback, got {other:?}"),
                };
                assert_eq!(state.revision, 1);

                let page = match protocol
                    .request(RynkLightingCommand::ReadExtensionParams { effect: 0, offset: 0 })
                    .await
                {
                    Ok(RynkLightingReadback::ExtensionParamsPage(page)) => page,
                    other => panic!("expected params readback, got {other:?}"),
                };
                assert_eq!(page.revision, 1);
                assert_eq!(page.items[0].value, 7);

                // Out-of-range values, unknown ordinals, and stale revisions
                // are all declined without mutating the source.
                assert_eq!(
                    protocol
                        .request(RynkLightingCommand::SetExtensionParam {
                            expected_revision: 1,
                            effect: 0,
                            index: 0,
                            value: 9,
                        })
                        .await,
                    Err(LightingError::Unsupported)
                );
                assert_eq!(
                    protocol
                        .request(RynkLightingCommand::SetExtensionParam {
                            expected_revision: 1,
                            effect: 0,
                            index: 5,
                            value: 1,
                        })
                        .await,
                    Err(LightingError::Unsupported)
                );
                assert_eq!(
                    protocol
                        .request(RynkLightingCommand::SetExtensionParam {
                            expected_revision: 0,
                            effect: 0,
                            index: 0,
                            value: 4,
                        })
                        .await,
                    Err(LightingError::StateRevisionConflict {
                        expected: 0,
                        current: 1,
                    })
                );

                let page = match protocol
                    .request(RynkLightingCommand::ReadExtensionParams { effect: 0, offset: 0 })
                    .await
                {
                    Ok(RynkLightingReadback::ExtensionParamsPage(page)) => page,
                    other => panic!("expected params readback, got {other:?}"),
                };
                assert_eq!(page.revision, 1);
                assert_eq!(page.items[0].value, 7);
            },
        );
    }

    /// The selection has to outlive a power cycle: a board that forgets it
    /// can only ever boot into its compiled-in default, which is what makes
    /// changing the default a firmware rebuild.
    #[cfg(feature = "storage")]
    #[test]
    fn extension_mutations_persist_the_selection_and_its_parameters() {
        use crate::storage::FlashOperationMessage;

        run_extension_flow(
            TestExtensionSource {
                state: crate::lighting::compositor::ExtensionState {
                    effect: 0,
                    palette: 1,
                    value: 128,
                    speed: 20,
                },
                params: [3, 128],
            },
            async |protocol| {
                let revision = match protocol
                    .request(RynkLightingCommand::SetExtensionState {
                        expected_revision: 0,
                        state: WireExtensionState {
                            effect: 0,
                            palette: 2,
                            value: 200,
                            speed: 40,
                        },
                    })
                    .await
                {
                    Ok(RynkLightingReadback::State(state)) => state.revision,
                    other => panic!("expected state readback, got {other:?}"),
                };

                match protocol
                    .request(RynkLightingCommand::SetExtensionParam {
                        expected_revision: revision,
                        effect: 0,
                        index: 1,
                        value: 77,
                    })
                    .await
                {
                    Ok(RynkLightingReadback::State(_)) => {}
                    other => panic!("expected state readback, got {other:?}"),
                }
            },
        );

        let mut last = None;
        let mut last_params = None;
        while let Some(message) = crate::storage::try_receive_flash_message() {
            match message {
                FlashOperationMessage::LightingExtensionState(record) => last = Some(record),
                FlashOperationMessage::LightingExtensionParams(record) => last_params = Some(record),
                _ => {}
            }
        }
        let record = last.expect("extension mutations persist a record");
        assert_eq!(
            (record.effect, record.palette, record.value, record.speed),
            (0, 2, 200, 40)
        );
        assert_eq!(record.params(), &[3, 128]);
        let params = last_params.expect("parameter mutation persists its own page");
        assert_eq!((params.effect, params.offset, params.len), (0, 0, 2));
        assert_eq!(&params.values[..2], &[3, 77]);
    }

    /// A host turning the lights off survives a restart, and with
    /// `lighting_persist_brightness` so does the brightness it chose.
    #[cfg(feature = "storage")]
    #[test]
    fn host_lighting_state_persists_the_output_record() {
        use crate::storage::FlashOperationMessage;
        while crate::storage::try_receive_flash_message().is_some() {}
        let state = run_extension_flow(
            TestExtensionSource {
                state: crate::lighting::compositor::ExtensionState {
                    effect: 1,
                    palette: 0,
                    value: 128,
                    speed: 20,
                },
                params: [3, 128],
            },
            async |protocol| {
                let Ok(RynkLightingReadback::State(state)) = protocol.request(RynkLightingCommand::ReadState).await
                else {
                    panic!("state read failed");
                };
                protocol
                    .request(RynkLightingCommand::SetState {
                        expected_revision: state.revision,
                        state: LightingMutableState {
                            output_enabled: false,
                            output_brightness: 77,
                            background: state.background,
                        },
                    })
                    .await
            },
        );
        assert!(matches!(state, Ok(RynkLightingReadback::State(_))));
        let mut stored = None;
        while let Some(message) = crate::storage::try_receive_flash_message() {
            if let FlashOperationMessage::LightingOutputMode(record) = message {
                stored = Some(record);
            }
        }
        let record = stored.expect("a host's lighting state must reach storage");
        assert_eq!(record.mode, WireLightingOutputMode::AlwaysOff);
        #[cfg(feature = "lighting_persist_brightness")]
        assert_eq!(record.brightness(), Some(77));
        #[cfg(not(feature = "lighting_persist_brightness"))]
        assert_eq!(record.brightness(), None);
    }

    #[cfg(feature = "storage")]
    #[test]
    fn lighting_preferences_persist_inactive_effect_and_output_policy() {
        use crate::storage::FlashOperationMessage;
        while crate::storage::try_receive_flash_message().is_some() {}
        run_extension_flow(
            TestExtensionSource {
                state: crate::lighting::compositor::ExtensionState {
                    effect: 1,
                    palette: 0,
                    value: 128,
                    speed: 20,
                },
                params: [3, 128],
            },
            async |protocol| {
                let reply = protocol
                    .request(RynkLightingCommand::SetExtensionParam {
                        expected_revision: 0,
                        effect: 0,
                        index: 1,
                        value: 77,
                    })
                    .await;
                let revision = match reply {
                    Ok(RynkLightingReadback::State(state)) => state.revision,
                    other => panic!("parameter write failed: {other:?}"),
                };
                assert!(matches!(
                    protocol
                        .request(RynkLightingCommand::SetOutputMode {
                            expected_revision: revision,
                            mode: WireLightingOutputMode::PoweredOnly,
                        })
                        .await,
                    Ok(RynkLightingReadback::OutputMode(_))
                ));
            },
        );
        let mut params = None;
        let mut mode = None;
        while let Some(message) = crate::storage::try_receive_flash_message() {
            match message {
                FlashOperationMessage::LightingExtensionParams(record) => params = Some(record),
                FlashOperationMessage::LightingOutputMode(value) => mode = Some(value.mode),
                _ => {}
            }
        }
        let record = params.expect("inactive effect parameters must reach storage");
        assert_eq!((record.effect, record.offset, record.len), (0, 0, 2));
        assert_eq!(&record.values[..2], &[3, 77]);
        assert_eq!(mode, Some(WireLightingOutputMode::PoweredOnly));
    }

    /// Lighting keys reach the engine without a Rynk mutation, so the adapter
    /// saves what they changed once presses settle.
    #[cfg(feature = "storage")]
    #[test]
    fn key_lighting_changes_persist_once_presses_settle() {
        use embassy_futures::select::{Either3, select3};
        use embassy_time::{Duration, Timer};
        use rmk_types::action::LightAction;

        use crate::lighting::{
            BackgroundState, EmptySource, LayerPolicy, LayerScenes, LightingContext, LightingEngine, StandardInput,
            StandardLightingEngine,
        };
        use crate::storage::FlashOperationMessage;

        fn drain_output_mode() -> Option<WireLightingOutputMode> {
            let mut mode = None;
            while let Some(message) = crate::storage::try_receive_flash_message() {
                if let FlashOperationMessage::LightingOutputMode(value) = message {
                    mode = Some(value.mode);
                }
            }
            mode
        }

        while crate::storage::try_receive_flash_message().is_some() {}
        block_on(async {
            let protocol = RynkLightingMailbox::new();
            let core = LightingMailbox::<StandardCommand<2>, StandardReply, StandardError, 1>::new();
            let mut adapter = StandardRynkLightingAdapter::<2, 1>::new(&protocol, &core, topology());
            let mut engine: StandardLightingEngine<'static, TestExtensionSource, EmptySource, 1, 2, 0> =
                StandardLightingEngine::new(
                    BackgroundState::default(),
                    LayerScenes {
                        scenes: &[],
                        policy: LayerPolicy::EffectiveOnly,
                    },
                    TestExtensionSource {
                        state: crate::lighting::compositor::ExtensionState {
                            effect: 0,
                            palette: 0,
                            value: 128,
                            speed: 20,
                        },
                        params: [3, 128],
                    },
                    EmptySource,
                );
            let keys: Channel<RawMutex, LightAction, 1> = Channel::new();
            let context = LightingContext::default();
            let engine_loop = async {
                loop {
                    match select(core.receive_request(), keys.receive()).await {
                        Either::First((id, command)) => {
                            let result = engine.handle_command(0, command, &context).map(|outcome| outcome.reply);
                            core.publish_reply(id, result);
                        }
                        Either::Second(action) => {
                            let _ = engine.on_input(StandardInput(action), &context);
                            crate::lighting::light_action_applied();
                        }
                    }
                }
            };
            let client = async {
                keys.send(LightAction::BacklightToggle).await;
                Timer::after(Duration::from_millis(600)).await;
                keys.send(LightAction::BacklightToggle).await;
                Timer::after(Duration::from_millis(600)).await;
                assert_eq!(drain_output_mode(), None, "presses still settling");
                keys.send(LightAction::BacklightToggle).await;
                Timer::after(Duration::from_millis(1500)).await;
                assert_eq!(drain_output_mode(), Some(WireLightingOutputMode::AlwaysOff));
            };
            match select3(client, adapter.run(), engine_loop).await {
                Either3::First(()) => {}
                _ => panic!("service loops must not finish"),
            }
        });
    }

    #[test]
    fn extension_commands_are_unsupported_with_an_empty_source() {
        run_extension_flow(crate::lighting::EmptySource, async |protocol| {
            let read = protocol.request(RynkLightingCommand::ReadExtension).await;
            assert_eq!(read, Err(LightingError::Unsupported));
            let names = protocol
                .request(RynkLightingCommand::ReadExtensionNames {
                    kind: LightingExtensionNameKind::Effects,
                    offset: 0,
                })
                .await;
            assert_eq!(names, Err(LightingError::Unsupported));
            let set = protocol
                .request(RynkLightingCommand::SetExtensionState {
                    expected_revision: 0,
                    state: WireExtensionState {
                        effect: 0,
                        palette: 0,
                        value: 0,
                        speed: 0,
                    },
                })
                .await;
            assert_eq!(set, Err(LightingError::Unsupported));
            let params = protocol
                .request(RynkLightingCommand::ReadExtensionParams { effect: 0, offset: 0 })
                .await;
            assert_eq!(params, Err(LightingError::Unsupported));
            let set_param = protocol
                .request(RynkLightingCommand::SetExtensionParam {
                    expected_revision: 0,
                    effect: 0,
                    index: 0,
                    value: 0,
                })
                .await;
            assert_eq!(set_param, Err(LightingError::Unsupported));
        });
    }

    #[test]
    fn extension_commands_reject_descriptors_that_exceed_wire_counts() {
        run_extension_flow(
            TooManyNamesSource(TestExtensionSource {
                state: crate::lighting::compositor::ExtensionState {
                    effect: 0,
                    palette: 0,
                    value: 128,
                    speed: 20,
                },
                params: [0, 0],
            }),
            async |protocol| {
                assert_eq!(
                    protocol.request(RynkLightingCommand::ReadExtension).await,
                    Err(LightingError::InvalidRequest)
                );
                assert_eq!(
                    protocol
                        .request(RynkLightingCommand::ReadExtensionNames {
                            kind: LightingExtensionNameKind::Effects,
                            offset: 248,
                        })
                        .await,
                    Err(LightingError::InvalidRequest)
                );
            },
        );
    }
}
