#[cfg(all(feature = "_ble", feature = "subrating"))]
use bt_hci::cmd::le::LeSetHostFeature;
#[cfg(feature = "_ble")]
use bt_hci::{cmd::le::LeRand, controller::ControllerCmdSync};
use embassy_futures::select::{Either, select};
use embedded_io_async::{Read, Write};
use futures::FutureExt;
#[cfg(feature = "_ble")]
use trouble_host::prelude::*;
#[cfg(all(feature = "_ble", feature = "storage"))]
use {
    super::ble::PeerAddress,
    crate::storage::StorageItem,
};

use super::SplitMessage;
use super::driver::{SplitDriverError, SplitReader, SplitWriter};
#[cfg(feature = "_ble")]
use crate::ble::ExtAdvCmds;
#[cfg(feature = "dfu_split")]
use crate::dfu::{DfuCmd, DfuTarget, SPLIT_RESPONSE_CHANNEL, SplitResponse};
#[cfg(feature = "dfu_split")]
use crate::event::DfuCmdEvent;
#[cfg(feature = "display")]
use crate::event::WpmUpdateEvent;
use crate::event::{
    BatteryStatusEvent, EventSubscriber, KeyboardEvent, LayerChangeEvent, LedIndicatorEvent, PointingEvent,
    SleepStateEvent, SubscribableEvent, publish_event,
};
use crate::split::serial::{HalfDuplexPeripheralDriver, SerialSplitDriver};
use crate::state::update_status;

// Not inlined, so `trouble_host::new`'s by-value temporaries leave the stack before the BLE tasks are polled.
#[cfg(feature = "_ble")]
#[inline(never)]
fn build_peripheral_ble_stack<'a, C: Controller>(
    controller: C,
    resources: &'a mut HostResources<DefaultPacketPool, 1, 0>,
    address: [u8; 6],
) -> Stack<'a, C, DefaultPacketPool> {
    trouble_host::new(controller, resources)
        .set_random_address(Address::random(address))
        .build()
}

/// Run the split peripheral service. On BLE builds this owns the peripheral's
/// whole BLE stack, sized to its single link (the central) — nothing else
/// uses it.
///
/// On serial (`dfu_split`) builds the peripheral also takes its DFU download
/// and boot state partitions so over-the-split-link firmware updates can
/// write to them directly (no global registry).
///
/// # Arguments
///
/// * `id` - (optional) The id of the peripheral
/// * `controller` - (optional) The BLE controller
/// * `address` - (optional) The BLE address of this peripheral
/// * `serial` - (optional) serial port used to send peripheral split message. This argument is enabled only for serial split now
pub async fn run_rmk_split_peripheral<
    #[cfg(all(feature = "_ble", feature = "subrating"))] C: Controller + ExtAdvCmds + ControllerCmdSync<LeRand> + ControllerCmdSync<LeSetHostFeature>,
    #[cfg(all(feature = "_ble", not(feature = "subrating")))] C: Controller + ExtAdvCmds + ControllerCmdSync<LeRand>,
    #[cfg(not(feature = "_ble"))] S: Write + Read,
>(
    #[cfg(feature = "_ble")] id: usize,
    #[cfg(feature = "_ble")] controller: C,
    #[cfg(feature = "_ble")] address: [u8; 6],
    #[cfg(not(feature = "_ble"))] serial: S,
) {
    #[cfg(not(feature = "_ble"))]
    {
        let mut peripheral = SplitPeripheral::new(SerialSplitDriver::new(serial));

        loop {
            peripheral.run().await;
        }
    }

    #[cfg(feature = "_ble")]
    {
        crate::ble::rng::init(&controller).await;
        // One central connection; ATT/SMP/signalling do not need dynamic L2CAP slots.
        let mut resources: HostResources<DefaultPacketPool, 1, 0> = HostResources::new();
        let stack = build_peripheral_ble_stack(controller, &mut resources, address);
        crate::split::ble::peripheral::initialize_nrf_ble_split_peripheral_and_run(id, &stack).await;
    }
}

