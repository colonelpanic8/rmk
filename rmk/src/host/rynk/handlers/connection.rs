//! Connection handlers — USB/BLE preferred-transport read, BLE profile management.

use rmk_types::connection::{ConnectionStatus, ConnectionType};
#[cfg(feature = "_ble")]
use rmk_types::protocol::rynk::BleName;
use rmk_types::protocol::rynk::RynkError;
#[cfg(feature = "_ble")]
use rmk_types::protocol::rynk::command::{
    ClearAllBleProfiles, ClearBleProfile, DisconnectBleProfile, GetAutoSwitchTransport, GetBleName,
    SetAutoSwitchTransport, SetBleName, SwitchBleProfile,
};
use rmk_types::protocol::rynk::command::{GetConnectionStatus, GetConnectionType};
#[cfg(all(feature = "_ble", feature = "split"))]
use rmk_types::protocol::rynk::command::{GetSplitCentralLatency, SetSplitCentralLatency};
#[cfg(feature = "split")]
use rmk_types::protocol::rynk::command::{GetSplitTransport, SetSplitTransportForce};
#[cfg(all(feature = "_ble", feature = "split"))]
use rmk_types::protocol::rynk::{SplitCentralLatencyPolicy, SplitCentralLatencyState};
#[cfg(feature = "split")]
use rmk_types::protocol::rynk::{SplitTransportForce, SplitTransportState};

use super::super::RynkService;
#[cfg(feature = "_ble")]
use super::Handle;
use super::HandleSync;

#[cfg(all(feature = "_ble", feature = "split"))]
impl From<crate::split::ble::central::LatencyPolicy> for SplitCentralLatencyPolicy {
    fn from(value: crate::split::ble::central::LatencyPolicy) -> Self {
        Self {
            powered: value.powered,
            battery: value.battery,
            override_latency: value.override_latency,
        }
    }
}

#[cfg(all(feature = "_ble", feature = "split"))]
impl From<SplitCentralLatencyPolicy> for crate::split::ble::central::LatencyPolicy {
    fn from(value: SplitCentralLatencyPolicy) -> Self {
        Self {
            powered: value.powered,
            battery: value.battery,
            override_latency: value.override_latency,
        }
    }
}

#[cfg(all(feature = "_ble", feature = "split"))]
impl From<crate::split::ble::central::LatencyState> for SplitCentralLatencyState {
    fn from(value: crate::split::ble::central::LatencyState) -> Self {
        Self {
            policy: value.policy.into(),
            powered: value.powered,
            effective: value.effective,
        }
    }
}

impl HandleSync<GetConnectionType> for RynkService<'_> {
    fn handle_sync(&self, _: ()) -> Result<ConnectionType, RynkError> {
        Ok(self.ctx.preferred_connection())
    }
}

/// `Cmd::GetConnectionStatus` — the same payload the `ConnectionChange`
/// topic pushes, so a host can recover a missed push.
impl HandleSync<GetConnectionStatus> for RynkService<'_> {
    fn handle_sync(&self, _: ()) -> Result<ConnectionStatus, RynkError> {
        Ok(self.ctx.connection_status())
    }
}

#[cfg(all(feature = "_ble", feature = "split"))]
impl HandleSync<GetSplitCentralLatency> for RynkService<'_> {
    fn handle_sync(&self, _: ()) -> Result<SplitCentralLatencyState, RynkError> {
        Ok(crate::split::ble::central::latency_state().into())
    }
}

#[cfg(all(feature = "_ble", feature = "split"))]
impl HandleSync<SetSplitCentralLatency> for RynkService<'_> {
    fn handle_sync(&self, policy: SplitCentralLatencyPolicy) -> Result<SplitCentralLatencyState, RynkError> {
        crate::split::ble::central::set_latency_policy(policy.into()).map_err(|_| RynkError::Invalid)?;
        Ok(crate::split::ble::central::latency_state().into())
    }
}

/// `Cmd::SwitchBleProfile` — payload is the profile index. `try_send` is
/// used so a host hammering this Cmd while the previous switch is still
/// running observes the queue-full error rather than blocking the
/// dispatch loop.
#[cfg(feature = "_ble")]
impl HandleSync<SwitchBleProfile> for RynkService<'_> {
    fn handle_sync(&self, profile: u8) -> Result<(), RynkError> {
        Self::check_ble_profile(profile)?;
        crate::channel::BLE_PROFILE_CHANNEL
            .try_send(crate::ble::profile::BleProfileAction::Switch(profile))
            .map_err(|_| RynkError::NotReady)
    }
}

/// `Cmd::ClearBleProfile` — disconnects the given profile and wipes its bond
/// without requiring a prior switch.
#[cfg(feature = "_ble")]
impl HandleSync<ClearBleProfile> for RynkService<'_> {
    fn handle_sync(&self, profile: u8) -> Result<(), RynkError> {
        Self::check_ble_profile(profile)?;
        crate::channel::BLE_PROFILE_CHANNEL
            .try_send(crate::ble::profile::BleProfileAction::ClearBond(Some(profile)))
            .map_err(|_| RynkError::NotReady)
    }
}

