use core::panic;

use proc_macro2::TokenStream as TokenStream2;
use quote::{format_ident, quote};
use rmk_config::SplitConnection;
use rmk_config::resolved::Hardware;
use rmk_config::resolved::hardware::{
    BoardConfig, ChipModel, ChipSeries, SerialConfig, SplitConfig,
};

use crate::codegen::feature::{get_rmk_features, is_feature_enabled};

pub(crate) fn expand_split_central_config(hardware: &Hardware) -> proc_macro2::TokenStream {
    if let BoardConfig::Split(split_config) = &hardware.board {
        expand_split_communication_config(&hardware.chip, split_config)
    } else {
        quote! {}
    }
}

fn expand_split_communication_config(chip: &ChipModel, split_config: &SplitConfig) -> TokenStream2 {
    match split_config.connection {
        // The BLE transport loads its peripherals' addresses itself.
        SplitConnection::Ble => quote! {},
        SplitConnection::Serial | SplitConnection::Auto => {
            // We need to initialize serial instance for serial
            let serial_config: Vec<SerialConfig> = split_config
                .central
                .serial
                .clone()
                .expect("central.serial is required");
            expand_serial_init(chip, serial_config)
        }
    }
}

pub(crate) fn expand_serial_init(chip: &ChipModel, serial: Vec<SerialConfig>) -> TokenStream2 {
    let dfu_split = is_feature_enabled(&get_rmk_features(), "dfu_split");
    let mut uart_initializers = proc_macro2::TokenStream::new();
    serial.iter().enumerate().for_each(|(idx, s)| {
        let uart_init = match chip.series {
            ChipSeries::Rp2040 => {
                let tx_buf_static = format_ident!("TX_BUF{}", idx);
                let rx_buf_static = format_ident!("RX_BUF{}", idx);
                let tx_buf_name = format_ident!("tx_buf{}", idx);
                let rx_buf_name = format_ident!("rx_buf{}", idx);
                let uart_buf_init = quote! {
                    static #tx_buf_static: ::static_cell::StaticCell<[u8; ::rmk::split::SPLIT_MESSAGE_MAX_SIZE]> = ::static_cell::StaticCell::new();
                    let #tx_buf_name = &mut #tx_buf_static.init([0_u8; ::rmk::split::SPLIT_MESSAGE_MAX_SIZE])[..];
                    static #rx_buf_static: ::static_cell::StaticCell<[u8; ::rmk::split::SPLIT_MESSAGE_MAX_SIZE]> = ::static_cell::StaticCell::new();
                    let #rx_buf_name = &mut #rx_buf_static.init([0_u8; ::rmk::split::SPLIT_MESSAGE_MAX_SIZE])[..];
                };
                let uart_instance = format_ident!("{}", s.instance);
                let uart_name = format_ident!("{}", s.instance.to_lowercase());
                let tx_pin = format_ident!("{}", s.tx_pin);
                let rx_pin = format_ident!("{}", s.rx_pin);
                let irq_name = format_ident!("IrqsUart{}", idx);
                let rp_init = match &s.instance {
                    i if i.starts_with("UART") => {
                        let uart_irq = format_ident!("{}_IRQ", s.instance);
                        quote! {
                            ::embassy_rp::bind_interrupts!(struct #irq_name {
                                #uart_irq => ::embassy_rp::uart::BufferedInterruptHandler<::embassy_rp::peripherals::#uart_instance>;
                            });
                            let #uart_name = ::embassy_rp::uart::BufferedUart::new(
                                p.#uart_instance,
                                p.#tx_pin,
                                p.#rx_pin,
                                #irq_name,
                                #tx_buf_name,
                                #rx_buf_name,
                                ::embassy_rp::uart::Config::default(),
                            );
                        }
                    }
                    i if i.starts_with("PIO") => {
                        let uart_irq = format_ident!("{}_IRQ_0", s.instance);
                        let instance_init = if s.rx_pin.eq(&s.tx_pin) {
                            quote! {
                                let #uart_name = ::rmk::split::rp::uart::BufferedUart::new_half_duplex(
                                    p.#uart_instance,
                                    p.#rx_pin,
                                    #rx_buf_name,
                                    #irq_name,
                                );
                            }
                        } else {
                            quote! {
                                let #uart_name = ::rmk::split::rp::uart::BufferedUart::new_full_duplex(
                                    p.#uart_instance,
                                    p.#tx_pin,
                                    p.#rx_pin,
                                    #tx_buf_name,
                                    #rx_buf_name,
                                    #irq_name,
                                );
                            }
                        };
                        quote! {
                            ::embassy_rp::bind_interrupts!(struct #irq_name {
                                #uart_irq => ::rmk::split::rp::uart::UartInterruptHandler<::embassy_rp::peripherals::#uart_instance>;
                            });
                            #instance_init
                        }
                    }
                    _ => panic!("Serial instance {:?} is not recognised", s.instance),
                };
                quote! {
                    #uart_buf_init
                    #rp_init
                }
            }
            ChipSeries::Nrf52 => {
                if !s.half_duplex {
                    panic!("nRF serial split currently requires `half_duplex = true`");
                }
                let uart_instance = format_ident!("{}", s.instance);
                let uart_name = format_ident!("{}", s.instance.to_lowercase());
                let tx_name = format_ident!("{}_tx", s.instance.to_lowercase());
                let rx_name = format_ident!("{}_rx", s.instance.to_lowercase());
                let tx_pin = format_ident!("{}", s.tx_pin);
                let rx_pin = format_ident!("{}", s.rx_pin);
                let direction_pin = format_ident!(
                    "{}",
                    s.direction_pin
                        .as_ref()
                        .expect("nRF half-duplex serial requires `direction_pin`")
                );
                let timer = format_ident!("{}", s.timer.as_deref().unwrap_or("TIMER2"));
                let ppi_channels = s
                    .ppi_channels
                    .clone()
                    .unwrap_or_else(|| ["PPI_CH0".to_string(), "PPI_CH1".to_string()]);
                let ppi_ch1 = format_ident!("{}", ppi_channels[0]);
                let ppi_ch2 = format_ident!("{}", ppi_channels[1]);
                let ppi_group = format_ident!("PPI_GROUP{}", idx);
                let rx_ring_static = format_ident!("UARTE_RX_RING{}", idx);
                let tx_ring_static = format_ident!("UARTE_TX_RING{}", idx);
                let rx_ring_size: usize = if dfu_split { 1024 } else { 512 };
                let tx_ring_size: usize = if dfu_split { 512 } else { 64 };
                let irq_name = format_ident!("IrqsUarte{}", idx);
                let uart_irq = match s.instance.as_str() {
                    "UARTE0" => format_ident!("UARTE0"),
                    other => format_ident!("{}", other),
                };
                let baudrate = match s.baudrate.unwrap_or(115_200) {
                    115_200 => quote! { ::embassy_nrf::uarte::Baudrate::Baud115200 },
                    230_400 => quote! { ::embassy_nrf::uarte::Baudrate::Baud230400 },
                    460_800 => quote! { ::embassy_nrf::uarte::Baudrate::Baud460800 },
                    921_600 => quote! { ::embassy_nrf::uarte::Baudrate::Baud921600 },
                    1_000_000 => quote! { ::embassy_nrf::uarte::Baudrate::Baud1M },
                    baudrate => panic!("Unsupported nRF UARTE baud rate {baudrate}"),
                };
                quote! {
                    ::embassy_nrf::bind_interrupts!(struct #irq_name {
                        #uart_irq => ::embassy_nrf::buffered_uarte::InterruptHandler<::embassy_nrf::peripherals::#uart_instance>;
                    });
                    let mut uart_config = ::embassy_nrf::uarte::Config::default();
                    uart_config.baudrate = #baudrate;
                    // The half-duplex link layer caps each exchange to
                    // `FRAMES_PER_EXCHANGE = 4` frames plus a terminator (~192 B
                    // without `dfu_split`), and `HalfDuplexUarte::write` flushes
                    // one frame at a time. Initialize both rings in place to avoid
                    // materializing temporary zero arrays on the boot stack.
                    static #rx_ring_static: ::static_cell::StaticCell<[u8; #rx_ring_size]> = ::static_cell::StaticCell::new();
                    static #tx_ring_static: ::static_cell::StaticCell<[u8; #tx_ring_size]> = ::static_cell::StaticCell::new();
                    let #uart_name = ::embassy_nrf::buffered_uarte::BufferedUarte::new(
                        p.#uart_instance,
                        p.#tx_pin,
                        p.#rx_pin,
                        p.#timer,
                        p.#ppi_ch1,
                        p.#ppi_ch2,
                        p.#ppi_group,
                        #irq_name,
                        {
                            let slot = #tx_ring_static.uninit();
                            unsafe {
                                slot.as_mut_ptr().write_bytes(0, 1);
                                &mut slot.assume_init_mut()[..]
                            }
                        },
                        {
                            let slot = #rx_ring_static.uninit();
                            unsafe {
                                slot.as_mut_ptr().write_bytes(0, 1);
                                &mut slot.assume_init_mut()[..]
                            }
                        },
                        uart_config,
                    );
                    let (#tx_name, #rx_name) = #uart_name.split();
                    let direction = ::embassy_nrf::gpio::Output::new(
                        p.#direction_pin,
                        ::embassy_nrf::gpio::Level::Low,
                        ::embassy_nrf::gpio::OutputDrive::Standard,
                    );
                    let #uart_name = ::rmk::split::nrf::HalfDuplexUarte::new(
                        #tx_name,
                        #rx_name,
                        direction,
                        ::embassy_time::Duration::from_micros(20),
                    );
                }
            }
            _ => panic!("Serial for chip {:?} isn't implemented yet", chip.series),
        };
        uart_initializers.extend(uart_init);
    });
    uart_initializers
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nrf52_serial_init_sizes_rings_in_place_and_omits_rp_buffers() {
        let chip = ChipModel {
            series: ChipSeries::Nrf52,
            chip: "nrf52840".to_string(),
            board: None,
        };
        let serial = vec![SerialConfig {
            instance: "UARTE0".to_string(),
            tx_pin: "P0_06".to_string(),
            rx_pin: "P0_08".to_string(),
            half_duplex: true,
            direction_pin: Some("P0_09".to_string()),
            baudrate: Some(115_200),
            timer: None,
            ppi_channels: None,
        }];
        let tokens = expand_serial_init(&chip, serial).to_string();
        assert!(!tokens.contains("TX_BUF0"), "{tokens}");
        assert!(!tokens.contains("RX_BUF0"), "{tokens}");
        assert!(tokens.contains("UARTE_RX_RING0 : :: static_cell :: StaticCell < [u8 ; 512usize] >"), "{tokens}");
        assert!(tokens.contains("UARTE_TX_RING0 : :: static_cell :: StaticCell < [u8 ; 64usize] >"), "{tokens}");
        assert!(tokens.contains("write_bytes (0 , 1)"), "{tokens}");
    }
}
