use core::cell::RefCell;
use core::fmt::Write;

use embassy_time::Duration;
use rmk_types::action::{EncoderAction, KeyAction, TouchAction, TouchGesture};
use rmk_types::fork::Fork;
use rmk_types::morse::{Morse, MorseProfile, MorseProfileName};
use rmk_types::unicode::UnicodeMode;
#[cfg(all(feature = "storage", feature = "host"))]
use {
    crate::{
        boot::reboot_keyboard,
        storage::{Storage, print_storage_error},
    },
    embedded_storage_async::nor_flash::NorFlash,
    sequential_storage::Error as SSError,
};

use crate::config::{
    BehaviorConfig, HOLD_TRIGGER_DEFAULT_PROFILE, Hand, HoldTriggerPositions, MouseKeyConfig, MouseLayerScaleConfig,
    OneShotModifiersConfig, PositionalConfig,
};
use crate::event::{KeyboardEvent, KeyboardEventSource, LayerChangeEvent, publish_event};
use crate::input_device::rotary_encoder::Direction;
use crate::keyboard::combo::Combo;
use crate::keyboard::macros::Macros;
#[cfg(feature = "host_lock")]
use crate::matrix::MatrixState;

/// Borrowed view of an active auto-mouse-layer entry without cloning its key exception list.
#[derive(Clone, Copy)]
pub(crate) struct AutoMouseLayerConfigRef<'a> {
    pub(crate) device_id: Option<u8>,
    pub(crate) target_layer: u8,
    pub(crate) timeout: Duration,
    pub(crate) threshold: u16,
    pub(crate) deactivate_on_key: bool,
    pub(crate) extra_mouse_keys: &'a [rmk_types::keycode::KeyCode],
    pub(crate) reset_timeout_on_key: bool,
}

/// All allocated data needed to build a [`KeyMap`].
pub struct KeymapData<
    const ROW: usize,
    const COL: usize,
    const NUM_LAYER: usize,
    const NUM_ENCODER: usize = 0,
    const NUM_TOUCHPAD: usize = 0,
> {
    /// Per-layer key actions
    pub(crate) keymap: [[[KeyAction; COL]; ROW]; NUM_LAYER],
    /// Per-layer encoder actions
    pub(crate) encoder_map: [[EncoderAction; NUM_ENCODER]; NUM_LAYER],
    /// Per-layer touchpad gesture actions
    pub(crate) touch_map: [[TouchAction; NUM_TOUCHPAD]; NUM_LAYER],
    /// Per-layer activation flags
    layer_state: [bool; NUM_LAYER],
    /// Layer cache for key positions
    layer_cache: [[u8; COL]; ROW],
    /// Layer cache for encoder directions
    encoder_layer_cache: [[u8; 2]; NUM_ENCODER],
    /// Layer cache for touchpad gestures
    touch_layer_cache: [[u8; TouchGesture::COUNT]; NUM_TOUCHPAD],
    /// VIA/Vial layout options; persisted via `LayoutOption`
    pub(crate) layout_option: u32,
    /// The macro buffer, see [`crate::keyboard::macros`].
    #[cfg(feature = "host")]
    pub(crate) macros: [u8; crate::MACRO_SPACE_SIZE],
    /// Whether flash holds the buffer; otherwise it is seeded from the defaults.
    #[cfg(feature = "host")]
    pub(crate) macros_stored: bool,
}

impl<const ROW: usize, const COL: usize, const NUM_LAYER: usize> KeymapData<ROW, COL, NUM_LAYER, 0> {
    /// Create keymap data for a keyboard without encoders.
    pub const fn new(keymap: [[[KeyAction; COL]; ROW]; NUM_LAYER]) -> Self {
        Self::new_with_encoder(keymap, [const { [] }; NUM_LAYER])
    }
}

impl<const ROW: usize, const COL: usize, const NUM_LAYER: usize, const NUM_ENCODER: usize>
    KeymapData<ROW, COL, NUM_LAYER, NUM_ENCODER>
{
    /// Create keymap data for a keyboard with encoders.
    pub const fn new_with_encoder(
        keymap: [[[KeyAction; COL]; ROW]; NUM_LAYER],
        encoder_map: [[EncoderAction; NUM_ENCODER]; NUM_LAYER],
    ) -> Self {
        Self {
            keymap,
            encoder_map,
            touch_map: [const { [] }; NUM_LAYER],
            layer_state: [false; NUM_LAYER],
            layer_cache: [[0; COL]; ROW],
            encoder_layer_cache: [[0u8; 2]; NUM_ENCODER],
            touch_layer_cache: [],
            layout_option: 0,
            #[cfg(feature = "host")]
            macros: [0; crate::MACRO_SPACE_SIZE],
            #[cfg(feature = "host")]
            macros_stored: false,
        }
    }

    /// Initialize `KeymapData` in place from borrowed/static keymap and encoder tables,
    /// avoiding multi-kilobyte by-value temporaries on the boot stack.
    #[inline(never)]
    pub fn init_in_place<'a>(
        slot: &'a mut core::mem::MaybeUninit<Self>,
        keymap: &[[[KeyAction; COL]; ROW]; NUM_LAYER],
        encoder_map: &[[EncoderAction; NUM_ENCODER]; NUM_LAYER],
    ) -> &'a mut Self {
        let ptr = slot.as_mut_ptr();
        // SAFETY: `write_bytes(0, 1)` validly zero-initializes `layer_state`, `layer_cache`,
        // `encoder_layer_cache`, zero-sized `touch_map`/`touch_layer_cache`, `layout_option`,
        // and (under `host`) `macros`/`macros_stored`; `keymap` and `encoder_map` are then
        // copied directly into place before `assume_init_mut()`.
        unsafe {
            ptr.write_bytes(0, 1);
            core::ptr::addr_of_mut!((*ptr).keymap).copy_from_nonoverlapping(keymap, 1);
            core::ptr::addr_of_mut!((*ptr).encoder_map).copy_from_nonoverlapping(encoder_map, 1);
            slot.assume_init_mut()
        }
    }
}

impl<const ROW: usize, const COL: usize, const NUM_LAYER: usize, const NUM_ENCODER: usize>
    KeymapData<ROW, COL, NUM_LAYER, NUM_ENCODER>
{
    /// Add the touch map of a keyboard with touchpads.
    pub const fn with_touch<const NUM_TOUCHPAD: usize>(
        self,
        touch_map: [[TouchAction; NUM_TOUCHPAD]; NUM_LAYER],
    ) -> KeymapData<ROW, COL, NUM_LAYER, NUM_ENCODER, NUM_TOUCHPAD> {
        KeymapData {
            keymap: self.keymap,
            encoder_map: self.encoder_map,
            touch_map,
            layer_state: self.layer_state,
            layer_cache: self.layer_cache,
            encoder_layer_cache: self.encoder_layer_cache,
            touch_layer_cache: [[0u8; TouchGesture::COUNT]; NUM_TOUCHPAD],
            layout_option: self.layout_option,
            #[cfg(feature = "host")]
            macros: self.macros,
            #[cfg(feature = "host")]
            macros_stored: self.macros_stored,
        }
    }
}

