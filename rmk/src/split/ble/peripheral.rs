#[cfg(feature = "subrating")]
use bt_hci::{cmd::le::LeSetHostFeature, controller::ControllerCmdSync};
use embassy_futures::join::join;
use embassy_futures::select::{select, select4};
use embassy_time::{Duration, Timer};
#[cfg(feature = "custom_message")]
use postcard::experimental::max_size::MaxSize;
use rmk_types::connection::ConnectionStatus;
use trouble_host::prelude::*;

#[cfg(feature = "storage")]
use super::PeerAddress;
#[cfg(feature = "custom_message")]
use super::{CUSTOM_TO_CENTRAL_UUID, CUSTOM_TO_PERIPHERAL_UUID};
use super::{GattSplitMessage, MESSAGE_TO_CENTRAL_UUID, MESSAGE_TO_PERIPHERAL_UUID, SPLIT_SERVICE_UUID, SplitMessage};
use crate::ble::ExtAdvCmds;
use crate::ble::adv::{Adv, advertise};
#[cfg(feature = "custom_message")]
use crate::custom_message::{CustomMessage, CustomMessageTarget, forward};
use crate::event::{
    CentralConnectedEvent, KeyboardEvent, PointingEvent, SleepStateEvent, SubscribableEvent, publish_event,
};
use crate::split::driver::{SplitDriverError, SplitReader, SplitWriter};
use crate::split::peripheral::SplitPeripheral;
use crate::state::update_status;

/// Gatt service used in split peripheral to send split message to central
#[gatt_service(uuid = SPLIT_SERVICE_UUID)]
pub(crate) struct SplitBleService {
    #[characteristic(uuid = MESSAGE_TO_CENTRAL_UUID, read, notify, indicate)]
    pub(crate) message_to_central: GattSplitMessage,

    #[characteristic(uuid = MESSAGE_TO_PERIPHERAL_UUID, write_without_response, read, notify)]
    pub(crate) message_to_peripheral: GattSplitMessage,

    #[cfg(feature = "custom_message")]
    #[characteristic(uuid = CUSTOM_TO_CENTRAL_UUID, read, notify)]
    pub(crate) custom_to_central: heapless::Vec<u8, { crate::custom_message::CustomMessage::POSTCARD_MAX_SIZE }>,
    #[cfg(feature = "custom_message")]
    #[characteristic(uuid = CUSTOM_TO_PERIPHERAL_UUID, write_without_response, read)]
    pub(crate) custom_to_peripheral: heapless::Vec<u8, { crate::custom_message::CustomMessage::POSTCARD_MAX_SIZE }>,
}

/// Gatt server in split peripheral
#[gatt_server]
pub(crate) struct BleSplitPeripheralServer {
    pub(crate) service: SplitBleService,
}

impl BleSplitPeripheralServer<'_> {
    // Not inlined, so the by-value attribute table it builds leaves the stack before the
    // BLE tasks are polled; the returned server is written straight into the caller's future.
    #[inline(never)]
    fn new_split_server() -> Self {
        Self::new_default("rmk").unwrap()
    }
}

/// BLE driver for split peripheral
pub(crate) struct BleSplitPeripheralDriver<'stack, 'server, 'c, P: PacketPool> {
    message_to_peripheral: Characteristic<GattSplitMessage>,
    message_to_central: Characteristic<GattSplitMessage>,
    #[cfg(feature = "custom_message")]
    custom_to_peripheral:
        Characteristic<heapless::Vec<u8, { crate::custom_message::CustomMessage::POSTCARD_MAX_SIZE }>>,
    conn: &'c GattConnection<'stack, 'server, P>,
}

impl<'stack, 'server, 'c, P: PacketPool> BleSplitPeripheralDriver<'stack, 'server, 'c, P> {
    pub(crate) fn new(server: &'server BleSplitPeripheralServer, conn: &'c GattConnection<'stack, 'server, P>) -> Self {
        Self {
            message_to_central: server.service.message_to_central.clone(),
            message_to_peripheral: server.service.message_to_peripheral.clone(),
            #[cfg(feature = "custom_message")]
            custom_to_peripheral: server.service.custom_to_peripheral.clone(),
            conn,
        }
    }
}

