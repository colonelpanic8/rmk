//! Keymap and encoder handlers (encoder is part of keymap's `0x01xx` Cmd group).

use rmk_types::action::{EncoderAction, KeyAction};
use rmk_types::constants::KEYMAP_SEGMENT_KEYS;
use rmk_types::protocol::rynk::command::{
    GetDefaultLayer, GetEncoderAction, GetKeyAction, GetKeymapBulk, GetLayerMetadata, SetDefaultLayer,
    SetEncoderAction, SetKeyAction, SetKeymapBulk, SetLayerMetadata,
};
use rmk_types::protocol::rynk::{
    GetEncoderRequest, GetKeymapBulkRequest, KeyPosition, LAYER_NAME_MAX_LEN, LayerMetadata, RynkError, RynkMessage,
    SetEncoderRequest, SetKeyRequest, SetLayerMetadataRequest, bulk_key_capacity,
};

use super::super::RynkService;
use super::bulk::{bulk_count, bulk_page, take_bulk, take_element};
use super::{Handle, HandleBulk, HandleSync};

impl HandleSync<GetKeyAction> for RynkService<'_> {
    fn handle_sync(&self, pos: KeyPosition) -> Result<KeyAction, RynkError> {
        self.check_key_position(&pos)?;
        Ok(self.ctx.get_action(pos.layer, pos.row, pos.col))
    }
}

impl Handle<SetKeyAction> for RynkService<'_> {
    async fn handle(&self, set: SetKeyRequest) -> Result<(), RynkError> {
        self.check_key_position(&set.position)?;
        let set_action = self
            .ctx
            .set_action(set.position.layer, set.position.row, set.position.col, set.action);
        self.ctx
            .persist_bounded(1, set_action)
            .await
            .ok_or(RynkError::Busy)?
            .or(Err(RynkError::StorageFault))
    }
}

impl HandleSync<GetDefaultLayer> for RynkService<'_> {
    fn handle_sync(&self, _: ()) -> Result<u8, RynkError> {
        Ok(self.ctx.default_layer())
    }
}

impl Handle<SetDefaultLayer> for RynkService<'_> {
    async fn handle(&self, layer: u8) -> Result<(), RynkError> {
        let (_, _, num_layers) = self.ctx.keymap_dimensions();
        if (layer as usize) >= num_layers {
            return Err(RynkError::Invalid);
        }
        self.ctx.set_default_layer(layer).await.or(Err(RynkError::StorageFault))
    }
}

impl Handle<GetLayerMetadata> for RynkService<'_> {
    async fn handle(&self, layer: u8) -> Result<LayerMetadata, RynkError> {
        self.check_layer(layer)?;
        #[cfg(feature = "storage")]
        if let Some(crate::storage::StorageValue::LayerMetadata(metadata)) =
            crate::storage::read(crate::storage::StorageKey::LayerMetadata(layer))
                .await
                .map_err(|_| RynkError::StorageFault)?
        {
            return Ok(metadata);
        }
        Ok(self.compiled_layer_metadata(layer))
    }
}

impl Handle<SetLayerMetadata> for RynkService<'_> {
    async fn handle(&self, request: SetLayerMetadataRequest) -> Result<(), RynkError> {
        self.check_layer(request.layer)?;
        if request.metadata.occupied == request.metadata.name.is_empty() {
            return Err(RynkError::Invalid);
        }
        #[cfg(feature = "storage")]
        {
            crate::storage::store(crate::storage::StorageItem::LayerMetadata {
                layer: request.layer,
                metadata: request.metadata,
            })
            .await
            .map_err(|_| RynkError::StorageFault)?;
            Ok(())
        }
        #[cfg(not(feature = "storage"))]
        Err(RynkError::Unimplemented)
    }
}

impl HandleSync<GetEncoderAction> for RynkService<'_> {
    fn handle_sync(&self, r: GetEncoderRequest) -> Result<EncoderAction, RynkError> {
        self.check_encoder_bounds(r.layer, r.encoder_id)?;
        self.ctx.get_encoder(r.layer, r.encoder_id).ok_or(RynkError::Invalid)
    }
}

impl Handle<SetEncoderAction> for RynkService<'_> {
    async fn handle(&self, r: SetEncoderRequest) -> Result<(), RynkError> {
        self.check_encoder_bounds(r.layer, r.encoder_id)?;
        self.ctx
            .set_encoder(r.layer, r.encoder_id, r.action)
            .await
            .or(Err(RynkError::StorageFault))
    }
}