/// fills up the vector to its capacity
pub(crate) fn fill_vec<T: Default + Clone, const N: usize>(vector: &mut heapless::Vec<T, N>) {
    vector
        .resize(vector.capacity(), T::default())
        .expect("impossible error, as we resize to the capacity of the vector!");
}

/// KeyMap with hidden interior mutability.
///
/// Consumers use `&KeyMap` with plain method calls — no generics needed.
/// All const generic parameters are erased at construction time.
pub struct KeyMap<'a> {
    inner: RefCell<KeyMapInner<'a>>,
}

struct KeyMapInner<'a> {
    row: usize,
    col: usize,
    num_layer: usize,
    num_encoder: usize,
    num_touchpad: usize,
    /// Flat layer data: num_layer * row * col
    layers: &'a mut [KeyAction],
    /// Flat encoder data: num_layer * num_encoder
    encoders: &'a mut [EncoderAction],
    /// Flat touchpad data: num_layer * num_touchpad
    touchpads: &'a mut [TouchAction],
    /// Per-layer activation state
    layer_state: &'a mut [bool],
    /// Layer cache for keys: row * col
    layer_cache: &'a mut [u8],
    /// Layer cache for encoders: num_encoder * 2
    encoder_layer_cache: &'a mut [u8],
    /// Layer cache for touchpad gestures: num_touchpad * TouchGesture::COUNT
    touch_layer_cache: &'a mut [u8],
    /// Behavior configuration
    behavior: &'a mut BehaviorConfig,
    /// Hand info: row * col (read-only)
    hand: &'a [Hand],
    /// Mouse button state
    mouse_buttons: u8,
    pointing_speed_quarters: u8,
    /// VIA/Vial layout options; persisted via `LayoutOption`
    layout_option: u32,
    macros: Macros<'a>,
    /// Matrix state for vial lock
    #[cfg(feature = "host_lock")]
    matrix_state: MatrixState,
}

impl KeyMapInner<'_> {
    #[cfg(feature = "split")]
    fn split_layer_state(&self) -> crate::split::SplitLayerState {
        let effective = self.get_activated_layer();
        let default = self.get_default_layer();
        let mut active = 0_u64;
        if default < crate::split::SplitLayerState::CAPACITY {
            active |= 1_u64 << default;
        }
        for (layer, enabled) in self
            .layer_state
            .iter()
            .copied()
            .take(crate::split::SplitLayerState::CAPACITY as usize)
            .enumerate()
        {
            if enabled {
                active |= 1_u64 << layer;
            }
        }
        crate::split::SplitLayerState::new(effective, default, active)
    }

    fn publish_layer_change(&self) {
        let effective = self.get_activated_layer();
        #[cfg(feature = "split")]
        crate::split::update_layer_state(self.split_layer_state());
        publish_event(LayerChangeEvent::new(effective));
    }

    #[inline]
    fn layer_index(&self, layer: usize, row: usize, col: usize) -> usize {
        layer * self.row * self.col + row * self.col + col
    }

    #[inline]
    fn encoder_index(&self, layer: usize, id: usize) -> usize {
        layer * self.num_encoder + id
    }

    #[inline]
    fn cache_index(&self, row: usize, col: usize) -> usize {
        row * self.col + col
    }

    #[inline]
    fn encoder_cache_index(&self, id: usize, direction: usize) -> usize {
        id * 2 + direction
    }

    #[inline]
    fn touch_index(&self, layer: usize, id: usize) -> usize {
        layer * self.num_touchpad + id
    }

    #[inline]
    fn touch_cache_index(&self, id: usize, gesture: TouchGesture) -> usize {
        id * TouchGesture::COUNT + gesture as usize
    }
}