impl<'stack, 'server, 'c, P: PacketPool> SplitReader for BleSplitPeripheralDriver<'stack, 'server, 'c, P> {
    async fn read(&mut self) -> Result<SplitMessage, SplitDriverError> {
        let message = loop {
            match self.conn.next().await {
                GattConnectionEvent::Disconnected { reason } => {
                    error!("Disconnected from central: {:?}", reason);
                    update_status(|c| *c = ConnectionStatus::new());
                    return Err(SplitDriverError::Disconnected);
                }
                GattConnectionEvent::Gatt { event: gatt_event } => {
                    match &gatt_event {
                        GattEvent::Read(event) => {
                            info!("Gatt read event: {:?}", event.handle());
                        }
                        GattEvent::Write(event) => {
                            // Write to peripheral
                            if event.handle() == self.message_to_peripheral.handle {
                                let parsed = event.with_data(|_, data| {
                                    trace!("Got message from central: {:?}", data);
                                    postcard::from_bytes::<SplitMessage>(data)
                                });
                                match parsed {
                                    Ok(message) => {
                                        trace!("Message from central: {:?}", message);
                                        break message;
                                    }
                                    Err(e) => error!("Postcard deserialize split message error: {}", e),
                                }
                            } else if cfg!(feature = "custom_message") && {
                                #[cfg(feature = "custom_message")]
                                {
                                    event.handle() == self.custom_to_peripheral.handle
                                }
                                #[cfg(not(feature = "custom_message"))]
                                {
                                    false
                                }
                            } {
                                // Not a `SplitMessage`, so the read goes on.
                                // A peripheral has nowhere to forward to.
                                #[cfg(feature = "custom_message")]
                                event.with_data(|_, data| match postcard::from_bytes::<CustomMessage>(data) {
                                    // An end of the chain: it delivers what names it and
                                    // has nowhere to relay the rest to.
                                    Ok(message) => {
                                        if message.target == CustomMessageTarget::Peripherals {
                                            publish_event(message);
                                        }
                                    }
                                    Err(_) => warn!("[split] undecodable custom message dropped"),
                                });
                            } else {
                                info!("Gatt write other event: {:?}", event.handle());
                            }
                        }
                        _ => debug!("Other gatt event"),
                    };
                    match gatt_event.accept() {
                        Ok(r) => r.send().await,
                        Err(e) => warn!("[gatt] error sending response: {:?}", e),
                    }
                }
                GattConnectionEvent::ConnectionParamsUpdated {
                    conn_interval,
                    peripheral_latency,
                    supervision_timeout,
                } => info!(
                    "[split] params updated: interval {:?}us, latency {:?}, timeout {:?}ms",
                    conn_interval.as_micros(),
                    peripheral_latency,
                    supervision_timeout.as_millis()
                ),
                GattConnectionEvent::SubratingParamsUpdated {
                    subrate_factor,
                    peripheral_latency,
                    continuation_number,
                    supervision_timeout,
                } => info!(
                    "[split] subrating updated: subrate {:?}, latency {:?}, continuation {:?}, timeout {:?}ms",
                    subrate_factor,
                    peripheral_latency,
                    continuation_number,
                    supervision_timeout.as_millis()
                ),
                GattConnectionEvent::PhyUpdated { tx_phy, rx_phy } => {
                    info!("[split] PHY updated: {:?}, {:?}", tx_phy, rx_phy)
                }
                _ => (),
            }
        };
        Ok(message)
    }
}

impl<'stack, 'server, 'c, P: PacketPool> SplitWriter for BleSplitPeripheralDriver<'stack, 'server, 'c, P> {
    async fn write(&mut self, message: &SplitMessage) -> Result<usize, SplitDriverError> {
        let gatt_msg = GattSplitMessage::try_from(message)?;
        debug!("Writing split message to central: {:?}", message);
        self.message_to_central
            .notify(self.conn, &gatt_msg, true)
            .await
            .map_err(|e| {
                error!("BLE notify error: {:?}", e);
                SplitDriverError::BleError(1)
            })?;
        Ok(gatt_msg.len)
    }

    /// A notification is only queued towards the controller. Give it a
    /// sleeping link's subrated interval to go on air before the caller acts
    /// on its delivery, e.g. by tearing the link down.
    async fn flush(&mut self) -> Result<(), SplitDriverError> {
        Timer::after_millis(500).await;
        Ok(())
    }
}

/// Let the controller accept the central's subrate requests on the split link.
///
/// Must run concurrently with `ble_task()` (whose runner serves the HCI command)
/// and before any advertising, since the flag only applies to links opened after
/// it is set.
#[cfg(feature = "subrating")]
async fn init_subrating_host_feature<C: Controller + ControllerCmdSync<LeSetHostFeature>>(
    stack: &Stack<'_, C, impl PacketPool>,
) {
    let cmd = LeSetHostFeature::new(bt_hci::param::LeHostFeature::CONN_SUBRATING, true);
    if let Err(e) = stack.command(cmd).await {
        error!("[split_peri] error setting subrating host feature flag: {:?}", e);
    }
}

/// Initialize and run the nRF peripheral keyboard service via BLE.
///
/// # Arguments
///
/// * `id` - The id of the peripheral
/// * `central_addr` - The address of the central
/// * `stack` - The stack to use
pub async fn initialize_nrf_ble_split_peripheral_and_run<
    'b,
    's: 'b,
    #[cfg(feature = "subrating")] C: Controller + ExtAdvCmds + ControllerCmdSync<LeSetHostFeature>,
    #[cfg(not(feature = "subrating"))] C: Controller + ExtAdvCmds,