/// Run a split peripheral over serial even when the keyboard also enables BLE
/// for host communication.
pub async fn run_rmk_split_peripheral_serial<S: Write + Read>(serial: S) {
    let mut peripheral = SplitPeripheral::new(SerialSplitDriver::new(serial));
    loop {
        peripheral.run().await;
    }
}

/// Run a split peripheral on a centrally-polled half-duplex serial bus.
pub async fn run_rmk_split_peripheral_half_duplex<S: Write + Read>(serial: S) {
    let mut peripheral = SplitPeripheral::new(HalfDuplexPeripheralDriver::new(serial));
    loop {
        peripheral.run().await;
    }
}

/// Run a serial peripheral while automatic selection prefers the wired link.
pub async fn run_rmk_split_peripheral_auto_half_duplex<S: Write + Read>(serial: S) {
    let mut peripheral = SplitPeripheral::new(HalfDuplexPeripheralDriver::new(serial));
    loop {
        // Parked: keep the UARTE consumed so its ring cannot overrun and
        // wedge reception while the central is still transmitting.
        match select(
            peripheral.split_driver.drain(),
            crate::split::selector::wait_wired_selected(),
        )
        .await
        {
            Either::First(_) | Either::Second(_) => {}
        }
        peripheral.split_driver.begin_session();
        match embassy_futures::select::select3(
            peripheral.run(),
            crate::split::selector::wait_wireless_selected(),
            forced_wired_liveness_fallback(),
        )
        .await
        {
            embassy_futures::select::Either3::First(_)
            | embassy_futures::select::Either3::Second(_)
            | embassy_futures::select::Either3::Third(_) => {}
        }
    }
}

/// Revert a wired force whose link never carries anything. A force is only
/// honoured while its transport is alive: the cable-detect input is ground
/// truth, and a peripheral stranded on a dead forced link cannot receive the
/// override that would free it.
async fn forced_wired_liveness_fallback() {
    use core::sync::atomic::Ordering;
    if crate::split::selector::forced_mode() != crate::split::selector::FORCE_WIRED {
        core::future::pending::<()>().await;
    }
    loop {
        let before = crate::split::serial::counters::FRAMES_OK.load(Ordering::Relaxed);
        embassy_time::Timer::after_secs(4).await;
        if crate::split::serial::counters::FRAMES_OK.load(Ordering::Relaxed) == before {
            info!("wired force reverted: link carried nothing");
            crate::split::selector::set_forced(crate::split::selector::FORCE_AUTO);
            return;
        }
    }
}

/// The split peripheral instance.
pub(crate) struct SplitPeripheral<S: SplitWriter + SplitReader> {
    split_driver: S,
}

impl<S: SplitWriter + SplitReader> SplitPeripheral<S> {
    pub(crate) fn new(split_driver: S) -> Self {
        Self { split_driver }
    }

    /// Run the peripheral keyboard service.
    ///
    /// The peripheral uses the general matrix, does scanning and sends key events through `SplitWriter`.
    /// It also receives split messages from the central through `SplitReader`.
    pub(crate) async fn run(&mut self) {
        // First central traffic confirms that the notification subscription is ready.
        let mut app_link = crate::split_app::LinkGuard::new();
        // Proactively announce our firmware hash so the central can detect
        // us even when it booted first and already gave up waiting for a query response.
        #[cfg(feature = "dfu_split")]
        {
            let hash = crate::dfu::read_embedded_firmware_hash();
            info!("dfu_split: announcing firmware hash {:#x}", hash);
            self.split_driver
                .write(&SplitMessage::FirmwareHashResponse(hash))
                .await
                .ok();
        }

        let mut key_sub = KeyboardEvent::subscriber();
        let mut pointing_sub = PointingEvent::subscriber();
        let mut battery_sub = BatteryStatusEvent::subscriber();

        loop {
            let read_message_to_send = async {
                crate::select_biased_with_feature! {
                    e = key_sub.next_message_pure().fuse() => SplitMessage::Key(e),
                    e = pointing_sub.next_message_pure().fuse() => SplitMessage::Pointing(e),
                    e = battery_sub.next_event().fuse() => SplitMessage::BatteryStatus(e),
                    m = crate::split_app::SPLIT_APP_PERIPH_TX.receive().fuse() => SplitMessage::Application(m),
                }
            };

            match select(self.split_driver.read(), read_message_to_send).await {
                Either::First(m) => match m {
                    // Process split messages from the central
                    Ok(split_message) => {
                        app_link.mark_up();
                        self.handle_central_message(split_message).await;
                    }
                    Err(e) => {
                        error!("Split message read error: {:?}", e);
                        if let crate::split::driver::SplitDriverError::Disconnected = e {
                            break;
                        }
                    }
                },
                Either::Second(e) => {
                    debug!("Writing split message {:?} to central", e);
                    self.split_driver.write(&e).await.ok();
                }
            }
        }

    }