impl KeyMapInner<'_> {
    fn get_keymap_config(&self) -> (usize, usize, usize) {
        (self.row, self.col, self.num_layer)
    }

    fn get_default_layer(&self) -> u8 {
        self.behavior.default_layer
    }

    fn set_default_layer(&mut self, layer_num: u8) {
        if layer_num as usize >= self.num_layer {
            warn!(
                "Not a valid default layer {}, keyboard supports only {} layers",
                layer_num, self.num_layer
            );
            return;
        }
        let before = self.get_activated_layer();
        if self.behavior.default_layer == layer_num {
            return;
        }
        self.behavior.default_layer = layer_num;
        let after = self.get_activated_layer();
        // With no layer key held, the activated layer follows the default; a
        // held layer masks the effective change. Split transport still needs
        // a wakeup because the default and active bitmap changed.
        if before != after {
            self.publish_layer_change();
        } else {
            #[cfg(feature = "split")]
            {
                crate::split::update_layer_state(self.split_layer_state());
                publish_event(LayerChangeEvent::new(after));
            }
        }
    }

    fn get_action_at(&self, source: KeyboardEventSource, layer_num: usize) -> KeyAction {
        match source {
            KeyboardEventSource::Key(key_pos) => {
                let row = key_pos.row as usize;
                let col = key_pos.col as usize;
                if row >= self.row || col >= self.col || layer_num >= self.num_layer {
                    // Positions may come from remote split peers; never panic on them.
                    warn!("Key position ({}, {}) out of range on layer {}", row, col, layer_num);
                    return KeyAction::No;
                }
                self.layers[self.layer_index(layer_num, row, col)]
            }
            KeyboardEventSource::RotaryEncoder(encoder_pos) => {
                if encoder_pos.direction != Direction::None {
                    let idx = self.encoder_index(layer_num, encoder_pos.id as usize);
                    if let Some(encoder_action) = self.encoders.get(idx) {
                        return match encoder_pos.direction {
                            Direction::Clockwise => encoder_action.clockwise,
                            Direction::CounterClockwise => encoder_action.counter_clockwise,
                            Direction::None => KeyAction::No,
                        };
                    }
                }
                KeyAction::No
            }
            KeyboardEventSource::Touch(touch_pos) => {
                let id = touch_pos.id as usize;
                if id >= self.num_touchpad || layer_num >= self.num_layer {
                    return KeyAction::No;
                }
                self.touchpads[self.touch_index(layer_num, id)].get(touch_pos.gesture)
            }
            KeyboardEventSource::Combo(_)
            | KeyboardEventSource::Macro
            | KeyboardEventSource::Virtual(_)
            | KeyboardEventSource::KeyCode(_) => KeyAction::No,
        }
    }

    fn set_action_at(&mut self, source: KeyboardEventSource, layer_num: usize, action: KeyAction) {
        match source {
            KeyboardEventSource::Key(key_pos) => {
                let row = key_pos.row as usize;
                let col = key_pos.col as usize;
                if row >= self.row || col >= self.col || layer_num >= self.num_layer {
                    warn!("Key position ({}, {}) out of range on layer {}", row, col, layer_num);
                    return;
                }
                let idx = self.layer_index(layer_num, row, col);
                self.layers[idx] = action;
            }
            KeyboardEventSource::RotaryEncoder(encoder_pos) => {
                let idx = self.encoder_index(layer_num, encoder_pos.id as usize);
                if let Some(encoder_action) = self.encoders.get_mut(idx) {
                    match encoder_pos.direction {
                        Direction::Clockwise => encoder_action.clockwise = action,
                        Direction::CounterClockwise => encoder_action.counter_clockwise = action,
                        Direction::None => {}
                    }
                }
            }
            KeyboardEventSource::Touch(_)
            | KeyboardEventSource::Combo(_)
            | KeyboardEventSource::Macro
            | KeyboardEventSource::Virtual(_)
            | KeyboardEventSource::KeyCode(_) => {}
        }
    }

    fn get_action_with_layer_cache(&mut self, event: KeyboardEvent) -> KeyAction {
        if !event.pressed {
            let layer = self.replace_layer_cache(event.source, self.behavior.default_layer);
            return self.get_action_at(event.source, layer as usize);
        }

        for layer_idx in (0..self.num_layer).rev() {
            if self.layer_state[layer_idx] || layer_idx as u8 == self.behavior.default_layer {
                let action = self.get_action_at(event.source, layer_idx);
                if action == KeyAction::Transparent {
                    continue;
                }
                self.replace_layer_cache(event.source, layer_idx as u8);
                return action;
            }
        }

        // Keep release on the same transparent default-layer action as press.
        self.replace_layer_cache(event.source, self.behavior.default_layer);
        KeyAction::No
    }

    fn get_activated_layer(&self) -> u8 {
        for layer_idx in (0..self.num_layer).rev() {
            if self.layer_state[layer_idx] || layer_idx as u8 == self.behavior.default_layer {
                return layer_idx as u8;
            }
        }
        self.behavior.default_layer
    }

    /// The slot remembering which layer a key was pressed on, for sources that have one.
    fn layer_cache_slot(&mut self, source: KeyboardEventSource) -> Option<&mut u8> {
        match source {
            KeyboardEventSource::Key(key_pos) => {
                let ci = self.cache_index(key_pos.row as usize, key_pos.col as usize);
                self.layer_cache.get_mut(ci)
            }
            KeyboardEventSource::RotaryEncoder(encoder_pos) if encoder_pos.direction != Direction::None => {
                let ci = self.encoder_cache_index(encoder_pos.id as usize, encoder_pos.direction as usize);
                self.encoder_layer_cache.get_mut(ci)
            }
            KeyboardEventSource::Touch(touch_pos) => {
                let ci = self.touch_cache_index(touch_pos.id as usize, touch_pos.gesture);
                self.touch_layer_cache.get_mut(ci)
            }
            KeyboardEventSource::RotaryEncoder(_)
            | KeyboardEventSource::Combo(_)
            | KeyboardEventSource::Macro
            | KeyboardEventSource::Virtual(_)
            | KeyboardEventSource::KeyCode(_) => None,
        }
    }

    fn replace_layer_cache(&mut self, source: KeyboardEventSource, layer: u8) -> u8 {
        let default_layer = self.behavior.default_layer;
        self.layer_cache_slot(source)
            .map_or(default_layer, |cache| core::mem::replace(cache, layer))
    }

    fn update_fn_layer_state(&mut self) {
        if self.num_layer > 3 {
            self.layer_state[3] = self.layer_state[1] && self.layer_state[2];
            self.publish_layer_change();
        }
    }

    fn update_tri_layer(&mut self) {
        if let Some(ref tri_layer) = self.behavior.tri_layer {
            self.layer_state[tri_layer[2] as usize] =
                self.layer_state[tri_layer[0] as usize] && self.layer_state[tri_layer[1] as usize];
        }
        self.publish_layer_change();
    }

    /// Switch a layer on or off; `None` toggles it.
    fn set_layer(&mut self, layer_num: u8, active: Option<bool>) {
        let Some(state) = self.layer_state.get_mut(layer_num as usize) else {
            warn!(
                "Not a valid layer {}, keyboard supports only {} layers",
                layer_num, self.num_layer
            );
            return;
        };
        *state = active.unwrap_or(!*state);
        self.update_tri_layer();
    }
}

// Keep `inner` borrows inside sync methods so no borrow crosses an await.

impl<'a> KeyMap<'a> {
    /// Flatten [`KeymapData`] and build the `KeyMap`.
    ///
    /// This is the shared construction logic used by both `new` and `new_from_storage`.
    /// Uses `as_flattened_mut()` / `as_flattened()` (Rust 1.85+, no unsafe).
    fn build<
        const ROW: usize,
        const COL: usize,
        const NUM_LAYER: usize,
        const NUM_ENCODER: usize,
        const NUM_TOUCHPAD: usize,
    >(
        data: &'a mut KeymapData<ROW, COL, NUM_LAYER, NUM_ENCODER, NUM_TOUCHPAD>,
        behavior: &'a mut BehaviorConfig,
        positional_config: &'a PositionalConfig<ROW, COL>,
    ) -> Self {
        let layers = data.keymap.as_mut_slice().as_flattened_mut().as_flattened_mut();
        let encoders = data.encoder_map.as_mut_slice().as_flattened_mut();
        let layer_state = &mut data.layer_state;
        let layer_cache = data.layer_cache.as_mut_slice().as_flattened_mut();
        let encoder_layer_cache = data.encoder_layer_cache.as_mut_slice().as_flattened_mut();
        let touchpads = data.touch_map.as_mut_slice().as_flattened_mut();
        let touch_layer_cache = data.touch_layer_cache.as_mut_slice().as_flattened_mut();
        let hand = positional_config.hand.as_slice().as_flattened();
        #[cfg(feature = "host")]
        let macros = Macros::new(behavior.keyboard_macros, &mut data.macros, data.macros_stored);
        #[cfg(not(feature = "host"))]
        let macros = Macros::new(behavior.keyboard_macros, &mut [], false);

        KeyMap {
            inner: RefCell::new(KeyMapInner {
                row: ROW,
                col: COL,
                num_layer: NUM_LAYER,
                num_encoder: NUM_ENCODER,
                num_touchpad: NUM_TOUCHPAD,
                layers,
                encoders,
                touchpads,
                layer_state,
                layer_cache,
                encoder_layer_cache,
                touch_layer_cache,
                behavior,
                hand,
                mouse_buttons: 0,
                pointing_speed_quarters: 4,
                layout_option: data.layout_option,
                macros,
                #[cfg(feature = "host_lock")]
                matrix_state: MatrixState::new(ROW, COL),
            }),
        }
    }