impl RynkService<'_> {
    fn check_layer(&self, layer: u8) -> Result<(), RynkError> {
        let (_, _, num_layers) = self.ctx.keymap_dimensions();
        if (layer as usize) >= num_layers {
            Err(RynkError::Invalid)
        } else {
            Ok(())
        }
    }

    fn compiled_layer_metadata(&self, layer: u8) -> LayerMetadata {
        let Some(Some(name)) = self.layer_names.get(layer as usize) else {
            return LayerMetadata::vacant();
        };
        let mut stored = heapless::String::<LAYER_NAME_MAX_LEN>::new();
        for ch in name.chars() {
            if stored.push(ch).is_err() {
                break;
            }
        }
        LayerMetadata {
            occupied: true,
            name: stored,
        }
    }

    /// `Invalid` for a key position outside the live keymap grid. Reads and
    /// writes share these bounds.
    fn check_key_position(&self, pos: &KeyPosition) -> Result<(), RynkError> {
        let (rows, cols, num_layers) = self.ctx.keymap_dimensions();
        if (pos.layer as usize) >= num_layers || (pos.row as usize) >= rows || (pos.col as usize) >= cols {
            return Err(RynkError::Invalid);
        }
        Ok(())
    }

    /// `Invalid` for an out-of-range encoder. Checks `layer` and `encoder_id`
    /// explicitly rather than relying on `get_encoder` returning `None`: the
    /// keymap flat-indexes encoders (`layer * num_encoder + id`), so an
    /// over-range `id` would otherwise alias into another layer's slot.
    fn check_encoder_bounds(&self, layer: u8, encoder_id: u8) -> Result<(), RynkError> {
        let (_, _, num_layers) = self.ctx.keymap_dimensions();
        if (layer as usize) >= num_layers || (encoder_id as usize) >= self.ctx.num_encoders() {
            return Err(RynkError::Invalid);
        }
        Ok(())
    }
}

impl RynkService<'_> {
    /// Validate a bulk keymap start position against the live geometry and
    /// return its flat, row-major, layer-major key index.
    fn keymap_flat_start(&self, layer: u8, start_row: u8, start_col: u8) -> Result<usize, RynkError> {
        self.check_key_position(&KeyPosition {
            layer,
            row: start_row,
            col: start_col,
        })?;
        let (rows, cols, _) = self.ctx.keymap_dimensions();
        Ok((layer as usize * rows + start_row as usize) * cols + start_col as usize)
    }
}

impl HandleBulk<GetKeymapBulk> for RynkService<'_> {
    async fn handle_bulk(&self, msg: &mut RynkMessage<'_>) -> Result<(), RynkError> {
        let req = msg.decode_request::<GetKeymapBulkRequest>()?;
        // From the start key the page reads forward through the flat keymap,
        // crossing row and layer boundaries freely, and stops at the keymap's end.
        let start = self.keymap_flat_start(req.layer, req.start_row, req.start_col)?;
        let (rows, cols, num_layers) = self.ctx.keymap_dimensions();
        let cap = bulk_key_capacity(msg.capacity());
        let page = bulk_page(start, cap, num_layers * rows * cols)?;
        msg.encode_bulk(page.map(|offset| self.ctx.get_action_flat(offset)))
    }
}

impl HandleBulk<SetKeymapBulk> for RynkService<'_> {
    async fn handle_bulk(&self, msg: &mut RynkMessage<'_>) -> Result<(), RynkError> {
        let mut cursor = msg.payload();
        let [layer, start_row, start_col] = take_element::<[u8; 3]>(&mut cursor)?;
        let start = self.keymap_flat_start(layer, start_row, start_col)?;
        let (rows, cols, num_layers) = self.ctx.keymap_dimensions();
        let count = bulk_count(cursor)?;
        let cells = take_bulk::<KeyAction>(&mut cursor, start, num_layers * rows * cols)?;
        // One flash item per row segment: a segment opens at the first cell and at every
        // column that is a multiple of the segment width, which includes each new row.
        let segments = (start..start + count)
            .filter(|offset| *offset == start || offset % cols % KEYMAP_SEGMENT_KEYS == 0)
            .count();
        // Answer `Busy` rather than park this session on a flash queue the
        // storage task may hold for a whole page migration.
        self.ctx
            .persist_bounded(segments, self.ctx.set_actions(start, cells.map(|(_, action)| action)))
            .await
            .ok_or(RynkError::Busy)?
            .or(Err(RynkError::StorageFault))?;
        msg.encode_response(&())
    }
}
