use embedded_io_async::{Read, Write};

#[cfg(feature = "dfu_split")]
pub use crate::split::dfu::UpdatePolicy;

/// Run the manager task of one serial split peripheral.
///
/// BLE split peripherals are managed inside the BLE transport — pass one
/// [`PeripheralMatrixConfig`](crate::split::PeripheralMatrixConfig) per
/// peripheral to `BleTransport::new`.
pub async fn run_peripheral_manager<S: Read + Write>(
    id: usize,
    receiver: S,
    matrix_config: crate::split::PeripheralMatrixConfig,
    #[cfg(feature = "dfu_split")] policy: crate::split::dfu::UpdatePolicy,
) {
    let mut peripheral_manager = crate::split::driver::PeripheralManager::new(
        crate::split::serial::SerialSplitDriver::new(receiver),
        id,
        matrix_config,
        #[cfg(feature = "dfu_split")]
        policy,
    );
    info!("Running peripheral manager {}", id);

    // A wired peripheral is connected for as long as its manager runs.
    crate::split::driver::set_peripheral_connected(id, true);
    peripheral_manager.run().await;
}

/// Run the manager task for one peripheral on a polled half-duplex bus.
/// `baud` sizes the reply deadlines; see
/// [`HALF_DUPLEX_DEFAULT_BAUD`](crate::split::serial::HALF_DUPLEX_DEFAULT_BAUD).
pub async fn run_half_duplex_peripheral_manager<S: Read + Write>(
    id: usize,
    serial: S,
    baud: u32,
    matrix_config: crate::split::PeripheralMatrixConfig,
    #[cfg(feature = "dfu_split")] policy: crate::split::dfu::UpdatePolicy,
) {
    crate::split::serial::run_half_duplex_peripheral_manager(
        id,
        serial,
        baud,
        matrix_config,
        #[cfg(feature = "dfu_split")]
        policy,
    )
    .await;
}

/// Run a polled half-duplex manager while automatic selection prefers wired.
pub async fn run_auto_half_duplex_peripheral_manager<S: Read + Write>(
    id: usize,
    serial: S,
    baud: u32,
    matrix_config: crate::split::PeripheralMatrixConfig,
    #[cfg(feature = "dfu_split")] policy: crate::split::dfu::UpdatePolicy,
) {
    crate::split::serial::run_auto_half_duplex_peripheral_manager(
        id,
        serial,
        baud,
        matrix_config,
        #[cfg(feature = "dfu_split")]
        policy,
    )
    .await;
}
