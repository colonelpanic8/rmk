//! Pointing-configuration handlers.

use rmk_types::protocol::rynk::command::{GetPointingCapabilities, GetPointingConfig, SetPointingConfig};
use rmk_types::protocol::rynk::{
    POINTING_MODE_CURSOR_REMAP, POINTING_MODE_KEYPAD, PointingCapabilities, PointingConfig, RynkError, RynkMessage,
};

use super::super::RynkService;
use super::{HandleBulk, HandleSync};
use crate::input_device::pointing_config;

impl HandleSync<GetPointingConfig> for RynkService<'_> {
    fn handle_sync(&self, _: ()) -> Result<PointingConfig, RynkError> {
        Ok(pointing_config::get())
    }
}

impl HandleBulk<SetPointingConfig> for RynkService<'_> {
    async fn handle_bulk(&self, msg: &mut RynkMessage<'_>) -> Result<(), RynkError> {
        let (_, _, layers) = self.ctx.keymap_dimensions();
        pointing_config::replace_encoded(msg.payload(), layers).await?;
        pointing_config::with_current(|cfg| msg.encode_response(cfg))
    }
}

impl HandleSync<GetPointingCapabilities> for RynkService<'_> {
    fn handle_sync(&self, _: ()) -> Result<PointingCapabilities, RynkError> {
        Ok(PointingCapabilities {
            mode_flags: POINTING_MODE_KEYPAD | POINTING_MODE_CURSOR_REMAP,
        })
    }
}