    /// Generic constructor — const generics stop here.
    pub async fn new<
        const ROW: usize,
        const COL: usize,
        const NUM_LAYER: usize,
        const NUM_ENCODER: usize,
        const NUM_TOUCHPAD: usize,
    >(
        data: &'a mut KeymapData<ROW, COL, NUM_LAYER, NUM_ENCODER, NUM_TOUCHPAD>,
        behavior: &'a mut BehaviorConfig,
        positional_config: &'a PositionalConfig<ROW, COL>,
    ) -> Self {
        fill_vec(&mut behavior.fork.forks);
        fill_vec(&mut behavior.morse.morses);
        Self::build(data, behavior, positional_config)
    }

    #[cfg(all(feature = "storage", feature = "host"))]
    pub async fn new_from_storage<
        F: NorFlash,
        const ROW: usize,
        const COL: usize,
        const NUM_LAYER: usize,
        const NUM_ENCODER: usize,
        const NUM_TOUCHPAD: usize,
    >(
        data: &'a mut KeymapData<ROW, COL, NUM_LAYER, NUM_ENCODER, NUM_TOUCHPAD>,
        storage: Option<&mut Storage<F>>,
        behavior: &'a mut BehaviorConfig,
        positional_config: &'a PositionalConfig<ROW, COL>,
    ) -> Self {
        fill_vec(&mut behavior.fork.forks);
        fill_vec(&mut behavior.morse.morses);

        // Read from storage BEFORE flattening (storage expects typed arrays).
        if let Some(storage) = storage {
            if storage.clear_layout {
                debug!("`clear_layout` is set, rewriting the items the compiled-in layout owns.");
                crate::poll_separately(core::pin::pin!(storage.write_layout(data, behavior))).await;
            } else {
                let read = crate::poll_separately(core::pin::pin!(storage.read_layout(data, behavior))).await;
                if let Err(e) = read {
                    // A flash read error leaves the stored layout intact; only bad content is erased.
                    let read_failed = matches!(e, SSError::Storage { .. });
                    print_storage_error::<F>(e);
                    if !read_failed {
                        error!("Stored layout is unreadable, clearing...");
                        storage.flash.erase_all().await.ok();
                    }
                    reboot_keyboard();
                }
            }
        }

        Self::build(data, behavior, positional_config)
    }

    pub(crate) fn get_action_with_layer_cache(&self, event: KeyboardEvent) -> KeyAction {
        self.inner.borrow_mut().get_action_with_layer_cache(event)
    }

    pub(crate) fn get_action_at(&self, source: KeyboardEventSource, layer: usize) -> KeyAction {
        self.inner.borrow().get_action_at(source, layer)
    }

    /// The layer a held key came from. Combos and macros use the top active layer.
    pub(crate) fn pressed_layer(&self, source: KeyboardEventSource) -> u8 {
        let mut inner = self.inner.borrow_mut();
        match inner.layer_cache_slot(source) {
            Some(layer) => *layer,
            None => inner.get_activated_layer(),
        }
    }

    /// Read the action currently bound to a `(layer, row, col)` position.
    ///
    /// This is the post-storage, post-Vial state — i.e. what the keyboard will
    /// actually emit when that key fires, not the compile-time default. Useful
    /// for accessory displays / status surfaces that want to mirror the live
    /// keymap.
    pub fn action_at_pos(&self, layer: usize, row: u8, col: u8) -> KeyAction {
        self.inner
            .borrow()
            .get_action_at(KeyboardEventSource::key_pos(col, row), layer)
    }

    /// Active layer index (after layer-toggle/momentary updates).
    pub fn active_layer(&self) -> u8 {
        self.inner.borrow().get_activated_layer()
    }

    pub(crate) fn set_action_at(&self, source: KeyboardEventSource, layer: usize, action: KeyAction) {
        self.inner.borrow_mut().set_action_at(source, layer, action);
    }

    pub(crate) fn activate_layer(&self, layer_num: u8) {
        self.inner.borrow_mut().set_layer(layer_num, Some(true));
    }

    pub(crate) fn deactivate_layer(&self, layer_num: u8) {
        self.inner.borrow_mut().set_layer(layer_num, Some(false));
    }

    pub(crate) fn toggle_layer(&self, layer_num: u8) {
        self.inner.borrow_mut().set_layer(layer_num, None);
    }

    /// Activate `layer_num` only if it is currently inactive.
    ///
    /// Returns `true` if this call performed the activation, `false` if the
    /// layer was already active (or the index is out of range). Folds the
    /// "check then activate" sequence into a single borrow so callers can't
    /// accidentally race against other layer mutations.
    pub(crate) fn activate_layer_if_inactive(&self, layer_num: u8) -> bool {
        let mut inner = self.inner.borrow_mut();
        let idx = layer_num as usize;
        if idx >= inner.num_layer || inner.layer_state[idx] {
            return false;
        }
        inner.layer_state[idx] = true;
        inner.update_tri_layer();
        true
    }

    /// Symmetric counterpart to [`Self::activate_layer_if_inactive`]: only
    /// deactivates when the layer is currently active. Skips the
    /// `update_tri_layer` call (which would publish a `LayerChangeEvent`) when
    /// the layer is already inactive, avoiding a redundant event publish.
    pub(crate) fn deactivate_layer_if_active(&self, layer_num: u8) {
        let mut inner = self.inner.borrow_mut();
        let idx = layer_num as usize;
        if idx >= inner.num_layer || !inner.layer_state[idx] {
            return;
        }
        inner.layer_state[idx] = false;
        inner.update_tri_layer();
    }

    pub(crate) fn auto_mouse_layer_config_len(&self) -> usize {
        let inner = self.inner.borrow();
        match &inner.behavior.runtime_auto_mouse_layer {
            Some(configs) => configs.len(),
            None => inner.behavior.auto_mouse_layer.len(),
        }
    }

