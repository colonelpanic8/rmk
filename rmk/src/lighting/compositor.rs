use core::num::NonZeroU64;

use rmk_types::action::LightAction;

use super::effect::EffectSample;
use super::source::OutputMode;
use super::topology::LedSlot;

/// One source contribution. Transparent samples may carry a deadline because
/// a currently invisible effect can become opaque later.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Contribution<C> {
    Transparent { next_change_ms: Option<u64> },
    Opaque(EffectSample<C>),
}

/// Engine-owned state that no source can read from the context: the output
/// policy and whether the extension band is rendering. `None` where the engine
/// cannot answer, which leaves a rule gated on that predicate unsatisfiable.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct RenderPolicy {
    pub output_mode: Option<OutputMode>,
    pub effects_enabled: Option<bool>,
}

/// Inputs common to all sources in one render transaction.
#[derive(Copy, Clone, Debug)]
pub struct RenderInput<'a, Context> {
    pub now_ms: u64,
    pub context: &'a Context,
    pub policy: RenderPolicy,
}

/// Allocation-free pull interface for sparse or dense sources.
///
/// Targets are exposed separately so the transaction can validate the whole
/// source before changing the frame. That makes an invalid target atomic.
pub trait LightingSource<C, Context> {
    /// Called once per render transaction before the source is addressed, so
    /// a source can evaluate per-frame state once instead of per index.
    fn prepare(&mut self, _input: &RenderInput<'_, Context>) {}

    fn len(&self, input: &RenderInput<'_, Context>) -> usize;
    fn slot(&self, index: usize, input: &RenderInput<'_, Context>) -> LedSlot;
    /// Sample one previously validated target.
    ///
    /// `len` and `slot` must be pure for the duration of this call. Sampling
    /// is mutable so cached, RNG-backed, and otherwise stateful effects do not
    /// require interior mutability.
    fn contribution(&mut self, index: usize, input: &RenderInput<'_, Context>) -> Contribution<C>;

    fn is_empty(&self, input: &RenderInput<'_, Context>) -> bool {
        self.len(input) == 0
    }

    /// Validate every target slot before the transaction mutates the frame.
    fn validate_slots(&self, frame_len: usize, input: &RenderInput<'_, Context>) -> Result<(), RenderError> {
        for index in 0..self.len(input) {
            let slot = self.slot(index, input);
            if slot.index() >= frame_len {
                return Err(RenderError::SlotOutOfRange { slot, frame_len });
            }
        }
        Ok(())
    }

    /// Emit all validated contributions into `target` in a single sequential pass.
    fn render_into(&mut self, input: &RenderInput<'_, Context>, target: &mut FrameTarget<'_, C>)
    where
        C: Copy,
    {
        for index in 0..self.len(input) {
            let slot = self.slot(index, input);
            let contribution = self.contribution(index, input);
            target.emit(slot, contribution);
        }
    }

    /// Claim a `LightAction` ahead of the engine's built-in handling.
    ///
    /// The standard engine offers each incoming action to its extension
    /// source first, so animated sources can own the RGB mode/value/speed
    /// keys instead of the uniform background. Return `true` to consume the
    /// action; the engine then re-renders. The default declines everything.
    fn handle_light_action(&mut self, _action: LightAction) -> bool {
        false
    }

    /// Describe this source's selectable content, if any.
    ///
    /// An animated extension source (an effect pack) advertises its effect
    /// and palette names here so hosts can render controls without
    /// compiled-in assumptions. The default — and sources that are not
    /// user-selectable — report nothing.
    fn extension_descriptor(&self) -> Option<ExtensionDescriptor> {
        None
    }

    /// Current selection and tuning, indexed against
    /// [`Self::extension_descriptor`]'s name lists.
    fn extension_state(&self) -> Option<ExtensionState> {
        None
    }

    /// Apply a host-selected state. Return `true` if accepted; the engine
    /// then re-renders and advances its revision. Returning `false` must
    /// leave the source unchanged so replica application can remain atomic.
    /// The default declines.
    fn apply_extension_state(&mut self, _state: ExtensionState) -> bool {
        false
    }

    /// Optional second effect layered over [`Self::extension_state`]'s
    /// primary effect. `None` means this source has no layering surface;
    /// support with an empty overlay is `Some` with `overlay: None`.
    fn extension_layer_state(&self) -> Option<ExtensionLayerState> {
        None
    }

    /// Apply the optional second effect. A present effect indexes the same
    /// descriptor list as the primary effect.
    fn apply_extension_layer_state(&mut self, _state: ExtensionLayerState) -> bool {
        false
    }

    /// Live value of one per-effect parameter, addressed by the effect's
    /// index in [`ExtensionDescriptor::effects`] and the parameter's ordinal
    /// in that effect's [`ExtensionDescriptor::params`] row. `None` means the
    /// source does not know that address.
    fn extension_param(&self, _effect: u8, _index: u8) -> Option<u8> {
        None
    }

    /// Apply one per-effect parameter. Return `true` if accepted; the engine
    /// then re-renders and advances its revision. Returning `false` must
    /// leave the source unchanged, matching the atomic-decline convention of
    /// [`Self::apply_extension_state`]. The default declines.
    fn apply_extension_param(&mut self, _effect: u8, _index: u8, _value: u8) -> bool {
        false
    }
}

/// One tunable parameter advertised by an extension effect.
///
/// Firmware owns the meaning entirely: the name is what a host renders, and
/// the source is the sole judge of whether a value is acceptable.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ExtensionParamSpec {
    pub name: &'static str,
    pub min: u8,
    pub max: u8,
    pub default: u8,
}

/// Static description of an extension source's selectable content.
///
/// Each list is limited to 255 entries by the standard wire protocol.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ExtensionDescriptor {
    pub effects: &'static [&'static str],
    pub palettes: &'static [&'static str],
    /// Per-effect parameter lists, indexed identically to `effects`. A
    /// shorter slice is legal: effects past its end have no parameters.
    pub params: &'static [&'static [ExtensionParamSpec]],
}

