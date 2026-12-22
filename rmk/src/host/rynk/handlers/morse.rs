//! Morse handlers.

use rmk_types::constants::MAX_MORSE_PROFILES;
use rmk_types::morse::{Morse, MorseProfile};
use rmk_types::protocol::rynk::command::{
    DeleteMorseProfile, GetMorse, GetMorseBulk, GetMorseHoldTriggerPositions, GetMorseProfile, GetMorseProfileBulk,
    GetMorseProfileCount, GetMorseProfileState, SetMorse, SetMorseBulk, SetMorseHoldTriggerPositions, SetMorseProfile,
    SetMorseProfileBulk, SetMorseProfileEntry,
};
use rmk_types::protocol::rynk::{
    GetMorseBulkRequest, GetMorseProfileBulkRequest, GetMorseProfileStateRequest, MorseHoldTriggerPositionState,
    MorseProfileState, RynkError, RynkMessage, SetMorseHoldTriggerPositionsRequest, SetMorseProfileEntryRequest,
    SetMorseProfileRequest, SetMorseRequest, bulk_item_capacity,
};

use super::super::RynkService;
use super::bulk::{bulk_page, take_bulk, take_element};
use super::{Handle, HandleBulk, HandleSync};

impl HandleSync<GetMorse> for RynkService<'_> {
    fn handle_sync(&self, idx: u8) -> Result<Morse, RynkError> {
        self.ctx.get_morse(idx).ok_or(RynkError::Invalid)
    }
}

impl Handle<SetMorse> for RynkService<'_> {
    async fn handle(&self, r: SetMorseRequest) -> Result<(), RynkError> {
        if (r.index as usize) >= self.ctx.morses_len() {
            return Err(RynkError::Invalid);
        }
        self.ctx
            .update_morse(r.index, |m| *m = r.config)
            .await
            .or(Err(RynkError::StorageFault))
    }
}

impl HandleBulk<GetMorseBulk> for RynkService<'_> {
    async fn handle_bulk(&self, msg: &mut RynkMessage<'_>) -> Result<(), RynkError> {
        let req = msg.decode_request::<GetMorseBulkRequest>()?;
        let cap = bulk_item_capacity(msg.capacity());
        let page = bulk_page(req.start_index as usize, cap, self.ctx.morses_len())?;
        msg.encode_bulk(page.map(|idx| self.ctx.get_morse(idx as u8).unwrap_or_default()))
    }
}

impl HandleBulk<SetMorseBulk> for RynkService<'_> {
    async fn handle_bulk(&self, msg: &mut RynkMessage<'_>) -> Result<(), RynkError> {
        let mut cursor = msg.payload();
        let start_index = take_element::<u8>(&mut cursor)? as usize;
        for (idx, config) in take_bulk::<Morse>(&mut cursor, start_index, self.ctx.morses_len())? {
            self.ctx
                .update_morse(idx as u8, |m| *m = config)
                .await
                .or(Err(RynkError::StorageFault))?;
        }
        msg.encode_response(&())
    }
}

impl HandleSync<GetMorseHoldTriggerPositions> for RynkService<'_> {
    fn handle_sync(&self, _: ()) -> Result<MorseHoldTriggerPositionState, RynkError> {
        Ok(self.ctx.morse_hold_trigger_positions())
    }
}

impl Handle<SetMorseHoldTriggerPositions> for RynkService<'_> {
    async fn handle(&self, request: SetMorseHoldTriggerPositionsRequest) -> Result<(), RynkError> {
        let (rows, cols, _) = self.ctx.keymap_dimensions();
        if request.positions.iter().any(|position| {
            (position.profile != u8::MAX && position.profile as usize >= MAX_MORSE_PROFILES)
                || position.row as usize >= rows
                || position.col as usize >= cols
        }) {
            return Err(RynkError::Invalid);
        }
        self.ctx
            .set_morse_hold_trigger_positions(request)
            .await
            .or(Err(RynkError::StorageFault))
    }
}

impl HandleSync<GetMorseProfileCount> for RynkService<'_> {
    fn handle_sync(&self, _: ()) -> Result<u8, RynkError> {
        Ok(self.ctx.morse_profiles_capacity() as u8)
    }
}

impl HandleSync<GetMorseProfile> for RynkService<'_> {
    fn handle_sync(&self, idx: u8) -> Result<MorseProfile, RynkError> {
        self.ctx.get_morse_profile(idx).ok_or(RynkError::Invalid)
    }
}

impl Handle<SetMorseProfile> for RynkService<'_> {
    async fn handle(&self, r: SetMorseProfileRequest) -> Result<(), RynkError> {
        match self.ctx.set_morse_profile(r.index, r.profile).await {
            Ok(true) => Ok(()),
            Ok(false) => Err(RynkError::Invalid),
            Err(()) => Err(RynkError::StorageFault),
        }
    }
}

impl HandleBulk<GetMorseProfileBulk> for RynkService<'_> {
    async fn handle_bulk(&self, msg: &mut RynkMessage<'_>) -> Result<(), RynkError> {
        let req = msg.decode_request::<GetMorseProfileBulkRequest>()?;
        let cap = bulk_item_capacity(msg.capacity());
        let page = bulk_page(req.start_index as usize, cap, self.ctx.morse_profiles_capacity())?;
        msg.encode_bulk(page.map(|idx| self.ctx.get_morse_profile(idx as u8).unwrap_or_default()))
    }
}

impl HandleBulk<SetMorseProfileBulk> for RynkService<'_> {
    async fn handle_bulk(&self, msg: &mut RynkMessage<'_>) -> Result<(), RynkError> {
        let mut cursor = msg.payload();
        let start_index = take_element::<u8>(&mut cursor)? as usize;
        let total = self.ctx.morse_profiles_capacity();
        for (idx, profile) in take_bulk::<MorseProfile>(&mut cursor, start_index, total)? {
            self.ctx
                .set_morse_profile(idx as u8, profile)
                .await
                .or(Err(RynkError::StorageFault))?;
        }
        msg.encode_response(&())
    }
}

impl HandleSync<GetMorseProfileState> for RynkService<'_> {
    fn handle_sync(&self, request: GetMorseProfileStateRequest) -> Result<MorseProfileState, RynkError> {
        Ok(self.ctx.morse_profile_state(request.offset))
    }
}

impl Handle<SetMorseProfileEntry> for RynkService<'_> {
    async fn handle(&self, request: SetMorseProfileEntryRequest) -> Result<(), RynkError> {
        match self.ctx.set_morse_profile_entry(request).await {
            Ok(true) => Ok(()),
            Ok(false) => Err(RynkError::Invalid),
            Err(()) => Err(RynkError::StorageFault),
        }
    }
}

impl Handle<DeleteMorseProfile> for RynkService<'_> {
    async fn handle(&self, index: u8) -> Result<(), RynkError> {
        match self.ctx.delete_morse_profile(index).await {
            Ok(true) => Ok(()),
            Ok(false) => Err(RynkError::Invalid),
            Err(()) => Err(RynkError::StorageFault),
        }
    }
}
