//! Behavior-config handlers (combo timeout, one-shot timeout, tap intervals,
//! default morse profile, flow-tap window).

use rmk_types::protocol::rynk::command::{
    GetAutoMouseLayerConfigs, GetBehaviorConfig, GetBehaviorOptions, SetAutoMouseLayerConfigs, SetBehaviorConfig,
    SetBehaviorOptions,
};
use rmk_types::protocol::rynk::{
    AutoMouseLayerConfigState, BehaviorConfig, BehaviorOptions, RynkError, SetAutoMouseLayerConfigsRequest,
};

use super::super::RynkService;
use super::{Handle, HandleSync};

impl HandleSync<GetBehaviorConfig> for RynkService<'_> {
    fn handle_sync(&self, _: ()) -> Result<BehaviorConfig, RynkError> {
        Ok(BehaviorConfig {
            combo_timeout_ms: self.ctx.combo_timeout().as_millis() as u16,
            oneshot_timeout_ms: self.ctx.one_shot_timeout().as_millis() as u16,
            tap_interval_ms: self.ctx.tap_interval(),
            tap_capslock_interval_ms: self.ctx.tap_capslock_interval(),
            morse_default_profile: self.ctx.morse_default_profile(),
            morse_prior_idle_time_ms: self.ctx.morse_prior_idle_time().as_millis() as u16,
        })
    }
}

impl Handle<SetBehaviorConfig> for RynkService<'_> {
    async fn handle(&self, cfg: BehaviorConfig) -> Result<(), RynkError> {
        self.ctx.set_behavior_config(cfg).await.or(Err(RynkError::StorageFault))
    }
}

impl HandleSync<GetBehaviorOptions> for RynkService<'_> {
    fn handle_sync(&self, _: ()) -> Result<BehaviorOptions, RynkError> {
        Ok(self.ctx.behavior_options())
    }
}

impl Handle<SetBehaviorOptions> for RynkService<'_> {
    async fn handle(&self, options: BehaviorOptions) -> Result<(), RynkError> {
        match self.ctx.set_behavior_options(options).await {
            Ok(true) => Ok(()),
            Ok(false) => Err(RynkError::Invalid),
            Err(()) => Err(RynkError::StorageFault),
        }
    }
}

impl HandleSync<GetAutoMouseLayerConfigs> for RynkService<'_> {
    fn handle_sync(&self, _: ()) -> Result<AutoMouseLayerConfigState, RynkError> {
        Ok(AutoMouseLayerConfigState {
            capacity: crate::MAX_AUTO_MOUSE_LAYERS as u8,
            configs: self.ctx.auto_mouse_layer_configs(),
        })
    }
}

impl Handle<SetAutoMouseLayerConfigs> for RynkService<'_> {
    async fn handle(&self, request: SetAutoMouseLayerConfigsRequest) -> Result<(), RynkError> {
        match self.ctx.set_auto_mouse_layer_configs(request.configs).await {
            Ok(true) => Ok(()),
            Ok(false) => Err(RynkError::Invalid),
            Err(()) => Err(RynkError::StorageFault),
        }
    }
}