impl ExtensionDescriptor {
    /// Parameter specs advertised for `effect`, or `None` when `effect` is
    /// not a valid effect index. A valid effect whose `params` row is absent
    /// simply has no parameters.
    pub fn effect_params(&self, effect: u8) -> Option<&'static [ExtensionParamSpec]> {
        if effect as usize >= self.effects.len() {
            return None;
        }
        Some(self.params.get(effect as usize).copied().unwrap_or(&[]))
    }
}

/// Runtime-adjustable state of an extension source. `effect` and `palette`
/// index into the descriptor's name lists; `value` and `speed` are 0-255.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ExtensionState {
    pub effect: u8,
    pub palette: u8,
    pub value: u8,
    pub speed: u8,
}

/// Orthogonal layering state for an extension source. Kept separate from
/// [`ExtensionState`] so its established wire representation stays stable.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ExtensionLayerState {
    pub overlay: Option<u8>,
}

/// User-level transform applied after composition but before changed
/// detection. Hard electrical limits remain the output driver's job.
pub trait OutputTransform<C> {
    fn transform(&mut self, slot: LedSlot, color: C) -> C;

    fn next_change_ms(&self, _slot: LedSlot, _before: C, _after: C, source_next_change_ms: Option<u64>) -> Option<u64> {
        source_next_change_ms
    }
}

#[derive(Copy, Clone, Debug, Default)]
pub struct IdentityTransform;

impl<C> OutputTransform<C> for IdentityTransform {
    fn transform(&mut self, _slot: LedSlot, color: C) -> C {
        color
    }
}

/// Standard dense logical frame. Its slot order has semantic meaning only in
/// conjunction with a validated topology; it is never physical chain order.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LogicalFrame<C, const N: usize> {
    pixels: [C; N],
}

impl<C: Copy, const N: usize> LogicalFrame<C, N> {
    pub const fn new(fill: C) -> Self {
        Self { pixels: [fill; N] }
    }

    pub const fn as_array(&self) -> &[C; N] {
        &self.pixels
    }

    pub fn as_mut_array(&mut self) -> &mut [C; N] {
        &mut self.pixels
    }