>(
    id: usize,
    stack: &'b Stack<'s, C, DefaultPacketPool>,
) {
    publish_event(CentralConnectedEvent { connected: false });

    let mut peripheral = stack.peripheral();
    let runner = stack.runner();

    // First, read central address from storage
    let mut central_addr = match crate::storage::read(crate::storage::StorageKey::PeerAddress(0)).await {
        Ok(Some(crate::storage::StorageValue::PeerAddress(a))) if a.is_valid => Some(a.address),
        _ => None,
    };

    /// Revert a BLE force the central never joins. The forced link is this
    /// half's only way to hear the override that would free it, so a force
    /// whose transport stays dead while a cable is detected strands the
    /// peripheral; the cable-detect input is ground truth.
    async fn forced_ble_liveness_fallback() {
        if crate::split::selector::forced_mode() != crate::split::selector::FORCE_BLE
            || !crate::split::selector::detected_wired()
        {
            core::future::pending::<()>().await;
        }
        embassy_time::Timer::after_secs(8).await;
        info!("BLE force reverted: central never connected");
        crate::split::selector::set_forced(crate::split::selector::FORCE_AUTO);
    }

    let peri_task = async {
        // Set subrating host support before any advertising/connecting
        #[cfg(feature = "subrating")]
        init_subrating_host_feature(stack).await;

        let server = BleSplitPeripheralServer::new_split_server();
        loop {
            crate::split::selector::wait_wireless_selected().await;
            update_status(|c| *c = ConnectionStatus::new());
            publish_event(CentralConnectedEvent { connected: false });
            publish_event(SleepStateEvent::new(false));
            let connection = embassy_futures::select::select3(
                split_peripheral_advertise(id, central_addr, &mut peripheral, &server),
                crate::split::selector::wait_wired_selected(),
                forced_ble_liveness_fallback(),
            )
            .await;
            let connection = match connection {
                embassy_futures::select::Either3::First(connection) => connection,
                embassy_futures::select::Either3::Second(_) | embassy_futures::select::Either3::Third(_) => continue,
            };
            match connection {
                Ok(conn) => {
                    info!("Connected to the central");
                    publish_event(CentralConnectedEvent { connected: true });
                    let mut peripheral = SplitPeripheral::new(BleSplitPeripheralDriver::new(&server, &conn));
                    let new_addr = conn.raw().peer_address().addr.into_inner();
                    if central_addr != Some(new_addr) {
                        info!("Saving central address to storage");
                        // RAM only follows flash here: a peer we cannot persist must be
                        // rediscovered after a reboot rather than silently trusted.
                        if crate::storage::store(crate::storage::StorageItem::PeerAddress(PeerAddress::new(
                            0, true, new_addr,
                        )))
                        .await
                        .is_ok()
                        {
                            central_addr = Some(new_addr);
                        }
                    }
                    let session = async {
                        #[cfg(not(feature = "custom_message"))]
                        peripheral.run().await;
                        #[cfg(feature = "custom_message")]
                        select(peripheral.run(), {
                            let custom_to_central = &server.service.custom_to_central;
                            forward(None, async |encoded| {
                                custom_to_central.notify_raw(&conn, encoded, false).await
                            })
                        })
                        .await;
                    };
                    let _ = select(session, crate::split::selector::wait_wired_selected()).await;
                    info!("Disconnected from the central");
                }
                Err(BleHostError::BleHost(Error::Timeout)) => {
                    // Park until there is a reason to advertise again: local
                    // input, the selection moving (the cable going away, a
                    // force), or a forced-BLE link proving dead.
                    error!("Connect to central timeout");
                    publish_event(SleepStateEvent::new(true));
                    let mut keys = KeyboardEvent::subscriber();
                    keys.clear();
                    let mut pointing = PointingEvent::subscriber();
                    pointing.clear();
                    let _ = select4(
                        keys.next_message_pure(),
                        pointing.next_message_pure(),
                        crate::split::selector::wait_selection_changed(),
                        forced_ble_liveness_fallback(),
                    )
                    .await;
                    continue;
                }
                Err(e) => {
                    error!("Advertise error: {:?}", e);
                    Timer::after_millis(500).await;
                    continue;
                }
            };
        }
    };

    join(crate::ble::ble_task(runner, &crate::ble::NoopHandler), peri_task).await;
}

/// Reconnect to the saved central, falling back to seeking any central when it
/// does not answer.
async fn split_peripheral_advertise<'a, 'b, C: Controller + ExtAdvCmds>(
    id: usize,
    central_addr: Option<[u8; 6]>,
    peripheral: &mut Peripheral<'a, C, DefaultPacketPool>,
    server: &'b BleSplitPeripheralServer<'_>,
) -> Result<GattConnection<'a, 'b, DefaultPacketPool>, BleHostError<C::Error>> {
    if let Some(addr) = central_addr {
        let directed = Adv::Directed(Address::random(addr));
        match advertise(
            peripheral,
            &server.server,
            directed,
            None,
            Duration::from_millis(super::DIRECTED_ADVERTISING_GRACE_MS),
        )
        .await
        {
            Err(BleHostError::BleHost(Error::Timeout)) => warn!("[adv] Try update central_addr"),
            result => return result,
        }
    }
    let seeking = Adv::SplitPeripheral { id: id as u8 };
    advertise(peripheral, &server.server, seeking, None, Duration::from_secs(300)).await
}