    pub(crate) fn with_auto_mouse_layer_config<R>(
        &self,
        idx: usize,
        f: impl FnOnce(AutoMouseLayerConfigRef<'_>) -> R,
    ) -> Option<R> {
        let inner = self.inner.borrow();
        if let Some(configs) = &inner.behavior.runtime_auto_mouse_layer {
            let c = configs.get(idx)?;
            Some(f(AutoMouseLayerConfigRef {
                device_id: c.device_id,
                target_layer: c.target_layer,
                timeout: Duration::from_millis(c.timeout_ms as u64),
                threshold: c.threshold.max(1),
                deactivate_on_key: c.deactivate_on_key,
                extra_mouse_keys: c.extra_mouse_keys.as_slice(),
                reset_timeout_on_key: c.reset_timeout_on_key,
            }))
        } else {
            let c = inner.behavior.auto_mouse_layer.get(idx)?;
            Some(f(AutoMouseLayerConfigRef {
                device_id: c.device_id,
                target_layer: c.target_layer,
                timeout: c.timeout,
                threshold: c.threshold.max(1),
                deactivate_on_key: c.deactivate_on_key,
                extra_mouse_keys: c.extra_mouse_keys,
                reset_timeout_on_key: c.reset_timeout_on_key,
            }))
        }
    }

    pub(crate) fn auto_mouse_layer_configs(
        &self,
    ) -> heapless::Vec<rmk_types::auto_mouse::AutoMouseLayerConfig, { crate::MAX_AUTO_MOUSE_LAYERS }> {
        let inner = self.inner.borrow();
        if let Some(configs) = &inner.behavior.runtime_auto_mouse_layer {
            return configs.clone();
        }

        inner
            .behavior
            .auto_mouse_layer
            .iter()
            .map(|config| {
                let extra_mouse_keys = config.extra_mouse_keys.iter().copied().collect();
                rmk_types::auto_mouse::AutoMouseLayerConfig {
                    device_id: config.device_id,
                    target_layer: config.target_layer,
                    timeout_ms: config.timeout.as_millis() as u32,
                    threshold: config.threshold,
                    deactivate_on_key: config.deactivate_on_key,
                    extra_mouse_keys,
                    reset_timeout_on_key: config.reset_timeout_on_key,
                }
            })
            .collect()
    }

    pub(crate) fn set_auto_mouse_layer_configs(
        &self,
        configs: heapless::Vec<rmk_types::auto_mouse::AutoMouseLayerConfig, { crate::MAX_AUTO_MOUSE_LAYERS }>,
    ) {
        self.inner.borrow_mut().behavior.runtime_auto_mouse_layer = Some(configs);
    }

    /// Whether `layer_num` is set in the layer mask.
    ///
    /// Unlike [`Self::active_layer`] (which returns only the topmost), this
    /// reports each layer individually.
    pub(crate) fn is_layer_active(&self, layer_num: u8) -> bool {
        let inner = self.inner.borrow();
        let idx = layer_num as usize;
        idx < inner.num_layer && inner.layer_state[idx]
    }

    pub(crate) fn num_layer(&self) -> usize {
        self.inner.borrow().num_layer
    }

    pub(crate) fn get_activated_layer(&self) -> u8 {
        self.inner.borrow().get_activated_layer()
    }

    pub(crate) fn get_default_layer(&self) -> u8 {
        self.inner.borrow().get_default_layer()
    }

    pub(crate) fn set_default_layer(&self, layer_num: u8) {
        self.inner.borrow_mut().set_default_layer(layer_num);
    }

    pub(crate) fn layout_option(&self) -> u32 {
        self.inner.borrow().layout_option
    }

    pub(crate) fn set_layout_option(&self, layout_option: u32) {
        self.inner.borrow_mut().layout_option = layout_option;
    }

    /// The behavior config as one storage item; taken after a RAM change so the
    /// next writer's snapshot includes it.
    #[cfg(feature = "storage")]
    pub(crate) fn behavior_snapshot(&self) -> crate::storage::BehaviorConfig {
        (&*self.inner.borrow().behavior).into()
    }

    pub(crate) fn update_fn_layer_state(&self) {
        self.inner.borrow_mut().update_fn_layer_state();
    }

    pub(crate) fn get_keymap_config(&self) -> (usize, usize, usize) {
        self.inner.borrow().get_keymap_config()
    }

    pub(crate) fn hand_at(&self, row: usize, col: usize) -> Hand {
        let inner = self.inner.borrow();
        let idx = inner.cache_index(row, col);
        if idx < inner.hand.len() {
            inner.hand[idx]
        } else {
            Hand::Unknown
        }
    }

    pub(crate) fn combo_timeout(&self) -> Duration {
        self.inner.borrow().behavior.combo.timeout
    }

    pub(crate) fn tri_layer(&self) -> Option<[u8; 3]> {
        self.inner.borrow().behavior.tri_layer
    }

    pub(crate) fn combo_prior_idle_time(&self) -> Option<Duration> {
        self.inner.borrow().behavior.combo.prior_idle_time
    }

    pub(crate) fn one_shot_timeout(&self) -> Duration {
        self.inner.borrow().behavior.one_shot.timeout
    }

    pub(crate) fn one_shot_modifiers_config(&self) -> OneShotModifiersConfig {
        self.inner.borrow().behavior.one_shot_modifiers
    }

    pub(crate) fn tap_interval(&self) -> u16 {
        self.inner.borrow().behavior.tap.tap_interval
    }

    pub(crate) fn tap_capslock_interval(&self) -> u16 {
        self.inner.borrow().behavior.tap.tap_capslock_interval
    }

    pub(crate) fn morse_enable_flow_tap(&self) -> bool {
        self.inner.borrow().behavior.morse.enable_flow_tap
    }

    pub(crate) fn morse_prior_idle_time(&self) -> Duration {
        self.inner.borrow().behavior.morse.prior_idle_time
    }

    pub(crate) fn morse_default_profile(&self) -> MorseProfile {
        self.inner.borrow().behavior.morse.default_profile
    }

    /// The mode of a key whose own profile sets none. A default profile that
    /// sets none either means PermissiveHold: it resolves on the other key's
    /// release rather than only on the hold timeout, which is what ZMK's
    /// `balanced` and QMK's permissive hold do.
    pub(crate) fn morse_default_mode(&self) -> rmk_types::morse::MorseMode {
        self.morse_default_profile()
            .mode()
            .unwrap_or(rmk_types::morse::MorseMode::PermissiveHold)
    }

    /// Resolve a per-key morse profile by its table index: the table entry if
    /// present, otherwise the user-configured default profile. Fields left
    /// `None` by the resolved profile are still filled in per-field by the
    /// callers (default profile, then hardcoded fallbacks).
    pub(crate) fn morse_profile(&self, idx: u8) -> MorseProfile {
        let inner = self.inner.borrow();
        let morse = &inner.behavior.morse;
        let idx = idx as usize;
        match (morse.profile_names.get(idx), morse.profiles.get(idx)) {
            (Some(name), Some(profile)) if !name.is_empty() => *profile,
            (None, Some(profile)) if morse.profile_names.is_empty() => *profile,
            _ => morse.default_profile,
        }
    }

    /// Whether the key at `(row, col)` is allowed to trigger the hold of the tap-hold key
    /// using morse profile `idx`.
    ///
    /// Returns `None` when that profile configures no `hold_trigger_key_positions`, which is
    /// how callers tell "no positional restriction" apart from "restricted, and this position
    /// is not in the list".
    pub(crate) fn hold_trigger_allows(&self, idx: u8, row: u8, col: u8) -> Option<bool> {
        let inner = self.inner.borrow();
        let entries = &inner.behavior.morse.hold_trigger_positions;

        // The default profile's list only applies to keys with no list of their own, so which
        // key the scan below reads is settled once, up front, rather than per entry.
        let key = if entries.iter().any(|(p, _, _)| *p == idx) {
            idx
        } else {
            HOLD_TRIGGER_DEFAULT_PROFILE
        };

        // A profile with no entry is unrestricted, so "restricted" and "allowed" both fall out
        // of the same scan.
        let mut restricted = false;
        for (profile, r, c) in entries {
            if *profile != key {
                continue;
            }
            restricted = true;
            if (*r, *c) == (row, col) {
                return Some(true);
            }
        }

        restricted.then_some(false)
    }

    pub(crate) fn unicode_codepoint(&self, idx: u16) -> Option<u32> {
        self.inner
            .borrow()
            .behavior
            .unicode
            .codepoints
            .get(idx as usize)
            .copied()
    }

    pub(crate) fn unicode_mode(&self) -> UnicodeMode {
        self.inner.borrow().behavior.unicode.mode
    }

    /// Advance the unicode input mode and report the mode now in effect.
    pub(crate) fn cycle_unicode_mode(&self) -> UnicodeMode {
        let mut inner = self.inner.borrow_mut();
        inner.behavior.unicode.mode = inner.behavior.unicode.mode.next();
        inner.behavior.unicode.mode
    }

    /// The profile set on a tap-hold or morse key itself, if it has one.
    /// Fields it leaves unset come from the default profile.
    pub(crate) fn key_morse_profile(&self, key_action: &KeyAction) -> Option<MorseProfile> {
        match key_action {
            KeyAction::TapHold(_, _, idx) => Some(self.morse_profile(*idx)),
            KeyAction::Morse(idx) => {
                self.inner.borrow().behavior.morse.morses.get(*idx as usize).map(|morse| morse.profile)
            }
            _ => None,
        }
    }

    pub(crate) fn mouse_key_config(&self) -> MouseKeyConfig {
        self.inner.borrow().behavior.mouse_key
    }

    pub(crate) fn mouse_layer_scale(&self) -> Option<MouseLayerScaleConfig> {
        let inner = self.inner.borrow();
        let active_layer = inner.get_activated_layer();
        inner
            .behavior
            .mouse_layer_scale
            .iter()
            .find(|config| config.layer == active_layer)
            .copied()
    }

    pub(crate) fn forks_is_empty(&self) -> bool {
        // `fill_vec` pads `forks` to `MAX_FORKS` with `Fork::empty()`, so `.is_empty()` is always false.
        self.inner
            .borrow()
            .behavior
            .fork
            .forks
            .iter()
            .all(|fork| *fork == Fork::empty())
    }

    pub(crate) fn morses_len(&self) -> usize {
        self.inner.borrow().behavior.morse.morses.len()
    }

    /// Addressable morse profile slots. Slots past the ones `keyboard.toml`
    /// named are still writable, so this is the table's capacity rather than
    /// the number of profiles configured at build time.
    pub(crate) fn morse_profiles_capacity(&self) -> usize {
        self.inner.borrow().behavior.morse.profiles.capacity()
    }

    pub(crate) fn morse_profile_name(&self, idx: u8) -> Option<MorseProfileName> {
        self.inner
            .borrow()
            .behavior
            .morse
            .profile_names
            .get(idx as usize)
            .filter(|name| !name.is_empty())
            .cloned()
    }

    /// Replace the profile at `idx`, growing the table to reach it. Returns
    /// `false` for an index past the table's capacity, leaving it untouched.
    /// Slots skipped over are left unset, which resolves per-field to the
    /// default profile exactly as an absent entry did.
    pub(crate) fn set_morse_profile(&self, idx: u8, profile: MorseProfile) -> bool {
        let name = self.morse_profile_name(idx).unwrap_or_else(|| {
            let mut name = MorseProfileName::new();
            write!(name, "profile_{idx:03}").expect("generated profile name fits");
            name
        });
        self.set_named_morse_profile(idx, name, profile)
    }

    pub(crate) fn set_named_morse_profile(&self, idx: u8, name: MorseProfileName, profile: MorseProfile) -> bool {
        let mut inner = self.inner.borrow_mut();
        let morse = &mut inner.behavior.morse;
        let idx = idx as usize;
        if idx >= morse.profiles.capacity() || name.is_empty() {
            return false;
        }
        if idx >= morse.profiles.len() {
            morse.profiles.resize(idx + 1, MorseProfile::default()).ok();
        }
        if idx >= morse.profile_names.len() {
            morse.profile_names.resize(idx + 1, MorseProfileName::new()).ok();
        }
        morse.profiles[idx] = profile;
        morse.profile_names[idx] = name;
        true
    }

    pub(crate) fn delete_morse_profile(&self, idx: u8) -> bool {
        let mut inner = self.inner.borrow_mut();
        let morse = &mut inner.behavior.morse;
        let idx = idx as usize;
        if idx >= morse.profiles.capacity() {
            return false;
        }
        if let Some(profile) = morse.profiles.get_mut(idx) {
            *profile = MorseProfile::default();
        }
        if let Some(name) = morse.profile_names.get_mut(idx) {
            name.clear();
        }
        morse
            .hold_trigger_positions
            .retain(|(profile, _, _)| *profile != idx as u8);
        true
    }

    pub(crate) fn set_combo_timeout(&self, timeout: Duration) {
        self.inner.borrow_mut().behavior.combo.timeout = timeout;
    }

    pub(crate) fn set_tri_layer(&self, tri_layer: Option<[u8; 3]>) {
        self.inner.borrow_mut().behavior.tri_layer = tri_layer;
    }

    pub(crate) fn set_combo_prior_idle_time(&self, time: Option<Duration>) {
        self.inner.borrow_mut().behavior.combo.prior_idle_time = time;
    }

    pub(crate) fn set_one_shot_modifiers_config(&self, config: OneShotModifiersConfig) {
        self.inner.borrow_mut().behavior.one_shot_modifiers = config;
    }

    pub(crate) fn set_morse_enable_flow_tap(&self, enabled: bool) {
        self.inner.borrow_mut().behavior.morse.enable_flow_tap = enabled;
    }

    pub(crate) fn set_one_shot_timeout(&self, timeout: Duration) {
        self.inner.borrow_mut().behavior.one_shot.timeout = timeout;
    }

    pub(crate) fn set_tap_interval(&self, interval: u16) {
        self.inner.borrow_mut().behavior.tap.tap_interval = interval;
    }

    pub(crate) fn set_tap_capslock_interval(&self, interval: u16) {
        self.inner.borrow_mut().behavior.tap.tap_capslock_interval = interval;
    }

    pub(crate) fn set_morse_default_profile(&self, profile: MorseProfile) {
        self.inner.borrow_mut().behavior.morse.default_profile = profile;
    }

    pub(crate) fn set_morse_prior_idle_time(&self, time: Duration) {
        self.inner.borrow_mut().behavior.morse.prior_idle_time = time;
    }

    pub(crate) fn morse_hold_trigger_positions(&self) -> HoldTriggerPositions {
        self.inner.borrow().behavior.morse.hold_trigger_positions.clone()
    }

    pub(crate) fn set_morse_hold_trigger_positions(&self, positions: HoldTriggerPositions) {
        self.inner.borrow_mut().behavior.morse.hold_trigger_positions = positions;
    }

    pub(crate) fn get_morse(&self, idx: usize) -> Option<Morse> {
        self.inner.borrow().behavior.morse.morses.get(idx).cloned()
    }

    pub(crate) fn with_morse_mut<R>(&self, idx: usize, f: impl FnOnce(&mut Morse) -> R) -> Option<R> {
        self.inner.borrow_mut().behavior.morse.morses.get_mut(idx).map(f)
    }

    pub(crate) fn with_forks<R>(&self, f: impl FnOnce(&[Fork]) -> R) -> R {
        let inner = self.inner.borrow();
        f(&inner.behavior.fork.forks)
    }

    pub(crate) fn with_forks_mut<R>(&self, f: impl FnOnce(&mut [Fork]) -> R) -> R {
        let mut inner = self.inner.borrow_mut();
        f(&mut inner.behavior.fork.forks)
    }

    pub(crate) fn with_combos<R>(&self, f: impl FnOnce(&[Option<Combo>]) -> R) -> R {
        let inner = self.inner.borrow();
        f(&inner.behavior.combo.combos)
    }

    pub(crate) fn with_combos_mut<R>(&self, f: impl FnOnce(&mut [Option<Combo>]) -> R) -> R {
        let mut inner = self.inner.borrow_mut();
        f(&mut inner.behavior.combo.combos)
    }

    pub(crate) fn macros<R>(&self, f: impl FnOnce(&mut Macros<'a>) -> R) -> R {
        f(&mut self.inner.borrow_mut().macros)
    }

    pub(crate) fn mouse_buttons(&self) -> u8 {
        self.inner.borrow().mouse_buttons
    }

    pub(crate) fn pointing_speed_quarters(&self) -> u8 {
        self.inner.borrow().pointing_speed_quarters
    }

    pub(crate) fn set_mouse_state(&self, buttons: u8, pointing_speed_quarters: u8) {
        let mut inner = self.inner.borrow_mut();
        inner.mouse_buttons = buttons;
        inner.pointing_speed_quarters = pointing_speed_quarters;
    }

    pub(crate) fn get_action_by_flat_index(&self, index: usize) -> KeyAction {
        let inner = self.inner.borrow();
        if index < inner.layers.len() {
            inner.layers[index]
        } else {
            KeyAction::No
        }
    }

    pub(crate) fn num_encoders(&self) -> usize {
        self.inner.borrow().num_encoder
    }

    pub(crate) fn get_encoder_action(&self, layer: usize, id: usize) -> Option<EncoderAction> {
        let inner = self.inner.borrow();
        let idx = inner.encoder_index(layer, id);
        inner.encoders.get(idx).copied()
    }

    pub(crate) fn set_encoder_direction(
        &self,
        layer: usize,
        id: usize,
        clockwise: bool,
        action: KeyAction,
    ) -> Option<EncoderAction> {
        let mut inner = self.inner.borrow_mut();
        let idx = inner.encoder_index(layer, id);
        if let Some(encoder_action) = inner.encoders.get_mut(idx) {
            if clockwise {
                encoder_action.clockwise = action;
            } else {
                encoder_action.counter_clockwise = action;
            }
            return Some(*encoder_action);
        }
        None
    }

    /// Write both directions of an encoder under one borrow. Returns `false`
    /// if the slot is out of range.
    pub(crate) fn set_encoder(&self, layer: usize, id: usize, action: EncoderAction) -> bool {
        let mut inner = self.inner.borrow_mut();
        let idx = inner.encoder_index(layer, id);
        if let Some(slot) = inner.encoders.get_mut(idx) {
            *slot = action;
            return true;
        }
        false
    }

    #[cfg(feature = "host_lock")]
    pub(crate) fn update_matrix_state(&self, event: &KeyboardEvent) {
        self.inner.borrow_mut().matrix_state.update(event);
    }

    #[cfg(feature = "host_lock")]
    pub(crate) fn read_matrix_state(&self, target: &mut [u8]) {
        self.inner.borrow().matrix_state.read_all(target);
    }

    #[cfg(feature = "host_lock")]
    pub(crate) fn read_matrix_key(&self, row: u8, col: u8) -> bool {
        self.inner.borrow().matrix_state.read(row, col)
    }
}

#[cfg(test)]
mod test {
    use crate::event::{LayerChangeEvent, SubscribableEvent};
    use crate::k;

    #[test]
    fn is_layer_active_reports_individual_layer_state() {
        use crate::config::{BehaviorConfig, PositionalConfig};
        use crate::keymap::{KeyMap, KeymapData};

        let mut data = KeymapData::<1, 1, 4>::new([[[k!(A)]], [[k!(B)]], [[k!(C)]], [[k!(D)]]]);
        let mut behavior = BehaviorConfig::default();
        let positional = PositionalConfig::<1, 1>::default();
        let keymap = KeyMap::build(&mut data, &mut behavior, &positional);

        // Layer 0 is the default but not explicitly set in the mask.
        assert!(!keymap.is_layer_active(0));
        assert!(!keymap.is_layer_active(3));
        // Out-of-range returns false (no panic).
        assert!(!keymap.is_layer_active(99));

        assert!(keymap.activate_layer_if_inactive(2));
        assert!(keymap.is_layer_active(2));
        assert!(!keymap.is_layer_active(1));
        assert!(!keymap.is_layer_active(3));
        assert!(!keymap.activate_layer_if_inactive(2));

        keymap.deactivate_layer_if_active(2);
        assert!(!keymap.is_layer_active(2));
        keymap.deactivate_layer_if_active(2);
        assert!(!keymap.is_layer_active(2));

        // Mirrors the auto-mouse Either3::Third guard.
        assert!(keymap.activate_layer_if_inactive(2));
        let self_activated = true;
        assert!(!(self_activated && !keymap.is_layer_active(2)));
        keymap.deactivate_layer_if_active(2);
        assert!(self_activated && !keymap.is_layer_active(2));
    }

    #[test]
    fn out_of_range_positions_do_not_panic_or_wrap() {
        use rmk_types::action::KeyAction;

        use crate::config::{BehaviorConfig, PositionalConfig};
        use crate::event::KeyboardEventSource;
        use crate::keymap::{KeyMap, KeymapData};

        // One key per layer: layer 0 holds A, layer 1 holds B.
        let mut data = KeymapData::<1, 1, 2>::new([[[k!(A)]], [[k!(B)]]]);
        let mut behavior = BehaviorConfig::default();
        let positional = PositionalConfig::<1, 1>::default();
        let keymap = KeyMap::build(&mut data, &mut behavior, &positional);

        // Positive control: a valid position resolves normally.
        assert_eq!(keymap.get_action_at(KeyboardEventSource::key_pos(0, 0), 0), k!(A));

        // Out-of-range col and layer read as No instead of panicking.
        assert_eq!(
            keymap.get_action_at(KeyboardEventSource::key_pos(1, 0), 0),
            KeyAction::No
        );
        assert_eq!(
            keymap.get_action_at(KeyboardEventSource::key_pos(0, 0), 2),
            KeyAction::No
        );

        // Out-of-range row: the flat index would wrap into layer 1's [0][0],
        // which holds B. The bounds check must return No, not the wrapped action.
        assert_eq!(
            keymap.get_action_at(KeyboardEventSource::key_pos(0, 1), 0),
            KeyAction::No
        );

        // Out-of-range writes are dropped without panicking or corrupting
        // the wrapped slot.
        keymap.set_action_at(KeyboardEventSource::key_pos(0, 1), 0, k!(C));
        assert_eq!(keymap.get_action_at(KeyboardEventSource::key_pos(0, 0), 1), k!(B));
    }

    #[test]
    fn out_of_range_events_do_not_panic_in_layer_cache() {
        use rmk_types::action::KeyAction;

        use crate::config::{BehaviorConfig, PositionalConfig};
        use crate::event::KeyboardEvent;
        use crate::keymap::{KeyMap, KeymapData};

        // One key per layer: layer 0 holds A, layer 1 holds B.
        let mut data = KeymapData::<1, 1, 2>::new([[[k!(A)]], [[k!(B)]]]);
        let mut behavior = BehaviorConfig::default();
        let positional = PositionalConfig::<1, 1>::default();
        let keymap = KeyMap::build(&mut data, &mut behavior, &positional);

        // Press and release at an out-of-range col: the flat cache index would
        // be out of bounds. Both directions must resolve to No without panicking.
        assert_eq!(
            keymap.get_action_with_layer_cache(KeyboardEvent::key(0, 1, true)),
            KeyAction::No
        );
        assert_eq!(
            keymap.get_action_with_layer_cache(KeyboardEvent::key(0, 1, false)),
            KeyAction::No
        );

        // The cache entry for the valid position is untouched by the
        // out-of-range events.
        assert_eq!(
            keymap.get_action_with_layer_cache(KeyboardEvent::key(0, 0, true)),
            k!(A)
        );
        assert_eq!(
            keymap.get_action_with_layer_cache(KeyboardEvent::key(0, 0, false)),
            k!(A)
        );
    }

    #[test]
    fn changing_default_layer_publishes_layer_change() {
        use crate::config::{BehaviorConfig, PositionalConfig};
        use crate::keymap::{KeyMap, KeymapData};

        let mut data = KeymapData::<1, 1, 2>::new([[[k!(A)]], [[k!(B)]]]);
        let mut behavior = BehaviorConfig::default();
        let positional = PositionalConfig::<1, 1>::default();
        let keymap = KeyMap::build(&mut data, &mut behavior, &positional);
        let mut subscriber = LayerChangeEvent::subscriber();

        keymap.set_default_layer(1);

        assert_eq!(subscriber.try_next_message_pure(), Some(LayerChangeEvent::new(1)));
    }

    #[cfg(feature = "split")]
    #[test]
    fn split_layer_state_tracks_the_complete_active_set() {
        use crate::config::{BehaviorConfig, PositionalConfig};
        use crate::keymap::{KeyMap, KeymapData};

        let mut data = KeymapData::<1, 1, 4>::new([[[k!(A)]], [[k!(B)]], [[k!(C)]], [[k!(D)]]]);
        let mut behavior = BehaviorConfig::default();
        let positional = PositionalConfig::<1, 1>::default();
        let keymap = KeyMap::build(&mut data, &mut behavior, &positional);

        assert_eq!(
            crate::split::current_layer_state(),
            crate::split::SplitLayerState::new(0, 0, 1)
        );

        assert!(keymap.activate_layer_if_inactive(2));
        assert_eq!(
            crate::split::current_layer_state(),
            crate::split::SplitLayerState::new(2, 0, 0b101)
        );

        // A lower default is masked by the held layer, so the legacy
        // effective-layer event does not fire. The split snapshot must still
        // carry the changed default and active bitmap.
        keymap.set_default_layer(1);
        assert_eq!(
            crate::split::current_layer_state(),
            crate::split::SplitLayerState::new(2, 1, 0b110)
        );

        keymap.deactivate_layer_if_active(2);
        assert_eq!(
            crate::split::current_layer_state(),
            crate::split::SplitLayerState::new(1, 1, 0b010)
        );
    }

    #[test]
    fn init_in_place_matches_new_with_encoder() {
        use crate::keymap::KeymapData;

        let keys = [[[k!(A), k!(B)]], [[k!(C), k!(D)]]];
        let encoders = [[crate::encoder!(k!(E), k!(F))], [crate::encoder!(k!(G), k!(H))]];
        let mut slot = core::mem::MaybeUninit::uninit();
        let in_place = KeymapData::init_in_place(&mut slot, &keys, &encoders);
        let direct = KeymapData::new_with_encoder(keys, encoders);
        assert_eq!(in_place.keymap, direct.keymap);
        assert_eq!(in_place.encoder_map, direct.encoder_map);
        assert_eq!(in_place.layer_state, direct.layer_state);
        assert_eq!(in_place.layer_cache, direct.layer_cache);
        assert_eq!(in_place.encoder_layer_cache, direct.encoder_layer_cache);
        assert_eq!(in_place.layout_option, direct.layout_option);

        let empty_encoders: [[rmk_types::action::EncoderAction; 0]; 2] = [[], []];
        let mut slot0 = core::mem::MaybeUninit::uninit();
        let in_place0 = KeymapData::init_in_place(&mut slot0, &keys, &empty_encoders);
        assert_eq!(in_place0.keymap, keys);
    }
}