    pub fn as_slice(&self) -> &[C] {
        &self.pixels
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum RenderError {
    PriorityRegression { previous: u8, attempted: u8 },
    SlotOutOfRange { slot: LedSlot, frame_len: usize },
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct RenderResult {
    pub changed: bool,
    /// Absolute deadline. `None` means no timer should be armed.
    pub next_wake_ms: Option<u64>,
}

/// Keeps the last frame successfully presented by the output.
///
/// [`Compositor::commit`] is deliberately separate from rendering. A service
/// commits only after a successful driver write, so failures remain dirty and
/// can be retried without waiting for an unrelated event.
pub struct Compositor<C, const N: usize> {
    committed: LogicalFrame<C, N>,
    has_committed: bool,
}

impl<C: Copy + Eq, const N: usize> Compositor<C, N> {
    pub const fn new(fill: C) -> Self {
        Self {
            committed: LogicalFrame::new(fill),
            has_committed: false,
        }
    }

    pub(crate) unsafe fn init_in_place(dst: *mut Self, fill: C) {
        let _exhaustive = |this: &Self| {
            let Self {
                committed: LogicalFrame { pixels: _ },
                has_committed: _,
            } = this;
        };
        unsafe {
            let pixels = core::ptr::addr_of_mut!((*dst).committed.pixels) as *mut C;
            for index in 0..N {
                pixels.add(index).write(fill);
            }
            core::ptr::addr_of_mut!((*dst).has_committed).write(false);
        }
    }

    pub fn begin<'a, 'context, Context>(
        &'a self,
        now_ms: u64,
        context: &'context Context,
        policy: RenderPolicy,
        fill: C,
        frame: &'a mut LogicalFrame<C, N>,
    ) -> RenderTransaction<'a, 'context, C, Context, N> {
        frame.pixels.fill(fill);
        RenderTransaction {
            compositor: self,
            frame,
            deadlines: [None; N],
            input: RenderInput {
                now_ms,
                context,
                policy,
            },
            last_priority: None,
        }
    }

    pub fn commit(&mut self, frame: &LogicalFrame<C, N>) {
        self.committed.pixels.copy_from_slice(&frame.pixels);
        self.has_committed = true;
    }

    pub fn has_committed(&self) -> bool {
        self.has_committed
    }

    /// The last frame the output accepted — post-[`OutputTransform`], because
    /// [`RenderTransaction::finish_with`] writes the transformed colors back
    /// into the frame before it is presented and committed. It is therefore
    /// what the driver was handed, not the pre-brightness composition.
    pub const fn committed(&self) -> &LogicalFrame<C, N> {
        &self.committed
    }
}

/// Write target for [`LightingSource::render_into`].
pub struct FrameTarget<'a, C> {
    pixels: &'a mut [C],
    deadlines: &'a mut [Option<NonZeroU64>],
    now_ms: u64,
}

impl<C: Copy> FrameTarget<'_, C> {
    #[inline]
    pub fn emit(&mut self, slot: LedSlot, contribution: Contribution<C>) {
        let index = slot.index();
        match contribution {
            Contribution::Transparent { next_change_ms } => {
                self.deadlines[index] =
                    earliest_nz(self.deadlines[index], future_deadline_nz(self.now_ms, next_change_ms));
            }
            Contribution::Opaque(sample) => {
                self.pixels[index] = sample.color;
                // Opaque replacement intentionally erases all deadlines
                // belonging to sources hidden below this winner.
                self.deadlines[index] = future_deadline_nz(self.now_ms, sample.next_change_ms);
            }
        }
    }

    /// Fill every slot with the same opaque sample without per-slot work.
    #[inline]
    pub fn fill_opaque(&mut self, sample: EffectSample<C>) {
        self.pixels.fill(sample.color);
        self.deadlines
            .fill(future_deadline_nz(self.now_ms, sample.next_change_ms));
    }
}

pub struct RenderTransaction<'a, 'context, C, Context, const N: usize> {
    compositor: &'a Compositor<C, N>,
    frame: &'a mut LogicalFrame<C, N>,
    deadlines: [Option<NonZeroU64>; N],
    input: RenderInput<'context, Context>,
    last_priority: Option<u8>,
}

impl<C: Copy + Eq, Context, const N: usize> RenderTransaction<'_, '_, C, Context, N> {
    /// Apply a source. Priorities must be nondecreasing; equal priorities use
    /// stable call order, with the later opaque contribution winning.
    pub fn apply(&mut self, priority: u8, source: &mut impl LightingSource<C, Context>) -> Result<(), RenderError> {
        if let Some(previous) = self.last_priority
            && priority < previous
        {
            return Err(RenderError::PriorityRegression {
                previous,
                attempted: priority,
            });
        }

        source.prepare(&self.input);
        // Validate every target before mutating anything.
        source.validate_slots(N, &self.input)?;
        let mut target = FrameTarget {
            pixels: &mut self.frame.pixels,
            deadlines: &mut self.deadlines,
            now_ms: self.input.now_ms,
        };
        source.render_into(&self.input, &mut target);
        self.last_priority = Some(priority);
        Ok(())
    }

    pub fn finish(self) -> RenderResult {
        self.finish_with(&mut IdentityTransform)
    }