/// `Cmd::DisconnectBleProfile` — disconnects the given profile and keeps its bond;
/// the selected profile then waits for a new host.
#[cfg(feature = "_ble")]
impl HandleSync<DisconnectBleProfile> for RynkService<'_> {
    fn handle_sync(&self, profile: u8) -> Result<(), RynkError> {
        Self::check_ble_profile(profile)?;
        crate::channel::BLE_PROFILE_CHANNEL
            .try_send(crate::ble::profile::BleProfileAction::Disconnect(profile))
            .map_err(|_| RynkError::NotReady)
    }
}

/// `Cmd::ClearAllBleProfiles` — wipes every host bond while preserving split
/// peripheral and dongle bonds.
#[cfg(feature = "_ble")]
impl HandleSync<ClearAllBleProfiles> for RynkService<'_> {
    fn handle_sync(&self, _: ()) -> Result<(), RynkError> {
        crate::channel::BLE_PROFILE_CHANNEL
            .try_send(crate::ble::profile::BleProfileAction::ClearAllBonds)
            .map_err(|_| RynkError::NotReady)
    }
}

#[cfg(feature = "_ble")]
impl HandleSync<GetBleName> for RynkService<'_> {
    fn handle_sync(&self, _: ()) -> Result<BleName, RynkError> {
        Ok(crate::ble::name::current())
    }
}

#[cfg(feature = "_ble")]
impl Handle<SetBleName> for RynkService<'_> {
    async fn handle(&self, value: BleName) -> Result<(), RynkError> {
        crate::ble::name::set(value.clone()).map_err(|_| RynkError::Invalid)?;
        crate::storage::store(crate::storage::StorageItem::BleName(value))
            .await
            .map_err(|_| RynkError::StorageFault)?;
        Ok(())
    }
}

/// `Cmd::GetAutoSwitchTransport` — whether the cable drives the preference.
#[cfg(feature = "_ble")]
impl HandleSync<GetAutoSwitchTransport> for RynkService<'_> {
    fn handle_sync(&self, _: ()) -> Result<bool, RynkError> {
        Ok(crate::state::auto_switch_transport())
    }
}

/// `Cmd::SetAutoSwitchTransport` — the policy applies from the next plug or
/// unplug, so the current preference is deliberately left where it is.
#[cfg(feature = "_ble")]
impl Handle<SetAutoSwitchTransport> for RynkService<'_> {
    async fn handle(&self, enabled: bool) -> Result<(), RynkError> {
        crate::state::set_auto_switch_transport(enabled);
        crate::storage::store(crate::storage::StorageItem::AutoSwitchTransport(enabled))
            .await
            .map_err(|_| RynkError::StorageFault)?;
        Ok(())
    }
}

#[cfg(feature = "_ble")]
impl RynkService<'_> {
    /// `Invalid` for a profile past the host and dongle profiles.
    fn check_ble_profile(profile: u8) -> Result<(), RynkError> {
        if (profile as usize) >= crate::TOTAL_BLE_PROFILES {
            Err(RynkError::Invalid)
        } else {
            Ok(())
        }
    }
}

#[cfg(feature = "split")]
fn split_transport_state() -> SplitTransportState {
    use crate::split::selector;
    SplitTransportState {
        auto: selector::auto_enabled(),
        forced: match selector::forced_mode() {
            selector::FORCE_WIRED => SplitTransportForce::Wired,
            selector::FORCE_BLE => SplitTransportForce::Ble,
            _ => SplitTransportForce::Auto,
        },
        cable_detected: selector::detected_wired(),
        wired_active: selector::auto_enabled() && selector::wired_selected(),
    }
}

/// `Cmd::GetSplitTransport` — selector snapshot; meaningful only on boards
/// with an automatic split transport (`auto` is false otherwise).
#[cfg(feature = "split")]
impl HandleSync<GetSplitTransport> for RynkService<'_> {
    fn handle_sync(&self, _: ()) -> Result<SplitTransportState, RynkError> {
        Ok(split_transport_state())
    }
}

/// `Cmd::SetSplitTransportForce` — volatile transport force. While a
/// peripheral is connected the force is replicated to it over the split
/// link and the central applies it only once the peripheral acknowledges
/// it, so both halves rendezvous on the forced transport; with no
/// peripheral connected it applies locally at once so a stranded central
/// can still be steered. The echoed state reads the selector immediately
/// and may still show the pre-force selection while the handoff is in
/// flight — poll `GetSplitTransport` for the settled state.
#[cfg(feature = "split")]
impl HandleSync<SetSplitTransportForce> for RynkService<'_> {
    fn handle_sync(&self, force: SplitTransportForce) -> Result<SplitTransportState, RynkError> {
        use crate::split::selector;
        if !selector::auto_enabled() {
            return Err(RynkError::Invalid);
        }
        let mode = match force {
            SplitTransportForce::Auto => selector::FORCE_AUTO,
            SplitTransportForce::Wired => selector::FORCE_WIRED,
            SplitTransportForce::Ble => selector::FORCE_BLE,
        };
        crate::split::request_transport_force(mode);
        Ok(split_transport_state())
    }
}