    async fn handle_central_message(&mut self, split_message: SplitMessage) {
        match split_message {
            SplitMessage::ConnectionStatus(status) => {
                trace!("Received central connection status: {:?}", status);
                update_status(|c| *c = status);
                // Report cached battery status when the central synchronizes its state.
                self.split_driver
                    .write(&SplitMessage::BatteryStatus(
                        crate::input_device::battery::current_battery_status().into(),
                    ))
                    .await
                    .ok();
            }
            #[cfg(all(feature = "_ble", feature = "storage"))]
            SplitMessage::ClearPeer => {
                // Clear the peer address
                crate::storage::store_unchecked_with(0u8, |id| {
                    StorageItem::PeerAddress(PeerAddress::new(id, false, [0; 6]))
                })
                .await;
            }
            SplitMessage::KeyboardIndicator(indicator) => {
                // Publish KeyboardIndicator event
                let indicator = rmk_types::led_indicator::LedIndicator::from_bits(indicator);
                crate::keyboard::set_current_led_indicator(indicator);
                publish_event(LedIndicatorEvent::new(indicator));
            }
            SplitMessage::Layer(layer) => {
                super::update_legacy_effective_layer(layer);
                publish_event(LayerChangeEvent::new(layer));
            }
            SplitMessage::LayerState(state) => {
                super::update_layer_state(state);
                publish_event(LayerChangeEvent::new(state.effective));
            }
            SplitMessage::TransportOverride { generation, mode } => {
                info!("Split transport force {} from central: {}", generation, mode);
                // The central applies the force as soon as it
                // reads the acknowledgement, so queueing one
                // commits this half: the flush only gives it
                // time to leave before the force tears the link
                // down. An acknowledgement the central can never
                // read — refused, or discarded by a session
                // restart — commits nothing.
                let lost = match self
                    .split_driver
                    .write(&SplitMessage::TransportOverrideAck(generation))
                    .await
                {
                    Ok(_) => self
                        .split_driver
                        .flush()
                        .await
                        .err()
                        .filter(|e| matches!(e, SplitDriverError::Disconnected)),
                    Err(e) => Some(e),
                };
                match lost {
                    None => crate::split::selector::set_forced(mode),
                    Some(e) => error!(
                        "Transport force {} acknowledgement lost, not applying: {:?}",
                        generation, e
                    ),
                }
            }
            #[cfg(feature = "display")]
            SplitMessage::Wpm(wpm) => publish_event(WpmUpdateEvent::new(wpm)),
            #[cfg(feature = "display")]
            SplitMessage::Modifier(bits) => {
                crate::state::set_modifier_state(rmk_types::modifier::ModifierCombination::from_bits(bits));
            }
            SplitMessage::SleepState(sleeping) => {
                crate::state::set_sleeping(sleeping);
                publish_event(SleepStateEvent::new(sleeping));
            }
            // --- dfu_split: firmware update handlers ---
            #[cfg(feature = "dfu_split")]
            SplitMessage::FirmwareHashQuery => {
                let hash = crate::dfu::read_embedded_firmware_hash();
                info!("dfu_split: hash query, responding with {:#x}", hash);
                self.split_driver
                    .write(&SplitMessage::FirmwareHashResponse(hash))
                    .await
                    .ok();
            }
            #[cfg(feature = "dfu_split")]
            SplitMessage::FirmwareChunk { offset, len, data } => {
                let crc = {
                    let actual_len = (len as usize).min(data.0.len());
                    let chunk_data = &data.0[..actual_len];
                    let crc = crate::crc32::crc32(chunk_data);
                    let mut buf: heapless::Vec<u8, { crate::dfu::BLOCK_SIZE_DFU }> = heapless::Vec::new();
                    if buf.extend_from_slice(chunk_data).is_err() {
                        error!("dfu_split: chunk too large for DFU command buffer");
                        return;
                    }
                    // The peripheral never receives Start(Local); the first chunk opens the session.
                    if offset == 0 {
                        publish_event(DfuCmdEvent(DfuCmd::Start(DfuTarget::Local)));
                    }
                    publish_event(DfuCmdEvent(DfuCmd::Write(DfuTarget::Local, offset, buf)));
                    crc
                };
                // Wait for handler to finish write_chunk before sending ack
                loop {
                    match SPLIT_RESPONSE_CHANNEL.receiver().receive().await {
                        SplitResponse::Write(_) => break,
                        _ => continue,
                    }
                }
                // Transport-Ack
                let ack = SplitMessage::FirmwareChunkAck { offset, crc };
                self.split_driver.write(&ack).await.ok();
            }
            #[cfg(feature = "dfu_split")]
            SplitMessage::FirmwareUpdateComplete => {
                // Ask the handler (via Runnable) to compute CRC over flash.
                publish_event(DfuCmdEvent(DfuCmd::ComputeCrc));
                let dfu_crc = match loop {
                    match SPLIT_RESPONSE_CHANNEL.receiver().receive().await {
                        SplitResponse::Crc(result) => break result,
                        _ => continue,
                    }
                } {
                    Ok(crc) => crc,
                    Err(()) => {
                        error!("dfu_split: CRC computation failed, aborting verification");
                        return;
                    }
                };
                info!("dfu_split: DFU partition CRC: {:#010x}", dfu_crc);
                let crc_msg = SplitMessage::FirmwareCrcReport(dfu_crc);
                self.split_driver.write(&crc_msg).await.ok();
                info!("dfu_split: CRC report sent");

                let deadline = embassy_time::Instant::now() + embassy_time::Duration::from_secs(5);
                let ok = loop {
                    match select(self.split_driver.read(), embassy_time::Timer::at(deadline)).await {
                        Either::First(Ok(SplitMessage::FirmwareCrcOk)) => {
                            info!("dfu_split: central confirmed CRC, resetting");
                            break true;
                        }
                        Either::First(Ok(SplitMessage::FirmwareCrcFail)) => {
                            warn!("dfu_split: central rejected CRC, stopping update");
                            break false;
                        }
                        Either::First(Ok(_)) => {}
                        Either::First(Err(e)) => {
                            error!("read error: {:?}", e);
                            break false;
                        }
                        Either::Second(_) => {
                            error!("timeout");
                            break false;
                        }
                    }
                };

                if ok {
                    self.split_driver.write(&SplitMessage::FirmwareUpdateConfirm).await.ok();
                    embassy_time::Timer::after_millis(50).await;
                    // Handler does sanity check + mark_updated_and_reset.
                    publish_event(DfuCmdEvent(DfuCmd::Finish(DfuTarget::Local)));
                }
            }
            #[cfg(feature = "dfu_split")]
            SplitMessage::SystemReset => {
                info!("dfu_split: received system reset from central");
                crate::boot::reboot_keyboard();
            }
            SplitMessage::Application(data) => crate::split_app::deliver_received(data),
            _ => (),
        }
    }
}