    pub fn finish_with(self, transform: &mut impl OutputTransform<C>) -> RenderResult {
        let now_ms = self.input.now_ms;
        let mut next_wake_ms = None;
        let mut changed = !self.compositor.has_committed;
        let committed = &self.compositor.committed.pixels;
        for slot_index in 0..N {
            let slot = LedSlot::from_index(slot_index);
            let before = self.frame.pixels[slot_index];
            let after = transform.transform(slot, before);
            self.frame.pixels[slot_index] = after;
            if after != committed[slot_index] {
                changed = true;
            }
            let source_deadline = self.deadlines[slot_index].map(NonZeroU64::get);
            let transformed_deadline = transform.next_change_ms(slot, before, after, source_deadline);
            next_wake_ms = earliest_nz(next_wake_ms, future_deadline_nz(now_ms, transformed_deadline));
        }

        RenderResult {
            changed,
            next_wake_ms: next_wake_ms.map(NonZeroU64::get),
        }
    }
}

fn future_deadline_nz(now_ms: u64, deadline: Option<u64>) -> Option<NonZeroU64> {
    match deadline {
        // Any value strictly greater than `now_ms >= 0` is nonzero.
        Some(deadline) if deadline > now_ms => NonZeroU64::new(deadline),
        Some(_) => now_ms.checked_add(1).and_then(NonZeroU64::new),
        None => None,
    }
}

fn earliest_nz(left: Option<NonZeroU64>, right: Option<NonZeroU64>) -> Option<NonZeroU64> {
    match (left, right) {
        (Some(left), Some(right)) => Some(left.min(right)),
        (Some(value), None) | (None, Some(value)) => Some(value),
        (None, None) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::super::Rgb8;
    use super::*;

    struct Source<const M: usize>([(LedSlot, Contribution<Rgb8>); M]);

    impl<Context, const M: usize> LightingSource<Rgb8, Context> for Source<M> {
        fn len(&self, _: &RenderInput<'_, Context>) -> usize {
            M
        }
        fn slot(&self, index: usize, _: &RenderInput<'_, Context>) -> LedSlot {
            self.0[index].0
        }
        fn contribution(&mut self, index: usize, _: &RenderInput<'_, Context>) -> Contribution<Rgb8> {
            self.0[index].1
        }
    }

    fn opaque(slot: usize, color: Rgb8, next: Option<u64>) -> (LedSlot, Contribution<Rgb8>) {
        (
            LedSlot::from_index(slot),
            Contribution::Opaque(EffectSample {
                color,
                next_change_ms: next,
            }),
        )
    }

    #[test]
    fn transparency_ties_and_occluded_deadlines_are_deterministic() {
        let mut compositor = Compositor::<Rgb8, 2>::new(Rgb8::BLACK);
        let mut frame = LogicalFrame::new(Rgb8::BLACK);
        let context = ();
        let mut low = Source([opaque(0, Rgb8::new(1, 0, 0), Some(10))]);
        let mut transparent = Source([(
            LedSlot(0),
            Contribution::Transparent {
                next_change_ms: Some(20),
            },
        )]);
        let mut high = Source([opaque(0, Rgb8::new(0, 1, 0), None)]);
        let mut tx = compositor.begin(0, &context, RenderPolicy::default(), Rgb8::BLACK, &mut frame);
        tx.apply(1, &mut low).unwrap();
        tx.apply(1, &mut transparent).unwrap();
        tx.apply(2, &mut high).unwrap();
        let result = tx.finish();
        assert_eq!(frame.as_slice(), &[Rgb8::new(0, 1, 0), Rgb8::BLACK]);
        assert_eq!(result.next_wake_ms, None);
        assert!(result.changed);

        compositor.commit(&frame);
    }

    #[test]
    fn failed_apply_is_atomic_and_priority_regression_does_not_advance_order() {
        let compositor = Compositor::<Rgb8, 1>::new(Rgb8::BLACK);
        let mut frame = LogicalFrame::new(Rgb8::BLACK);
        let mut good = Source([opaque(0, Rgb8::new(3, 0, 0), None)]);
        let mut bad = Source([opaque(0, Rgb8::new(9, 0, 0), None), opaque(2, Rgb8::new(8, 0, 0), None)]);
        let mut tx = compositor.begin(0, &(), RenderPolicy::default(), Rgb8::BLACK, &mut frame);
        assert!(matches!(tx.apply(5, &mut bad), Err(RenderError::SlotOutOfRange { .. })));
        tx.apply(4, &mut good).unwrap();
        assert_eq!(tx.finish().next_wake_ms, None);
        assert_eq!(frame.as_slice(), &[Rgb8::new(3, 0, 0)]);
    }

    #[test]
    fn uncommitted_output_remains_changed_for_driver_retry() {
        let mut compositor = Compositor::<Rgb8, 1>::new(Rgb8::BLACK);
        let mut frame = LogicalFrame::new(Rgb8::BLACK);
        let mut source = Source([opaque(0, Rgb8::new(1, 2, 3), None)]);
        for _ in 0..2 {
            let mut tx = compositor.begin(0, &(), RenderPolicy::default(), Rgb8::BLACK, &mut frame);
            tx.apply(0, &mut source).unwrap();
            assert!(tx.finish().changed);
        }
        compositor.commit(&frame);
        let mut tx = compositor.begin(0, &(), RenderPolicy::default(), Rgb8::BLACK, &mut frame);
        tx.apply(0, &mut source).unwrap();
        assert!(!tx.finish().changed);
    }
}
