//! Macro handlers: one whole macro per request.

use rmk_types::keyboard_macros::Macro;
use rmk_types::protocol::rynk::command::{GetMacro, SetMacro};
use rmk_types::protocol::rynk::{RynkError, RynkMessage, SetMacroRequest};

use super::super::RynkService;
use super::{HandleBulk, HandleSync};
use crate::MAX_MACROS;

impl HandleSync<GetMacro> for RynkService<'_> {
    fn handle_sync(&self, idx: u8) -> Result<Macro, RynkError> {
        if idx as usize >= MAX_MACROS {
            return Err(RynkError::Invalid);
        }
        self.ctx
            .keymap
            .macros(|m| Macro::from_bytes(m.slot(idx)))
            .ok_or(RynkError::StorageFault)
    }
}

impl HandleBulk<SetMacro> for RynkService<'_> {
    async fn handle_bulk(&self, msg: &mut RynkMessage<'_>) -> Result<(), RynkError> {
        #[inline(never)]
        fn decode_and_stage(
            service: &RynkService<'_>,
            msg: &mut RynkMessage<'_>,
        ) -> Result<core::ops::Range<usize>, RynkError> {
            let r = msg.decode_request::<SetMacroRequest>()?;
            if r.index as usize >= MAX_MACROS {
                return Err(RynkError::Invalid);
            }
            #[cfg(feature = "storage")]
            {
                service
                    .ctx
                    .keymap
                    .macros(|m| m.set_slot(r.index, r.macro_ops.as_bytes()))
                    .ok_or(RynkError::Invalid)
            }
            #[cfg(not(feature = "storage"))]
            {
                let _ = service;
                Err(RynkError::Unimplemented)
            }
        }

        let changed = decode_and_stage(self, msg)?;
        #[cfg(feature = "storage")]
        {
            crate::keyboard::macros::persist(self.ctx.keymap, changed)
                .await
                .map_err(|()| RynkError::StorageFault)?;
            msg.encode_response(&())
        }
        #[cfg(not(feature = "storage"))]
        {
            let _ = changed;
            unreachable!()
        }
    }
}
