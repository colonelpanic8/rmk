use embassy_time::{Duration, Instant, Timer, with_deadline};
use embedded_io_async::{Read, Write};
use heapless::Deque;

use super::driver::SplitDriverError;
use crate::split::driver::{PeripheralManager, SplitReader, SplitWriter, set_peripheral_connected};
use crate::split::{SPLIT_MESSAGE_MAX_SIZE, SplitMessage};

/// Frame delimiter: COBS guarantees no zero bytes inside an encoded frame.
const SENTINEL: u8 = 0x00;

/// Wired-link traffic counters, so a half that goes quiet can be told apart
/// from one that never saw the bus at all. Read them over the host protocol
/// on the central and through the split debug relay on the peripheral.
pub mod counters {
    use core::sync::atomic::{AtomicU32, Ordering};

    /// Bytes delivered by the serial transport.
    pub static RX_BYTES: AtomicU32 = AtomicU32::new(0);
    /// Frames that decoded and passed CRC.
    pub static FRAMES_OK: AtomicU32 = AtomicU32::new(0);
    /// Frames dropped by COBS, CRC, or postcard.
    pub static FRAMES_BAD: AtomicU32 = AtomicU32::new(0);
    /// Frames handed to the transport for transmission.
    pub static TX_FRAMES: AtomicU32 = AtomicU32::new(0);
    /// Frames whose bytes all reached the transport. A large gap below
    /// `TX_FRAMES` means writes are being cancelled mid-frame.
    pub static TX_DONE: AtomicU32 = AtomicU32::new(0);
    /// Writes dropped before the bus was released normally.
    pub static WRITE_CANCELLED: AtomicU32 = AtomicU32::new(0);
    /// Reads that returned a transport error (overrun, framing, break).
    /// Distinguishes a receiver that is failing from a quiet wire.
    pub static RX_ERRORS: AtomicU32 = AtomicU32::new(0);
    /// Sequenced frames retransmitted by the link layer.
    pub static RETRANSMITS: AtomicU32 = AtomicU32::new(0);
    /// Messages refused at enqueue because their outgoing lane was full.
    /// A refused message is lost above the sequencing layer — nothing
    /// retransmits it — so this is the only trace it leaves.
    pub static LANE_DROPS: AtomicU32 = AtomicU32::new(0);

    pub(super) fn add_rx(n: usize) {
        RX_BYTES.fetch_add(n as u32, Ordering::Relaxed);
    }

    pub fn bump(c: &AtomicU32) {
        c.fetch_add(1, Ordering::Relaxed);
    }

    /// `(rx_bytes, frames_ok, frames_bad, tx_frames, tx_done, packed)`.
    /// `packed` holds retransmits in the high half and cancelled writes in
    /// the low half.
    pub fn snapshot() -> (u32, u32, u32, u32, u32, u32) {
        (
            RX_BYTES.load(Ordering::Relaxed),
            FRAMES_OK.load(Ordering::Relaxed),
            FRAMES_BAD.load(Ordering::Relaxed),
            TX_FRAMES.load(Ordering::Relaxed),
            TX_DONE.load(Ordering::Relaxed),
            (RETRANSMITS.load(Ordering::Relaxed).min(0xffff) << 16)
                | WRITE_CANCELLED.load(Ordering::Relaxed).min(0xffff),
        )
    }
}

/// Run a split peripheral manager over an asynchronous serial port.
///
/// `matrix_config` describes the peripheral's matrix size and its position in the central's keymap.
pub(crate) async fn run_serial_peripheral_manager<S: Read + Write>(
    id: usize,
    receiver: S,
    matrix_config: crate::split::PeripheralMatrixConfig,
    #[cfg(feature = "dfu_split")] policy: crate::split::dfu::UpdatePolicy,
) {
    let split_serial_driver: SerialSplitDriver<S> = SerialSplitDriver::new(receiver);
    let mut peripheral_manager = PeripheralManager::new(
        split_serial_driver,
        id,
        matrix_config,
        #[cfg(feature = "dfu_split")]
        policy,
    );
    info!("Running peripheral manager {}", id);

    // A wired peripheral is connected for as long as its manager runs.
    set_peripheral_connected(id, true);
    peripheral_manager.run().await;
}

/// Run one central-side manager over a polled half-duplex serial bus.
pub(crate) async fn run_half_duplex_peripheral_manager<S: Read + Write>(
    id: usize,
    serial: S,
    baud: u32,
    matrix_config: crate::split::PeripheralMatrixConfig,
    #[cfg(feature = "dfu_split")] policy: crate::split::dfu::UpdatePolicy,
) {
    let driver = HalfDuplexCentralDriver::new(serial, id, HalfDuplexTiming::from_baud(baud));
    let mut peripheral_manager = PeripheralManager::new(
        driver,
        id,
        matrix_config,
        #[cfg(feature = "dfu_split")]
        policy,
    );
    info!("Running half-duplex peripheral manager {}", id);
    // The manager returns when its session is lost; each run is a new one.
    loop {
        peripheral_manager.transceiver_mut().begin_session();
        peripheral_manager.run().await;
    }
}

/// Run one central-side manager only while automatic selection prefers wired.
pub(crate) async fn run_auto_half_duplex_peripheral_manager<S: Read + Write>(
    id: usize,
    serial: S,
    baud: u32,
    matrix_config: crate::split::PeripheralMatrixConfig,
    #[cfg(feature = "dfu_split")] policy: crate::split::dfu::UpdatePolicy,
) {
    let driver = HalfDuplexCentralDriver::new(serial, id, HalfDuplexTiming::from_baud(baud));
    let mut peripheral_manager = PeripheralManager::new(
        driver,
        id,
        matrix_config,
        #[cfg(feature = "dfu_split")]
        policy,
    );

    loop {
        match embassy_futures::select::select(
            peripheral_manager.transceiver_mut().drain(),
            crate::split::selector::wait_wired_selected(),
        )
        .await
        {
            embassy_futures::select::Either::First(_) | embassy_futures::select::Either::Second(_) => {}
        }
        peripheral_manager.transceiver_mut().begin_session();
        match embassy_futures::select::select(
            peripheral_manager.run(),
            crate::split::selector::wait_wireless_selected(),
        )
        .await
        {
            embassy_futures::select::Either::First(_) => {}
            embassy_futures::select::Either::Second(_) => {
                set_peripheral_connected(id, false);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Link layer
//
// The wired bus gives the layers above none of what a radio stack gives them
// for free: frames vanish whole (CRC drop, turnaround collisions, cancelled
// writes) and nothing pushes back when a receiver's consumer falls behind.
// Every frame therefore carries a 3-byte link header:
//
//   [ctrl][ack][credit] ++ postcard(SplitMessage)
//
// `ctrl` carries a 7-bit sequence number for data frames (bit 7 set); polls
// and burst terminators are unsequenced link maintenance. `ack` is
// cumulative: the sender's next expected in-order sequence. `credit` is how
// many more bulk frames the sender may emit before the receiver's inbox
// drains, so bulk traffic waits instead of overflowing a queue upstream.
// Sequenced frames are retransmitted (go-back-N) until acknowledged, and a
// frame the receiver has no room for is simply not acknowledged.
// ---------------------------------------------------------------------------

const LINK_HEADER: usize = 3;
const SEQ_FLAG: u8 = 0x80;
/// On an unsequenced frame: sequence-state reset. The central raises it on
/// every fresh session; the peripheral zeroes its endpoint and echoes the
/// flag on its terminator. A peripheral whose own session restarted raises
/// it instead of answering a plain poll, so the central starts a fresh one.
/// Without this, one half rebooting mid-session deadlocks the link: each
/// side discards the other's frames as out-of-order forever.
const RESET_FLAG: u8 = 0x40;
const SEQ_MASK: u8 = 0x3f;
/// Outstanding unacknowledged sequenced frames.
const LINK_WINDOW: usize = 4;
/// Exchanges an unacked frame survives before the window retransmits.
const RETRANSMIT_AFTER_EXCHANGES: u8 = 3;
/// In-order frames waiting for the manager to `read()` them.
const INBOX_CAPACITY: usize = 8;
/// Queued outgoing frames per lane.
const LANE_CAPACITY: usize = 8;
/// Sequenced frames sent per exchange; bounds the reply burst the central
/// budgets wire time for.
const FRAMES_PER_EXCHANGE: usize = 4;

/// `true` if sequence `a` precedes `b` in mod-64 arithmetic.
fn seq_before(a: u8, b: u8) -> bool {
    a != b && (b.wrapping_sub(a) & SEQ_MASK) < 32
}

/// Outgoing control-lane messages (link/device state).
///
/// Stored separately from full [`SplitMessage`] so the control deque does not
/// pay for the largest bulk variants (e.g. `Application` or `FirmwareChunk`).
#[derive(Debug, Clone)]
enum ControlMessage {
    LedState(bool),
    ConnectionStatus(rmk_types::connection::ConnectionStatus),
    Address([u8; 6]),
    ClearPeer,
    KeyboardIndicator(u8),
    Layer(u8),
    TransportOverride { generation: u8, mode: u8 },
    TransportOverrideAck(u8),
}

impl From<ControlMessage> for SplitMessage {
    fn from(message: ControlMessage) -> Self {
        match message {
            ControlMessage::LedState(v) => SplitMessage::LedState(v),
            ControlMessage::ConnectionStatus(s) => SplitMessage::ConnectionStatus(s),
            ControlMessage::Address(a) => SplitMessage::Address(a),
            ControlMessage::ClearPeer => SplitMessage::ClearPeer,
            ControlMessage::KeyboardIndicator(v) => SplitMessage::KeyboardIndicator(v),
            ControlMessage::Layer(v) => SplitMessage::Layer(v),
            ControlMessage::TransportOverride { generation, mode } => {
                SplitMessage::TransportOverride { generation, mode }
            }
            ControlMessage::TransportOverrideAck(v) => SplitMessage::TransportOverrideAck(v),
        }
    }
}

/// Outgoing input-lane messages (latency-sensitive key/pointing/battery events).
#[derive(Debug, Clone)]
enum InputMessage {
    Key(crate::event::KeyboardEvent),
    Pointing(crate::event::PointingEvent),
    #[cfg(feature = "_ble")]
    BatteryStatus(crate::event::BatteryStatusEvent),
}

impl From<InputMessage> for SplitMessage {
    fn from(message: InputMessage) -> Self {
        match message {
            InputMessage::Key(e) => SplitMessage::Key(e),
            InputMessage::Pointing(e) => SplitMessage::Pointing(e),
            #[cfg(feature = "_ble")]
            InputMessage::BatteryStatus(e) => SplitMessage::BatteryStatus(e),
        }
    }
}

/// Which outgoing lane a message belongs to. Control messages change link or
/// device state and are few; input events are latency-sensitive; everything
/// else — including application variants this module never names — is bulk
/// and subject to credit.
enum Lane {
    Control,
    Input,
    Bulk,
}

fn lane_of(message: &SplitMessage) -> Lane {
    match message {
        SplitMessage::Key(_) | SplitMessage::Pointing(_) => Lane::Input,
        #[cfg(feature = "_ble")]
        SplitMessage::BatteryStatus(_) => Lane::Input,
        SplitMessage::LedState(_)
        | SplitMessage::ConnectionStatus(_)
        | SplitMessage::Address(_)
        | SplitMessage::ClearPeer
        | SplitMessage::KeyboardIndicator(_)
        | SplitMessage::Layer(_)
        | SplitMessage::TransportOverride { .. }
        | SplitMessage::TransportOverrideAck(_) => Lane::Control,
        _ => Lane::Bulk,
    }
}

struct LinkEndpoint {
    next_seq: u8,
    unacked: Deque<(u8, SplitMessage), LINK_WINDOW>,
    /// Next in-order sequence this side accepts.
    expected: u8,
    peer_credit: u8,
    /// How many frames at the head of `unacked` are marked for resend.
    resend: usize,
    exchanges_without_ack: u8,
    control: Deque<ControlMessage, LANE_CAPACITY>,
    input: Deque<InputMessage, LANE_CAPACITY>,
    bulk: Deque<SplitMessage, LANE_CAPACITY>,
    inbox: Deque<SplitMessage, INBOX_CAPACITY>,
}

impl LinkEndpoint {
    fn new() -> Self {
        Self {
            next_seq: 0,
            unacked: Deque::new(),
            expected: 0,
            peer_credit: 0,
            resend: 0,
            exchanges_without_ack: 0,
            control: Deque::new(),
            input: Deque::new(),
            bulk: Deque::new(),
            inbox: Deque::new(),
        }
    }

    fn enqueue(&mut self, message: &SplitMessage) -> Result<(), SplitDriverError> {
        let pushed = match message {
            SplitMessage::Key(e) => self.input.push_back(InputMessage::Key(*e)).is_ok(),
            SplitMessage::Pointing(e) => self.input.push_back(InputMessage::Pointing(*e)).is_ok(),
            #[cfg(feature = "_ble")]
            SplitMessage::BatteryStatus(e) => self.input.push_back(InputMessage::BatteryStatus(*e)).is_ok(),
            SplitMessage::LedState(v) => self.control.push_back(ControlMessage::LedState(*v)).is_ok(),
            SplitMessage::ConnectionStatus(s) => {
                self.control.push_back(ControlMessage::ConnectionStatus(s.clone())).is_ok()
            }
            SplitMessage::Address(a) => self.control.push_back(ControlMessage::Address(*a)).is_ok(),
            SplitMessage::ClearPeer => self.control.push_back(ControlMessage::ClearPeer).is_ok(),
            SplitMessage::KeyboardIndicator(v) => self.control.push_back(ControlMessage::KeyboardIndicator(*v)).is_ok(),
            SplitMessage::Layer(v) => self.control.push_back(ControlMessage::Layer(*v)).is_ok(),
            SplitMessage::TransportOverride { generation, mode } => self
                .control
                .push_back(ControlMessage::TransportOverride {
                    generation: *generation,
                    mode: *mode,
                })
                .is_ok(),
            SplitMessage::TransportOverrideAck(v) => {
                self.control.push_back(ControlMessage::TransportOverrideAck(*v)).is_ok()
            }
            other => self.bulk.push_back(other.clone()).is_ok(),
        };
        if pushed {
            Ok(())
        } else {
            Err(SplitDriverError::SerialError)
        }
    }

    fn unacked_at(&self, index: usize) -> &(u8, SplitMessage) {
        let (head, tail) = self.unacked.as_slices();
        if index < head.len() {
            &head[index]
        } else {
            &tail[index - head.len()]
        }
    }

    /// Apply the peer's header: pop everything it acknowledges and adopt its
    /// credit.
    fn on_header(&mut self, ack: u8, credit: u8) {
        let mut progressed = false;
        while let Some((seq, _)) = self.unacked.front() {
            if seq_before(*seq, ack) {
                self.unacked.pop_front();
                self.resend = self.resend.saturating_sub(1);
                progressed = true;
            } else {
                break;
            }
        }
        if progressed {
            self.exchanges_without_ack = 0;
        }
        self.peer_credit = credit;
    }

    /// Accept a sequenced frame if it is in order and there is room to hold
    /// it. Out-of-order and unstowable frames are dropped unacknowledged, so
    /// the peer retransmits them.
    fn accept(&mut self, seq: u8, message: SplitMessage) {
        if seq != self.expected {
            return;
        }
        if self.inbox.push_back(message).is_err() {
            return;
        }
        self.expected = (self.expected + 1) & SEQ_MASK;
    }

    fn credit(&self) -> u8 {
        (INBOX_CAPACITY - self.inbox.len()) as u8
    }

    /// Indices into [`Self::unacked`] for the sequenced frames to transmit this
    /// exchange: retransmissions first, then fresh traffic while the window and
    /// the peer's credit allow.
    fn fill_burst(&mut self) -> heapless::Vec<u8, FRAMES_PER_EXCHANGE> {
        let mut out = heapless::Vec::new();
        if !self.unacked.is_empty() && self.exchanges_without_ack >= RETRANSMIT_AFTER_EXCHANGES {
            self.resend = self.unacked.len();
            self.exchanges_without_ack = 0;
            counters::bump(&counters::RETRANSMITS);
        }
        let mut resend_left = self.resend;
        for idx in 0..self.unacked.len() {
            if resend_left == 0 || out.is_full() {
                break;
            }
            let _ = out.push(idx as u8);
            resend_left -= 1;
        }
        self.resend = resend_left;
        while !out.is_full() && !self.unacked.is_full() {
            let next: SplitMessage = if let Some(m) = self.control.pop_front() {
                m.into()
            } else if let Some(m) = self.input.pop_front() {
                m.into()
            } else if self.peer_credit > 0 {
                match self.bulk.pop_front() {
                    Some(m) => {
                        self.peer_credit -= 1;
                        m
                    }
                    None => break,
                }
            } else {
                break;
            };
            let seq = self.next_seq;
            self.next_seq = (self.next_seq + 1) & SEQ_MASK;
            let idx = self.unacked.len() as u8;
            let _ = self.unacked.push_back((seq, next));
            let _ = out.push(idx);
        }
        if !self.unacked.is_empty() {
            self.exchanges_without_ack = self.exchanges_without_ack.saturating_add(1);
        }
        out
    }

    /// Zero the sequence state for a fresh session. Unacknowledged frames
    /// are dropped rather than replayed: a session boundary means a peer
    /// rebooted or the link deadlocked, and the layers above re-sync their
    /// state on link-up anyway.
    fn reset(&mut self) {
        self.next_seq = 0;
        self.expected = 0;
        self.unacked.clear();
        self.resend = 0;
        self.exchanges_without_ack = 0;
    }

    /// Drop everything queued for or received from the old session. Nothing
    /// survives an epoch: a key event, override, or snapshot that was still
    /// queued when the session ended belongs to a state the peer no longer
    /// has, and the layers above re-send their snapshots on link-up.
    fn clear_queues(&mut self) {
        self.control.clear();
        self.input.clear();
        self.bulk.clear();
        self.inbox.clear();
    }

    /// A control-lane message is still queued or awaiting acknowledgement.
    fn control_outstanding(&self) -> bool {
        !self.control.is_empty() || self.unacked.iter().any(|(_, m)| matches!(lane_of(m), Lane::Control))
    }
}

/// Serial framing for BOTH split central and peripheral.
///
/// Wire format: one message per frame,
/// `cobs(link_header ++ postcard(message) ++ crc32_le)` terminated by a zero
/// sentinel. The CRC lets a receiver drop frames that were truncated or
/// corrupted on the bus; the sentinel gives it a resync point.
pub(crate) struct SerialSplitDriver<S> {
    serial: S,
    buffer: [u8; SPLIT_MESSAGE_MAX_SIZE * 2],
    n_bytes_part: usize,
}

impl<S> SerialSplitDriver<S> {
    pub(crate) fn new(serial: S) -> Self {
        Self {
            serial,
            buffer: [0_u8; SPLIT_MESSAGE_MAX_SIZE * 2],
            n_bytes_part: 0,
        }
    }
}

/// Decode one sentinel-delimited frame: COBS-decode in place, verify the
/// trailing CRC-32, then split the link header off the payload.
fn decode_frame(frame: &mut [u8]) -> Result<(u8, u8, u8, SplitMessage), SplitDriverError> {
    let decoded_len = cobs::decode_in_place(frame).map_err(|_| SplitDriverError::SerializeError)?;
    let Some(payload_len) = decoded_len.checked_sub(4) else {
        return Err(SplitDriverError::SerializeError);
    };
    let (payload, crc_bytes) = frame[..decoded_len].split_at(payload_len);
    let expected = u32::from_le_bytes(crc_bytes.try_into().unwrap());
    if crate::crc32::crc32(payload) != expected {
        error!("Split frame CRC mismatch, dropping frame");
        return Err(SplitDriverError::SerializeError);
    }
    if payload.len() < LINK_HEADER {
        return Err(SplitDriverError::SerializeError);
    }
    let message = postcard::from_bytes(&payload[LINK_HEADER..]).map_err(|e| {
        error!("Postcard deserialize split message error: {}", e);
        SplitDriverError::SerializeError
    })?;
    Ok((payload[0], payload[1], payload[2], message))
}

impl<S: Read> SerialSplitDriver<S> {
    /// Read one framed message with its link header.
    async fn read_frame(&mut self) -> Result<(u8, u8, u8, SplitMessage), SplitDriverError> {
        // Check the buffer *before* reading: a prior read may have pulled in
        // more than one complete frame, and the next one is already waiting
        // in `self.buffer[..self.n_bytes_part]`.
        let sentinel_index = loop {
            if let Some(index) = self.buffer[..self.n_bytes_part].iter().position(|&b| b == SENTINEL) {
                break index;
            }
            if self.n_bytes_part >= self.buffer.len() {
                // Sentinel-free garbage filled the buffer; drop it all.
                self.n_bytes_part = 0;
                return Err(SplitDriverError::SerializeError);
            }
            let n_bytes = self
                .serial
                .read(&mut self.buffer[self.n_bytes_part..])
                .await
                .map_err(|_e| {
                    counters::bump(&counters::RX_ERRORS);
                    self.n_bytes_part = 0;
                    SplitDriverError::SerialError
                })?;
            if n_bytes == 0 {
                return Err(SplitDriverError::EmptyMessage);
            }
            counters::add_rx(n_bytes);
            self.n_bytes_part += n_bytes;
        };

        let result = decode_frame(&mut self.buffer[..sentinel_index]);
        counters::bump(if result.is_ok() {
            &counters::FRAMES_OK
        } else {
            &counters::FRAMES_BAD
        });
        // Consume the frame and its sentinel, keeping any following bytes.
        self.buffer.copy_within(sentinel_index + 1..self.n_bytes_part, 0);
        self.n_bytes_part -= sentinel_index + 1;

        result
    }
}

/// Serialize, CRC-32, COBS-encode, and sentinel-terminate one frame into `frame`.
///
/// Not inlined so `raw` stays out of `write_frame`'s async state machine across
/// `serial.write().await`.
#[inline(never)]
fn encode_frame(
    ctrl: u8,
    ack: u8,
    credit: u8,
    message: &SplitMessage,
    frame: &mut [u8; SPLIT_MESSAGE_MAX_SIZE],
) -> Result<usize, SplitDriverError> {
    let mut raw = [0_u8; SPLIT_MESSAGE_MAX_SIZE];
    raw[0] = ctrl;
    raw[1] = ack;
    raw[2] = credit;
    let payload_len = LINK_HEADER
        + postcard::to_slice(message, &mut raw[LINK_HEADER..])
            .map_err(|e| {
                error!("Postcard serialize split message error: {}", e);
                SplitDriverError::SerializeError
            })?
            .len();
    let crc = crate::crc32::crc32(&raw[..payload_len]);
    raw[payload_len..payload_len + 4].copy_from_slice(&crc.to_le_bytes());
    let encoded_len = cobs::encode(&raw[..payload_len + 4], frame);
    frame[encoded_len] = SENTINEL;
    Ok(encoded_len + 1)
}

impl<S: Write> SerialSplitDriver<S> {
    /// Write one framed message with a link header.
    async fn write_frame(
        &mut self,
        ctrl: u8,
        ack: u8,
        credit: u8,
        message: &SplitMessage,
    ) -> Result<usize, SplitDriverError> {
        let mut frame = [0_u8; SPLIT_MESSAGE_MAX_SIZE];
        let len = encode_frame(ctrl, ack, credit, message, &mut frame)?;
        let bytes = &frame[..len];
        counters::bump(&counters::TX_FRAMES);

        let mut remaining_bytes = bytes.len();
        while remaining_bytes > 0 {
            let sent_bytes = self
                .serial
                .write(&bytes[bytes.len() - remaining_bytes..])
                .await
                .map_err(|_e| SplitDriverError::SerialError)?;
            remaining_bytes -= sent_bytes;
        }
        counters::bump(&counters::TX_DONE);
        Ok(bytes.len())
    }
}

impl<S: Read> SplitReader for SerialSplitDriver<S> {
    async fn read(&mut self) -> Result<SplitMessage, SplitDriverError> {
        let (_, _, _, message) = self.read_frame().await?;
        Ok(message)
    }
}

impl<S: Write> SplitWriter for SerialSplitDriver<S> {
    async fn write(&mut self, message: &SplitMessage) -> Result<usize, SplitDriverError> {
        // The full-duplex transports need no sequencing: nothing shares
        // their wire, so the header is inert.
        self.write_frame(0, 0, u8::MAX, message).await
    }
}

const HALF_DUPLEX_POLL_INTERVAL: Duration = Duration::from_millis(1);
/// How long the peripheral waits after a poll before answering, so the
/// central's receiver is provably enabled before the reply's first byte.
const HALF_DUPLEX_REPLY_GAP: Duration = Duration::from_millis(2);
/// Scheduling and interrupt latency allowed on top of pure wire time for
/// every reply deadline.
const HALF_DUPLEX_REPLY_SLACK: Duration = Duration::from_millis(3);
/// Poll bytes that may still be leaving a TX FIFO when the write returns.
/// A poll encodes to ten bytes.
const HALF_DUPLEX_POLL_BYTES: u32 = 16;
/// Baud rate assumed when the board does not configure one.
pub const HALF_DUPLEX_DEFAULT_BAUD: u32 = 115_200;
/// Exchanges a control-lane write waits for its acknowledgement before
/// reporting the link dead.
const CONTROL_ACK_EXCHANGES: usize = 32;
/// Wall-clock bound on a peripheral flushing a control message, for a
/// central that has stopped polling.
const CONTROL_FLUSH_TIMEOUT: Duration = Duration::from_millis(500);
/// Consecutive answered exchanges that leave the oldest frame unacknowledged
/// before the central gives the session up as lost.
const STUCK_ACK_EXCHANGES: u8 = 24;
/// Exchanges the central spends getting a poll answered before it stops
/// using the bus.
const FLUSH_EXCHANGES: usize = 4;
/// Consecutive unanswered exchanges before the central reports the wired
/// peripheral gone and renegotiates the session once it answers again.
const PEER_LOST_EXCHANGES: u8 = 64;

/// Wire-time budget of one half-duplex exchange, derived from the baud rate
/// so the receive phase outlasts the longest valid reply burst.
#[derive(Clone, Copy)]
pub(crate) struct HalfDuplexTiming {
    /// From the poll's write returning until its first reply frame is
    /// complete: poll bytes still in flight, the reply gap, one full frame,
    /// and slack.
    first_frame: Duration,
    /// Allowance for each further frame of a burst.
    next_frame: Duration,
    /// Longest valid burst: a full window of data frames plus the
    /// terminator, after the gap.
    burst: Duration,
}

impl HalfDuplexTiming {
    pub(crate) fn from_baud(baud: u32) -> Self {
        // 8N1: ten bit times per byte.
        let byte = Duration::from_micros(10_000_000u64.div_ceil(baud.max(1) as u64));
        let frame = byte * SPLIT_MESSAGE_MAX_SIZE as u32;
        let poll = byte * HALF_DUPLEX_POLL_BYTES;
        Self {
            first_frame: poll + HALF_DUPLEX_REPLY_GAP + frame + HALF_DUPLEX_REPLY_SLACK,
            next_frame: frame + HALF_DUPLEX_REPLY_SLACK,
            burst: poll + HALF_DUPLEX_REPLY_GAP + frame * (FRAMES_PER_EXCHANGE as u32 + 1) + HALF_DUPLEX_REPLY_SLACK,
        }
    }
}

/// Central side of the polled half-duplex bus.
///
/// The central is the only side that transmits unprompted. All wire I/O
/// happens inside [`Self::exchange`]: one exchange transmits queued frames
/// and a poll, then listens until the peripheral's burst terminator. The
/// manager's `write()` only enqueues (control writes also drive exchanges
/// until acknowledged), so its select cancelling `read()` can neither lose
/// frames nor collide with a reply.
pub(crate) struct HalfDuplexCentralDriver<S> {
    serial: SerialSplitDriver<S>,
    link: LinkEndpoint,
    /// Peripheral slot whose connected state this driver reports: up once
    /// the peripheral answers the session handshake, down after
    /// [`PEER_LOST_EXCHANGES`] unanswered polls.
    id: usize,
    timing: HalfDuplexTiming,
    silent_exchanges: u8,
    stuck_exchanges: u8,
    /// A poll may have reached the wire whose reply has not been listened
    /// out. Set for the whole transmit and receive phases, so an exchange
    /// dropped at any point makes the next one drain the bus before driving
    /// it.
    reply_pending: bool,
    /// The sequence handshake is pending: polls carry [`RESET_FLAG`] and
    /// data transfer waits until the peripheral echoes it.
    session_fresh: bool,
}

impl<S> HalfDuplexCentralDriver<S> {
    pub(crate) fn new(serial: S, id: usize, timing: HalfDuplexTiming) -> Self {
        Self {
            serial: SerialSplitDriver::new(serial),
            link: LinkEndpoint::new(),
            id,
            timing,
            silent_exchanges: 0,
            stuck_exchanges: 0,
            reply_pending: false,
            session_fresh: true,
        }
    }

    /// Start a session: drop whatever the previous one left queued and
    /// restart the sequence handshake at the next exchange. Called whenever
    /// a wired session (re)starts: the peer may have rebooted since the last
    /// one, and stale sequence state would deadlock the link.
    pub(crate) fn begin_session(&mut self) {
        self.link.clear_queues();
        self.link.reset();
        self.session_fresh = true;
    }
}

impl<S: Read + Write> HalfDuplexCentralDriver<S> {
    /// Listen out the reply to the last poll: until the peripheral's
    /// terminator, until the bus stays quiet for a frame time, or until the
    /// longest valid burst has elapsed. Accepted frames land in the link
    /// inbox. A corrupt frame is skipped, not treated as the end of the
    /// burst: the peripheral keeps the bus until its terminator regardless.
    /// A transport fault is reported only once the bus has gone quiet, so
    /// the caller never transmits into the rest of a burst. A peripheral
    /// asking for a handshake has lost the session: that is reported as
    /// [`SplitDriverError::Disconnected`]. Returns how many frames, corrupt
    /// ones included, arrived.
    async fn listen_reply(&mut self) -> Result<usize, SplitDriverError> {
        if !self.reply_pending {
            return Ok(0);
        }
        let end = Instant::now() + self.timing.burst;
        let mut deadline = Instant::now() + self.timing.first_frame;
        let mut frames = 0;
        let mut fault = None;
        loop {
            match with_deadline(deadline, self.serial.read_frame()).await {
                Ok(Ok((ctrl, ack, credit, message))) => {
                    frames += 1;
                    if self.session_fresh {
                        // Nothing from the old session can be trusted; only
                        // the peripheral's reset echo matters.
                        if ctrl & SEQ_FLAG == 0 && ctrl & RESET_FLAG != 0 {
                            self.link.reset();
                            self.session_fresh = false;
                            set_peripheral_connected(self.id, true);
                            break;
                        }
                    } else if ctrl & SEQ_FLAG == 0 && ctrl & RESET_FLAG != 0 {
                        // The peripheral restarted alone and holds none of
                        // this session; its header acknowledges nothing.
                        self.session_fresh = true;
                        set_peripheral_connected(self.id, false);
                        fault = Some(SplitDriverError::Disconnected);
                        break;
                    } else {
                        self.link.on_header(ack, credit);
                        if ctrl & SEQ_FLAG != 0 {
                            self.link.accept(ctrl & SEQ_MASK, message);
                        } else if matches!(message, SplitMessage::HalfDuplexIdle) {
                            break;
                        }
                    }
                }
                Ok(Err(SplitDriverError::SerializeError)) => frames += 1,
                Ok(Err(e)) => fault = Some(e),
                Err(_quiet) => break,
            }
            let now = Instant::now();
            if now >= end {
                break;
            }
            deadline = (now + self.timing.next_frame).min(end);
        }
        self.reply_pending = false;
        match fault {
            Some(e) => Err(e),
            None => Ok(frames),
        }
    }

    /// One full exchange: transmit queued and retransmitted frames plus a
    /// poll, then listen out the reply. Returns `true` if the peripheral
    /// answered at all, and [`SplitDriverError::Disconnected`] once the
    /// session is lost; the exchanges after that renegotiate it.
    async fn exchange(&mut self) -> Result<bool, SplitDriverError> {
        self.listen_reply().await?;
        let burst = if !self.session_fresh {
            self.link.fill_burst()
        } else {
            heapless::Vec::new()
        };
        let oldest_unacked = self.link.unacked.front().map(|(seq, _)| *seq);
        // Set BEFORE the writes: if this future is dropped mid-send the
        // poll may still reach the wire, and the next transmission must not
        // drive over the reply it provokes.
        self.reply_pending = true;
        for idx in burst {
            let (seq, message) = self.link.unacked_at(idx as usize);
            self.serial
                .write_frame(SEQ_FLAG | *seq, self.link.expected, self.link.credit(), message)
                .await?;
        }
        let (ctrl, ack) = if self.session_fresh {
            (RESET_FLAG, 0)
        } else {
            (0, self.link.expected)
        };
        self.serial
            .write_frame(ctrl, ack, self.link.credit(), &SplitMessage::HalfDuplexPoll)
            .await?;
        let answered = self.listen_reply().await? > 0;
        if answered {
            self.silent_exchanges = 0;
            // The retransmit timer restarts on every resend, so it cannot
            // tell a peer that answers without ever acknowledging — one in a
            // different sequence session — from a lossy link.
            let stuck = !self.session_fresh
                && oldest_unacked.is_some()
                && self.link.unacked.front().map(|(seq, _)| *seq) == oldest_unacked;
            self.stuck_exchanges = if stuck { self.stuck_exchanges + 1 } else { 0 };
            if self.stuck_exchanges >= STUCK_ACK_EXCHANGES {
                self.stuck_exchanges = 0;
                self.session_fresh = true;
                set_peripheral_connected(self.id, false);
                return Err(SplitDriverError::Disconnected);
            }
        } else if self.silent_exchanges < PEER_LOST_EXCHANGES {
            self.silent_exchanges += 1;
            if self.silent_exchanges == PEER_LOST_EXCHANGES {
                // Whatever answers next may be a rebooted peer with fresh
                // sequence state; start over with it.
                self.session_fresh = true;
                set_peripheral_connected(self.id, false);
            }
        }
        Ok(answered)
    }
}

impl<S: Read> HalfDuplexCentralDriver<S> {
    /// Consume and discard everything that arrives while this transport is
    /// deselected. An unread UARTE eventually overruns its ring and can wedge
    /// reception; draining also means a resumed session starts from a clean
    /// stream instead of a backlog of stale frames.
    pub(crate) async fn drain(&mut self) {
        loop {
            let _ = self.serial.read_frame().await;
        }
    }
}

impl<S: Read + Write> SplitReader for HalfDuplexCentralDriver<S> {
    async fn read(&mut self) -> Result<SplitMessage, SplitDriverError> {
        loop {
            if let Some(message) = self.link.inbox.pop_front() {
                return Ok(message);
            }
            let active = self.exchange().await?;
            if let Some(message) = self.link.inbox.pop_front() {
                return Ok(message);
            }
            // Only pace out when the peripheral answered nothing: an active
            // link runs at exchange cadence, a quiet one at the interval.
            if !active {
                Timer::after(HALF_DUPLEX_POLL_INTERVAL).await;
            }
        }
    }
}

impl<S: Read + Write> SplitWriter for HalfDuplexCentralDriver<S> {
    async fn write(&mut self, message: &SplitMessage) -> Result<usize, SplitDriverError> {
        let control = matches!(lane_of(message), Lane::Control);
        // A full lane drains only through exchanges, so drive them until the
        // message fits instead of refusing it. The manager treats a write
        // error as droppable, so a refusal here silently severed any
        // application burst larger than one lane: the peripheral staged a
        // snapshot head that never committed, acknowledged nothing, and the
        // central re-sent — and re-lost — the same burst forever.
        while self.link.enqueue(message).is_err() {
            if !self.exchange().await? {
                Timer::after(HALF_DUPLEX_POLL_INTERVAL).await;
            }
        }
        if control {
            // The manager acts on a control send having happened (e.g. it
            // switches transports after a TransportOverride), so drive
            // exchanges here until the peripheral has acknowledged it.
            for _ in 0..CONTROL_ACK_EXCHANGES {
                if !self.link.control_outstanding() {
                    return Ok(SPLIT_MESSAGE_MAX_SIZE);
                }
                if !self.exchange().await? {
                    Timer::after(HALF_DUPLEX_POLL_INTERVAL).await;
                }
            }
            if self.link.control_outstanding() {
                return Err(SplitDriverError::SerialError);
            }
        }
        Ok(SPLIT_MESSAGE_MAX_SIZE)
    }

    /// The peripheral learns what this side has received from the header of
    /// the next frame, and it answers only a poll it decoded. Drive
    /// exchanges until one is answered, so a caller about to stop using the
    /// bus does not leave the peripheral waiting on that acknowledgement.
    async fn flush(&mut self) -> Result<(), SplitDriverError> {
        for _ in 0..FLUSH_EXCHANGES {
            if self.exchange().await? {
                return Ok(());
            }
            Timer::after(HALF_DUPLEX_POLL_INTERVAL).await;
        }
        Err(SplitDriverError::SerialError)
    }
}

/// Peripheral side of the polled half-duplex bus: transmits only in reply to
/// a poll, so it can never collide with the central.
pub(crate) struct HalfDuplexPeripheralDriver<S> {
    serial: SerialSplitDriver<S>,
    link: LinkEndpoint,
    reply_gap: Duration,
    /// Session handshakes served, so a flush can tell that its frame was
    /// dropped by a reset rather than acknowledged.
    resets: u32,
    /// This side's session restarted and the central has not opened a new
    /// one yet. Whatever it sends until then belongs to a session this side
    /// no longer has, and its acknowledgements mean nothing here.
    awaiting_handshake: bool,
}

impl<S> HalfDuplexPeripheralDriver<S> {
    pub(crate) fn new(serial: S) -> Self {
        Self::with_reply_gap(serial, HALF_DUPLEX_REPLY_GAP)
    }

    /// Tests drive this with a zero gap: they run on a clock only the test
    /// advances, so a real gap would never elapse.
    pub(crate) fn with_reply_gap(serial: S, reply_gap: Duration) -> Self {
        Self {
            serial: SerialSplitDriver::new(serial),
            link: LinkEndpoint::new(),
            reply_gap,
            resets: 0,
            awaiting_handshake: true,
        }
    }

    /// Start a session: drop whatever the previous one left queued, and
    /// exchange nothing until the central's handshake opens the new one.
    pub(crate) fn begin_session(&mut self) {
        self.link.clear_queues();
        self.link.reset();
        self.awaiting_handshake = true;
    }
}

impl<S: Read> HalfDuplexPeripheralDriver<S> {
    /// See [`HalfDuplexCentralDriver::drain`].
    pub(crate) async fn drain(&mut self) {
        loop {
            let _ = self.serial.read_frame().await;
        }
    }
}

impl<S: Read + Write> HalfDuplexPeripheralDriver<S> {
    /// Serve one frame from the central: echo a reset, stow a data frame in
    /// the inbox, or answer a poll with a burst and the terminator.
    async fn serve(&mut self) -> Result<(), SplitDriverError> {
        let (ctrl, ack, credit, message) = self.serial.read_frame().await?;
        let reset = ctrl & SEQ_FLAG == 0 && ctrl & RESET_FLAG != 0;
        if reset {
            // Fresh session: start from empty queues and zeroed sequence
            // state.
            self.link.reset();
            self.link.clear_queues();
            self.resets = self.resets.wrapping_add(1);
            self.awaiting_handshake = false;
        }
        if reset || self.awaiting_handshake {
            // To a reset poll the flag is the echo that lets the central
            // start sending data; to a plain poll it asks for the handshake
            // this side has not had. Data frames go unanswered either way.
            if ctrl & SEQ_FLAG == 0 {
                if self.reply_gap.as_ticks() != 0 {
                    Timer::after(self.reply_gap).await;
                }
                self.serial
                    .write_frame(RESET_FLAG, 0, self.link.credit(), &SplitMessage::HalfDuplexIdle)
                    .await?;
            }
            return Ok(());
        }
        self.link.on_header(ack, credit);
        if ctrl & SEQ_FLAG != 0 {
            self.link.accept(ctrl & SEQ_MASK, message);
            return Ok(());
        }
        if !matches!(message, SplitMessage::HalfDuplexPoll) {
            return Ok(());
        }
        if self.reply_gap.as_ticks() != 0 {
            Timer::after(self.reply_gap).await;
        }
        let burst = self.link.fill_burst();
        for idx in burst {
            let (seq, reply) = self.link.unacked_at(idx as usize);
            self.serial
                .write_frame(SEQ_FLAG | *seq, self.link.expected, self.link.credit(), reply)
                .await?;
        }
        // The terminator that tells the central the bus is free.
        self.serial
            .write_frame(0, self.link.expected, self.link.credit(), &SplitMessage::HalfDuplexIdle)
            .await
            .map(drop)
    }
}

impl<S: Read + Write> SplitReader for HalfDuplexPeripheralDriver<S> {
    async fn read(&mut self) -> Result<SplitMessage, SplitDriverError> {
        loop {
            if let Some(message) = self.link.inbox.pop_front() {
                return Ok(message);
            }
            self.serve().await?;
        }
    }
}

impl<S: Read + Write> SplitWriter for HalfDuplexPeripheralDriver<S> {
    async fn write(&mut self, message: &SplitMessage) -> Result<usize, SplitDriverError> {
        // Unlike the central, this side cannot drive the bus to make room —
        // it transmits only when polled, and its write arm shares a loop
        // with the read arm that answers those polls, so waiting here would
        // deadlock the link. Refusal stays, but counted: a key event refused
        // here vanishes with no other trace.
        if self.link.enqueue(message).is_err() {
            counters::bump(&counters::LANE_DROPS);
            return Err(SplitDriverError::SerialError);
        }
        Ok(SPLIT_MESSAGE_MAX_SIZE)
    }

    /// This side transmits only when polled, so delivery of a control
    /// message means answering polls until the central's headers have
    /// acknowledged it. Frames the central sends meanwhile are stowed for
    /// `read`. Bounded: a central that stops polling is not waited for. A
    /// session restart discards the message, reported as
    /// [`SplitDriverError::Disconnected`].
    async fn flush(&mut self) -> Result<(), SplitDriverError> {
        let deadline = Instant::now() + CONTROL_FLUSH_TIMEOUT;
        let resets = self.resets;
        for _ in 0..CONTROL_ACK_EXCHANGES {
            if self.resets != resets {
                return Err(SplitDriverError::Disconnected);
            }
            if !self.link.control_outstanding() {
                return Ok(());
            }
            with_deadline(deadline, self.serve())
                .await
                .map_err(|_| SplitDriverError::SerialError)??;
        }
        Err(SplitDriverError::SerialError)
    }
}

#[cfg(test)]
mod tests {
    use core::cell::{Cell, RefCell};
    use core::future::{Future, poll_fn};
    use core::task::Poll;
    use std::collections::VecDeque;
    use std::convert::Infallible;

    use embassy_futures::block_on;
    use embassy_futures::select::{Either, Either3, select, select3};
    use embassy_time::with_timeout;
    use embedded_io_async::ErrorType;

    use super::*;
    use crate::event::{KeyboardEvent, LayerChangeEvent, SubscribableEvent, publish_event};
    use crate::split::selector;

    /// Fake `embedded_io_async::Read`: each `serial.read()` call returns the
    /// next scripted chunk, or a transport error for a `None` entry. Panics
    /// if the driver calls `read()` more times than we scripted — that is
    /// itself a useful assertion.
    struct FakeSerial {
        chunks: VecDeque<Option<Vec<u8>>>,
        read_calls: usize,
        writes: Vec<Vec<u8>>,
    }

    impl FakeSerial {
        fn new<I: IntoIterator<Item = Vec<u8>>>(chunks: I) -> Self {
            Self::scripted(chunks.into_iter().map(Some))
        }

        fn scripted<I: IntoIterator<Item = Option<Vec<u8>>>>(chunks: I) -> Self {
            Self {
                chunks: chunks.into_iter().collect(),
                read_calls: 0,
                writes: Vec::new(),
            }
        }
    }

    impl ErrorType for FakeSerial {
        type Error = embedded_io_async::ErrorKind;
    }

    impl Read for FakeSerial {
        async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
            self.read_calls += 1;
            let chunk = self
                .chunks
                .pop_front()
                .expect("SerialSplitDriver made an unexpected underlying read() call")
                .ok_or(embedded_io_async::ErrorKind::Other)?;
            assert!(
                chunk.len() <= buf.len(),
                "scripted chunk larger than driver's read slice"
            );
            buf[..chunk.len()].copy_from_slice(&chunk);
            Ok(chunk.len())
        }
    }

    impl Write for FakeSerial {
        async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
            self.writes.push(buf.to_vec());
            Ok(buf.len())
        }

        async fn flush(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    /// A peripheral on a wire with real byte times, on the mock clock. Every
    /// write takes its wire time; the reply scripted for the n-th write then
    /// arrives frame by frame, each after the reply gap or its own wire time.
    /// With nothing scripted the bus is silent.
    struct TimedSerial {
        byte: Duration,
        replies: VecDeque<Vec<Vec<u8>>>,
        pending: VecDeque<(Instant, Vec<u8>)>,
        writes: Vec<Vec<u8>>,
    }

    impl TimedSerial {
        fn new<I: IntoIterator<Item = Vec<Vec<u8>>>>(baud: u32, replies: I) -> Self {
            Self {
                byte: Duration::from_micros(10_000_000 / baud as u64),
                replies: replies.into_iter().collect(),
                pending: VecDeque::new(),
                writes: Vec::new(),
            }
        }
    }

    impl ErrorType for TimedSerial {
        type Error = Infallible;
    }

    impl Read for TimedSerial {
        async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
            let arrives = match self.pending.front() {
                Some((at, _)) => *at,
                None => core::future::pending().await,
            };
            Timer::at(arrives).await;
            let (_, frame) = self.pending.pop_front().unwrap();
            buf[..frame.len()].copy_from_slice(&frame);
            Ok(frame.len())
        }
    }

    impl Write for TimedSerial {
        async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
            self.writes.push(buf.to_vec());
            Timer::after(self.byte * buf.len() as u32).await;
            let mut at = Instant::now() + HALF_DUPLEX_REPLY_GAP;
            for frame in self.replies.pop_front().unwrap_or_default() {
                at += self.byte * frame.len() as u32;
                self.pending.push_back((at, frame));
            }
            Ok(buf.len())
        }

        async fn flush(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    fn central<S>(serial: S) -> HalfDuplexCentralDriver<S> {
        HalfDuplexCentralDriver::new(serial, 0, HalfDuplexTiming::from_baud(HALF_DUPLEX_DEFAULT_BAUD))
    }

    /// A peripheral whose session the central has already opened.
    fn peripheral<S>(serial: S) -> HalfDuplexPeripheralDriver<S> {
        let mut driver = HalfDuplexPeripheralDriver::with_reply_gap(serial, Duration::from_ticks(0));
        driver.awaiting_handshake = false;
        driver
    }

    fn encode_with(ctrl: u8, ack: u8, credit: u8, msg: &SplitMessage) -> Vec<u8> {
        let mut raw = [0u8; SPLIT_MESSAGE_MAX_SIZE];
        raw[0] = ctrl;
        raw[1] = ack;
        raw[2] = credit;
        let payload_len = LINK_HEADER + postcard::to_slice(msg, &mut raw[LINK_HEADER..]).unwrap().len();
        let crc = crate::crc32::crc32(&raw[..payload_len]);
        raw[payload_len..payload_len + 4].copy_from_slice(&crc.to_le_bytes());
        let mut frame = vec![0u8; SPLIT_MESSAGE_MAX_SIZE];
        let encoded_len = cobs::encode(&raw[..payload_len + 4], &mut frame);
        frame.truncate(encoded_len);
        frame.push(SENTINEL);
        frame
    }

    fn encode(msg: &SplitMessage) -> Vec<u8> {
        encode_with(0, 0, u8::MAX, msg)
    }

    fn seq_frame(seq: u8, ack: u8, msg: &SplitMessage) -> Vec<u8> {
        encode_with(SEQ_FLAG | seq, ack, u8::MAX, msg)
    }

    fn reset_echo() -> Vec<u8> {
        encode_with(RESET_FLAG, 0, 8, &SplitMessage::HalfDuplexIdle)
    }

    fn decode(bytes: &[u8]) -> (u8, u8, u8, SplitMessage) {
        let mut frame = bytes.to_vec();
        assert_eq!(frame.pop(), Some(SENTINEL), "frame must end with the sentinel");
        decode_frame(&mut frame).unwrap()
    }

    fn decoded_writes(writes: &[Vec<u8>]) -> Vec<(u8, u8, u8, SplitMessage)> {
        writes.iter().map(|w| decode(w)).collect()
    }

    #[test]
    fn central_exchange_polls_and_delivers_reply() {
        // Exchange 1 is the session handshake; exchange 2 carries data.
        let mut reply = seq_frame(0, 0, &SplitMessage::LedState(true));
        reply.extend_from_slice(&encode_with(0, 0, 8, &SplitMessage::HalfDuplexIdle));
        let fake = FakeSerial::new([reset_echo(), reply]);
        let mut driver = central(fake);

        let message = block_on(driver.read()).unwrap();

        assert!(matches!(message, SplitMessage::LedState(true)));
        let writes = decoded_writes(&driver.serial.serial.writes);
        assert_eq!(writes[0].0, RESET_FLAG, "session opens with a reset poll");
        assert!(matches!(writes[0].3, SplitMessage::HalfDuplexPoll));
        assert!(matches!(writes[1].3, SplitMessage::HalfDuplexPoll));
        assert_eq!(writes[1].1, 0, "first data poll expects seq 0");
    }

    #[test]
    fn central_acks_received_frames_on_next_poll() {
        let mut reply = seq_frame(0, 0, &SplitMessage::LedState(true));
        reply.extend_from_slice(&encode_with(0, 0, 8, &SplitMessage::HalfDuplexIdle));
        let mut second = seq_frame(1, 0, &SplitMessage::LedState(false));
        second.extend_from_slice(&encode_with(0, 0, 8, &SplitMessage::HalfDuplexIdle));
        let fake = FakeSerial::new([reset_echo(), reply, second]);
        let mut driver = central(fake);

        let first = block_on(driver.read()).unwrap();
        assert!(matches!(first, SplitMessage::LedState(true)));
        let second = block_on(driver.read()).unwrap();
        assert!(matches!(second, SplitMessage::LedState(false)));

        let writes = decoded_writes(&driver.serial.serial.writes);
        assert_eq!(writes[1].1, 0, "first data poll expects seq 0");
        assert_eq!(writes[2].1, 1, "next poll acknowledges seq 0");
    }

    #[test]
    fn peripheral_replies_only_to_polls_and_sequences_frames() {
        let poll = encode_with(0, 0, 8, &SplitMessage::HalfDuplexPoll);
        let status = rmk_types::connection::ConnectionStatus::default();
        let data = seq_frame(0, 0, &SplitMessage::ConnectionStatus(status.clone()));
        let fake = FakeSerial::new([poll, data]);
        let mut driver = peripheral(fake);

        block_on(driver.write(&SplitMessage::LedState(true))).unwrap();
        assert!(driver.serial.serial.writes.is_empty(), "no unprompted transmissions");

        let message = block_on(driver.read()).unwrap();
        assert!(matches!(message, SplitMessage::ConnectionStatus(_)));

        let writes = decoded_writes(&driver.serial.serial.writes);
        assert_eq!(writes[0].0, SEQ_FLAG, "reply carries seq 0");
        assert!(matches!(writes[0].3, SplitMessage::LedState(true)));
        assert!(matches!(writes[1].3, SplitMessage::HalfDuplexIdle));
    }

    #[test]
    fn unacked_frames_are_retransmitted() {
        // Polls that never acknowledge: after the retransmit threshold the
        // frame is sent again with the same sequence number.
        let poll = |ack: u8| encode_with(0, ack, 8, &SplitMessage::HalfDuplexPoll);
        let stop = seq_frame(
            0,
            0,
            &SplitMessage::ConnectionStatus(rmk_types::connection::ConnectionStatus::default()),
        );
        let fake = FakeSerial::new([poll(0), poll(0), poll(0), poll(0), stop]);
        let mut driver = peripheral(fake);

        block_on(driver.write(&SplitMessage::LedState(true))).unwrap();
        let _ = block_on(driver.read()).unwrap();

        let writes = decoded_writes(&driver.serial.serial.writes);
        let data_frames: Vec<_> = writes
            .iter()
            .filter(|w| matches!(w.3, SplitMessage::LedState(true)))
            .collect();
        assert!(
            data_frames.len() >= 2,
            "unacked frame must be retransmitted, saw {} transmissions",
            data_frames.len()
        );
        for frame in &data_frames {
            assert_eq!(frame.0, SEQ_FLAG, "retransmissions reuse the same sequence");
        }
    }

    #[test]
    fn acknowledged_frames_are_not_retransmitted() {
        let poll = |ack: u8| encode_with(0, ack, 8, &SplitMessage::HalfDuplexPoll);
        let stop = seq_frame(
            0,
            1,
            &SplitMessage::ConnectionStatus(rmk_types::connection::ConnectionStatus::default()),
        );
        let fake = FakeSerial::new([poll(0), poll(1), poll(1), poll(1), stop]);
        let mut driver = peripheral(fake);

        block_on(driver.write(&SplitMessage::LedState(true))).unwrap();
        let _ = block_on(driver.read()).unwrap();

        let writes = decoded_writes(&driver.serial.serial.writes);
        let data_frames = writes
            .iter()
            .filter(|w| matches!(w.3, SplitMessage::LedState(true)))
            .count();
        assert_eq!(data_frames, 1, "acked frame must not be retransmitted");
    }

    #[test]
    fn receiver_drops_out_of_order_and_duplicate_frames() {
        let status = rmk_types::connection::ConnectionStatus::default();
        // seq 1 before seq 0: dropped. Then seq 0 delivered, then a
        // duplicate seq 0 dropped, then seq 1 delivered.
        let f1 = seq_frame(1, 0, &SplitMessage::ConnectionStatus(status.clone()));
        let f0 = seq_frame(0, 0, &SplitMessage::LedState(true));
        let f0_dup = seq_frame(0, 0, &SplitMessage::LedState(true));
        let tail = seq_frame(1, 0, &SplitMessage::ConnectionStatus(status.clone()));
        let fake = FakeSerial::new([f1, f0, f0_dup, tail]);
        let mut driver = peripheral(fake);

        let m1 = block_on(driver.read()).unwrap();
        assert!(matches!(m1, SplitMessage::LedState(true)));
        let m2 = block_on(driver.read()).unwrap();
        assert!(matches!(m2, SplitMessage::ConnectionStatus(_)));
    }

    #[test]
    fn bulk_traffic_respects_peer_credit() {
        // HalfDuplexIdle classifies to the bulk lane (default arm), which
        // makes it a convenient stand-in for application traffic.
        let poll_no_credit = encode_with(0, 0, 0, &SplitMessage::HalfDuplexPoll);
        let poll_credit = encode_with(0, 0, 4, &SplitMessage::HalfDuplexPoll);
        let stop = seq_frame(
            0,
            1,
            &SplitMessage::ConnectionStatus(rmk_types::connection::ConnectionStatus::default()),
        );
        let fake = FakeSerial::new([poll_no_credit, poll_credit, stop]);
        let mut driver = peripheral(fake);

        block_on(driver.write(&SplitMessage::HalfDuplexIdle)).unwrap();
        let _ = block_on(driver.read()).unwrap();

        let writes = decoded_writes(&driver.serial.serial.writes);
        // First burst under zero credit: terminator only, nothing sequenced.
        assert_eq!(writes[0].0 & SEQ_FLAG, 0, "no bulk data under zero credit");
        assert!(matches!(writes[0].3, SplitMessage::HalfDuplexIdle));
        // Once credit arrives, the bulk frame goes out sequenced.
        assert!(
            writes.iter().any(|w| w.0 & SEQ_FLAG != 0),
            "bulk frame flows once credit arrives"
        );
    }

    #[test]
    fn central_write_backpressures_bulk_instead_of_dropping() {
        // Overfill the bulk lane: the ninth write must drive exchanges until
        // space frees rather than refuse (and thereby lose) the message.
        // Scripted: the session handshake echo, a credit grant, then a reply
        // acknowledging the first in-flight window.
        let credit_grant = encode_with(0, 0, 8, &SplitMessage::HalfDuplexIdle);
        let window_ack = encode_with(0, 4, 8, &SplitMessage::HalfDuplexIdle);
        let fake = FakeSerial::new([reset_echo(), credit_grant, window_ack]);
        let mut driver = central(fake);

        for _ in 0..LANE_CAPACITY {
            block_on(driver.write(&SplitMessage::HalfDuplexIdle)).unwrap();
        }
        block_on(driver.write(&SplitMessage::HalfDuplexIdle)).unwrap();

        let writes = decoded_writes(&driver.serial.serial.writes);
        let sequenced = writes.iter().filter(|w| w.0 & SEQ_FLAG != 0).count();
        assert_eq!(sequenced, 4, "one window of bulk frames reached the wire");
        assert_eq!(
            driver.link.bulk.len(),
            LANE_CAPACITY - 4 + 1,
            "the overflow message waited for lane space instead of vanishing"
        );
    }

    #[test]
    fn peripheral_counts_refused_lane_overflow() {
        use core::sync::atomic::Ordering;

        let fake = FakeSerial::new([]);
        let mut driver = peripheral(fake);
        let key = SplitMessage::Key(crate::event::KeyboardEvent::key(0, 0, true));
        for _ in 0..LANE_CAPACITY {
            block_on(driver.write(&key)).unwrap();
        }

        let before = counters::LANE_DROPS.load(Ordering::Relaxed);
        block_on(driver.write(&key)).expect_err("a full input lane refuses the write");

        assert_eq!(
            counters::LANE_DROPS.load(Ordering::Relaxed) - before,
            1,
            "the refusal must be counted — it is the only trace of the loss"
        );
    }

    #[test]
    fn corrupt_frame_is_dropped_and_stream_resyncs() {
        let mut bad = encode(&SplitMessage::LedState(false));
        let idx = bad.len() / 2;
        // Corrupt one mid-frame byte without creating a spurious sentinel.
        bad[idx] = if bad[idx] == 0xFF { 0xFE } else { 0xFF };
        let mut stream = bad;
        stream.extend_from_slice(&encode(&SplitMessage::LedState(true)));

        let fake = FakeSerial::new([stream]);
        let mut drv = SerialSplitDriver::new(fake);

        let err = block_on(drv.read()).expect_err("corrupt frame must not decode");
        assert!(matches!(err, SplitDriverError::SerializeError));

        let msg = block_on(drv.read()).expect("healthy frame after resync");
        assert!(matches!(msg, SplitMessage::LedState(true)));
        assert_eq!(drv.serial.read_calls, 1);
    }

    #[test]
    fn writer_reader_round_trip() {
        let status = rmk_types::connection::ConnectionStatus::new();
        let fake = FakeSerial::new([]);
        let mut writer = SerialSplitDriver::new(fake);
        block_on(writer.write(&SplitMessage::ConnectionStatus(status.clone()))).unwrap();

        let frames = writer.serial.writes.concat();
        let fake = FakeSerial::new([frames]);
        let mut reader = SerialSplitDriver::new(fake);
        let msg = block_on(reader.read()).unwrap();
        match msg {
            SplitMessage::ConnectionStatus(s) => assert_eq!(s, status),
            other => panic!("expected ConnectionStatus, got {:?}", other),
        }
    }

    #[test]
    fn seq_ordering_wraps() {
        assert!(seq_before(0, 1));
        assert!(seq_before(62, 63));
        assert!(seq_before(63, 0));
        assert!(!seq_before(1, 0));
        assert!(!seq_before(0, 0));
        assert!(!seq_before(0, 40));
    }

    /// A peripheral with stale sequence state (its peer rebooted) zeroes on
    /// a reset poll and the link recovers.
    #[test]
    fn reset_poll_zeroes_peripheral_state() {
        let status = rmk_types::connection::ConnectionStatus::default();
        // Advance the peripheral's expected sequence to 3.
        let advance: Vec<Vec<u8>> = (0..3).map(|i| seq_frame(i, 0, &SplitMessage::LedState(true))).collect();
        let reset = encode_with(RESET_FLAG, 0, 8, &SplitMessage::HalfDuplexPoll);
        // After the reset, seq 0 must be accepted again.
        let fresh = seq_frame(0, 0, &SplitMessage::ConnectionStatus(status.clone()));
        let mut chunks = advance;
        chunks.push(reset);
        chunks.push(fresh);
        let fake = FakeSerial::new(chunks);
        let mut driver = peripheral(fake);

        for _ in 0..3 {
            let m = block_on(driver.read()).unwrap();
            assert!(matches!(m, SplitMessage::LedState(true)));
        }
        let m = block_on(driver.read()).unwrap();
        assert!(
            matches!(m, SplitMessage::ConnectionStatus(_)),
            "post-reset seq 0 accepted"
        );

        let writes = decoded_writes(&driver.serial.serial.writes);
        let echo = writes.iter().find(|w| w.0 & RESET_FLAG != 0).expect("reset echoed");
        assert!(matches!(echo.3, SplitMessage::HalfDuplexIdle));
    }

    /// At a slow baud a full reply burst takes far longer than any fixed
    /// millisecond window; the receive phase must still take it whole.
    #[test]
    fn slow_baud_reply_burst_is_received_in_one_exchange() {
        const BAUD: u32 = 9_600;
        let status = rmk_types::connection::ConnectionStatus::default();
        let mut burst: Vec<Vec<u8>> = (0..FRAMES_PER_EXCHANGE as u8)
            .map(|seq| seq_frame(seq, 0, &SplitMessage::ConnectionStatus(status.clone())))
            .collect();
        burst.push(encode_with(0, 0, 8, &SplitMessage::HalfDuplexIdle));
        let burst_bytes: usize = burst.iter().map(Vec::len).sum();
        let wire = TimedSerial::new(BAUD, [vec![reset_echo()], burst]);
        let mut driver = HalfDuplexCentralDriver::new(wire, 0, HalfDuplexTiming::from_baud(BAUD));

        let (first, elapsed) = crate::test_support::test_block_on(async {
            let started = Instant::now();
            let first = driver.read().await.unwrap();
            (first, Instant::now() - started)
        });

        assert!(matches!(first, SplitMessage::ConnectionStatus(_)));
        let wire_time = Duration::from_micros(10_000_000 / BAUD as u64) * burst_bytes as u32;
        assert!(
            elapsed >= wire_time,
            "burst needs {:?} of wire time, read took {:?}",
            wire_time,
            elapsed
        );
        assert_eq!(driver.link.inbox.len(), FRAMES_PER_EXCHANGE - 1, "whole burst accepted");
        assert_eq!(
            driver.serial.serial.writes.len(),
            2,
            "handshake poll and one data poll: nothing transmitted into the burst"
        );
    }

    /// A silent peripheral is given one frame time after the gap, not the
    /// whole burst budget, so idle polling stays responsive.
    #[test]
    fn silent_peripheral_bounds_the_listen_phase() {
        const BAUD: u32 = 9_600;
        let timing = HalfDuplexTiming::from_baud(BAUD);
        let wire = TimedSerial::new(BAUD, [vec![reset_echo()]]);
        let mut driver = HalfDuplexCentralDriver::new(wire, 0, timing);

        let (answered, elapsed) = crate::test_support::test_block_on(async {
            assert!(driver.exchange().await.unwrap(), "handshake answered");
            let started = Instant::now();
            let answered = driver.exchange().await.unwrap();
            (answered, Instant::now() - started)
        });

        assert!(!answered);
        assert!(
            elapsed >= timing.first_frame,
            "listened at least a frame time: {:?}",
            elapsed
        );
        assert!(elapsed < timing.burst, "gave up before the burst budget: {:?}", elapsed);
    }

    /// A corrupt frame mid-burst is skipped; the central keeps listening
    /// until the terminator instead of driving into the rest of the burst.
    #[test]
    fn corrupt_reply_frame_keeps_the_listen_phase_open() {
        let status = rmk_types::connection::ConnectionStatus::default();
        let mut reply = seq_frame(0, 0, &SplitMessage::LedState(true));
        let mut bad = seq_frame(1, 0, &SplitMessage::LedState(false));
        let idx = bad.len() / 2;
        bad[idx] = if bad[idx] == 0xFF { 0xFE } else { 0xFF };
        reply.extend_from_slice(&bad);
        reply.extend_from_slice(&seq_frame(2, 0, &SplitMessage::ConnectionStatus(status.clone())));
        reply.extend_from_slice(&encode_with(0, 0, 8, &SplitMessage::HalfDuplexIdle));
        let fake = FakeSerial::new([reset_echo(), reply]);
        let mut driver = central(fake);

        let first = block_on(driver.read()).expect("the good frame is delivered despite the corrupt one");

        assert!(matches!(first, SplitMessage::LedState(true)));
        assert_eq!(
            driver.serial.n_bytes_part, 0,
            "the burst was consumed through its terminator"
        );
        assert_eq!(
            driver.link.expected, 1,
            "seq 2 after the lost seq 1 is out of order and awaits retransmit"
        );
        assert_eq!(
            driver.serial.serial.writes.len(),
            2,
            "no poll transmitted into the burst"
        );
    }

    /// A transport fault during a burst surfaces only after the bus has gone
    /// quiet; frames that followed the fault are still delivered.
    #[test]
    fn transport_fault_is_reported_after_the_bus_goes_quiet() {
        let mut tail = seq_frame(0, 0, &SplitMessage::LedState(true));
        tail.extend_from_slice(&encode_with(0, 0, 8, &SplitMessage::HalfDuplexIdle));
        let fake = FakeSerial::scripted([Some(reset_echo()), None, Some(tail)]);
        let mut driver = central(fake);

        let err = block_on(driver.read()).expect_err("the fault is reported");
        assert!(matches!(err, SplitDriverError::SerialError));
        assert_eq!(
            driver.serial.serial.writes.len(),
            2,
            "no poll between the fault and the terminator"
        );

        let next = block_on(driver.read()).unwrap();
        assert!(matches!(next, SplitMessage::LedState(true)));
        assert_eq!(
            driver.serial.serial.writes.len(),
            2,
            "delivered from the inbox without a new exchange"
        );
    }

    /// The peripheral's flush answers polls until the central's header has
    /// acknowledged the queued control frame.
    #[test]
    fn peripheral_flush_waits_for_the_control_frame_to_be_acked() {
        let poll = |ack: u8| encode_with(0, ack, 8, &SplitMessage::HalfDuplexPoll);
        let fake = FakeSerial::new([poll(0), poll(1)]);
        let mut driver = peripheral(fake);

        block_on(driver.write(&SplitMessage::TransportOverrideAck(7))).unwrap();
        block_on(driver.flush()).expect("acked by the second poll");

        let writes = decoded_writes(&driver.serial.serial.writes);
        assert!(matches!(writes[0].3, SplitMessage::TransportOverrideAck(7)));
        assert_eq!(driver.serial.serial.chunks.len(), 0, "served exactly the polls needed");
    }

    #[test]
    fn peripheral_flush_gives_up_on_a_central_that_never_acks() {
        let poll = encode_with(0, 0, 8, &SplitMessage::HalfDuplexPoll);
        let fake = FakeSerial::new(std::iter::repeat_n(poll, CONTROL_ACK_EXCHANGES));
        let mut driver = peripheral(fake);

        block_on(driver.write(&SplitMessage::TransportOverrideAck(7))).unwrap();
        block_on(driver.flush()).expect_err("never acknowledged");
        assert!(driver.link.control_outstanding());
    }

    /// The wired slot counts as connected only between the peripheral's
    /// handshake answer and it falling silent.
    #[test]
    fn wired_peripheral_is_connected_only_while_it_answers() {
        use crate::split::driver::any_peripheral_connected;

        const BAUD: u32 = 115_200;
        let wire = TimedSerial::new(BAUD, [vec![reset_echo()]]);
        let mut driver = HalfDuplexCentralDriver::new(wire, 0, HalfDuplexTiming::from_baud(BAUD));
        assert!(!any_peripheral_connected(), "a running driver alone proves nothing");

        crate::test_support::test_block_on(async {
            assert!(driver.exchange().await.unwrap());
            assert!(any_peripheral_connected(), "handshake answered");
            for _ in 0..PEER_LOST_EXCHANGES - 1 {
                assert!(!driver.exchange().await.unwrap());
                assert!(any_peripheral_connected(), "still within the silence allowance");
            }
            assert!(!driver.exchange().await.unwrap());
        });

        assert!(!any_peripheral_connected(), "silent for the whole allowance");
        assert!(driver.session_fresh, "the next answer renegotiates the session");
    }

    /// A session boundary carries nothing over: queued and received frames
    /// of the old session are dropped on both sides.
    #[test]
    fn session_start_drops_the_previous_sessions_queues() {
        let key = SplitMessage::Key(crate::event::KeyboardEvent::key(0, 0, true));
        let mut driver = central(FakeSerial::new([]));
        driver.link.control.push_back(ControlMessage::LedState(true)).unwrap();
        driver.link.bulk.push_back(SplitMessage::HalfDuplexIdle).unwrap();
        driver.link.inbox.push_back(key.clone()).unwrap();
        driver.link.unacked.push_back((0, key)).unwrap();

        driver.begin_session();

        assert!(driver.link.control.is_empty() && driver.link.bulk.is_empty());
        assert!(driver.link.inbox.is_empty() && driver.link.unacked.is_empty());
        assert!(driver.session_fresh);
    }

    #[test]
    fn reset_poll_drops_the_peripherals_stale_queues() {
        let key = SplitMessage::Key(crate::event::KeyboardEvent::key(0, 0, true));
        let reset = encode_with(RESET_FLAG, 0, 8, &SplitMessage::HalfDuplexPoll);
        let fake = FakeSerial::new([reset]);
        let mut driver = peripheral(fake);
        block_on(driver.write(&key)).unwrap();
        driver.link.inbox.push_back(SplitMessage::LedState(true)).unwrap();

        block_on(driver.serve()).unwrap();

        assert!(driver.link.input.is_empty(), "a stale key event is not replayed");
        assert!(driver.link.inbox.is_empty(), "the old session's input is not delivered");
        let writes = decoded_writes(&driver.serial.serial.writes);
        assert_eq!(writes[0].0, RESET_FLAG, "the reset is still echoed");
    }

    /// A reset that drops the frame being flushed is not delivery.
    #[test]
    fn peripheral_flush_fails_when_a_reset_drops_its_frame() {
        let reset = encode_with(RESET_FLAG, 0, 8, &SplitMessage::HalfDuplexPoll);
        let fake = FakeSerial::new([reset]);
        let mut driver = peripheral(fake);

        block_on(driver.write(&SplitMessage::TransportOverrideAck(3))).unwrap();
        block_on(driver.flush()).expect_err("the ack was dropped, not acknowledged");
    }

    // -----------------------------------------------------------------
    // Two-sided simulation: both link drivers joined by one wire, under the
    // real central manager. The peripheral's application is a stand-in
    // because `SplitPeripheral` shares the selector and event statics with
    // the central running in the same process.
    // -----------------------------------------------------------------

    /// Byte time equal to the mock clock's step.
    const SIM_BAUD: u32 = 100_000;

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum Side {
        Central,
        Peripheral,
    }

    type Frame = (u8, u8, u8, SplitMessage);
    type Lose = Box<dyn FnMut(Side, &Frame) -> bool>;

    /// A wire with real byte times on the mock clock. A frame reaches the
    /// other end byte by byte, so a write dropped mid-frame leaves a
    /// truncated frame behind, as a cancelled UARTE transmission does.
    /// `lose` picks frames that never arrive.
    struct Wire {
        to_central: RefCell<VecDeque<u8>>,
        to_peripheral: RefCell<VecDeque<u8>>,
        lose: RefCell<Lose>,
    }

    impl Wire {
        fn new(lose: impl FnMut(Side, &Frame) -> bool + 'static) -> Self {
            Self {
                to_central: RefCell::new(VecDeque::new()),
                to_peripheral: RefCell::new(VecDeque::new()),
                lose: RefCell::new(Box::new(lose)),
            }
        }

        fn end(&self, side: Side) -> WireEnd<'_> {
            WireEnd { wire: self, side }
        }
    }

    struct WireEnd<'a> {
        wire: &'a Wire,
        side: Side,
    }

    impl ErrorType for WireEnd<'_> {
        type Error = Infallible;
    }

    impl Read for WireEnd<'_> {
        async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
            let rx = match self.side {
                Side::Central => &self.wire.to_central,
                Side::Peripheral => &self.wire.to_peripheral,
            };
            poll_fn(|_| {
                let mut rx = rx.borrow_mut();
                if rx.is_empty() {
                    return Poll::Pending;
                }
                let n = rx.len().min(buf.len());
                for (slot, byte) in buf.iter_mut().zip(rx.drain(..n)) {
                    *slot = byte;
                }
                Poll::Ready(Ok(n))
            })
            .await
        }
    }

    impl Write for WireEnd<'_> {
        async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
            let lost = (self.wire.lose.borrow_mut())(self.side, &decode(buf));
            let tx = match self.side {
                Side::Central => &self.wire.to_peripheral,
                Side::Peripheral => &self.wire.to_central,
            };
            for &byte in buf {
                Timer::after(Duration::from_micros(10_000_000 / SIM_BAUD as u64)).await;
                if !lost {
                    tx.borrow_mut().push_back(byte);
                }
            }
            Ok(buf.len())
        }

        async fn flush(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct PeripheralLog {
        received: Vec<SplitMessage>,
        /// When the peripheral committed a transport force, and whether the
        /// central had confirmed receiving its acknowledgement by then.
        force: Option<(Instant, Result<(), SplitDriverError>)>,
    }

    /// The peripheral application: records what the central sends, forwards
    /// `outgoing`, and answers a transport force the way `SplitPeripheral`
    /// does before leaving the wire.
    async fn peripheral_app<S: Read + Write>(
        driver: &mut HalfDuplexPeripheralDriver<S>,
        outgoing: &RefCell<VecDeque<SplitMessage>>,
        log: &RefCell<PeripheralLog>,
    ) {
        loop {
            let queued = poll_fn(|_| match outgoing.borrow_mut().pop_front() {
                Some(message) => Poll::Ready(message),
                None => Poll::Pending,
            });
            match select(driver.read(), queued).await {
                Either::First(Ok(SplitMessage::TransportOverride { generation, .. })) => {
                    driver
                        .write(&SplitMessage::TransportOverrideAck(generation))
                        .await
                        .unwrap();
                    let confirmed = driver.flush().await;
                    log.borrow_mut().force = Some((Instant::now(), confirmed));
                    return;
                }
                Either::First(Ok(message)) => log.borrow_mut().received.push(message),
                Either::First(Err(_)) => {}
                Either::Second(message) => {
                    driver.write(&message).await.unwrap();
                }
            }
        }
    }

    async fn settled(what: &str, mut condition: impl FnMut() -> bool) {
        let wait = poll_fn(|_| if condition() { Poll::Ready(()) } else { Poll::Pending });
        if with_timeout(Duration::from_secs(2), wait).await.is_err() {
            panic!("timed out waiting until {what}");
        }
    }

    fn auto_central(wire: &Wire) -> impl Future<Output = ()> + '_ {
        run_auto_half_duplex_peripheral_manager(
            0,
            wire.end(Side::Central),
            SIM_BAUD,
            crate::split::PeripheralMatrixConfig {
                rows: 1,
                cols: 1,
                row_offset: 0,
                col_offset: 0,
            },
            #[cfg(feature = "dfu_split")]
            crate::split::dfu::UpdatePolicy::MatchHash,
        )
    }

    fn connection_syncs(log: &RefCell<PeripheralLog>) -> usize {
        let log = log.borrow();
        log.received
            .iter()
            .filter(|m| matches!(m, SplitMessage::ConnectionStatus(_)))
            .count()
    }

    /// Force BLE over a wired session that is carrying key events. The
    /// central must stay on the cable until the peripheral has seen its own
    /// acknowledgement confirmed: a central that leaves first cuts off the
    /// frame carrying that confirmation.
    fn force_handover(lose: impl FnMut(Side, &Frame) -> bool + 'static) {
        selector::initialize(true);
        let wire = Wire::new(lose);
        let outgoing = RefCell::new(VecDeque::new());
        let log = RefCell::new(PeripheralLog::default());
        let mut keys = KeyboardEvent::subscriber();

        let peripheral = async {
            let mut driver = HalfDuplexPeripheralDriver::new(wire.end(Side::Peripheral));
            peripheral_app(&mut driver, &outgoing, &log).await;
            core::future::pending::<()>().await
        };
        let script = async {
            settled("the session is up", || connection_syncs(&log) == 1).await;
            for pressed in [true, false] {
                outgoing
                    .borrow_mut()
                    .push_back(SplitMessage::Key(KeyboardEvent::key(0, 0, pressed)));
                let key = with_timeout(Duration::from_secs(1), keys.next_message_pure())
                    .await
                    .expect("key events cross the wired link");
                assert_eq!(key, KeyboardEvent::key(0, 0, pressed));
            }

            crate::split::request_transport_force(selector::FORCE_BLE);
            settled("the central applies the force", || {
                selector::forced_mode() == selector::FORCE_BLE
            })
            .await;
            let central_left = Instant::now();
            Timer::after(CONTROL_FLUSH_TIMEOUT * 2).await;
            central_left
        };
        let central_left = crate::test_support::test_block_on(async {
            match select3(auto_central(&wire), peripheral, script).await {
                Either3::Third(at) => at,
                _ => unreachable!(),
            }
        });

        let (committed, confirmed) = log.borrow().force.expect("the peripheral answered the force");
        confirmed.expect("the peripheral saw its acknowledgement confirmed");
        assert!(
            committed <= central_left,
            "the peripheral committed at {committed:?}, after the central left the cable at {central_left:?}"
        );
    }

    #[test]
    fn central_keeps_the_cable_until_the_peripheral_commits_a_force() {
        force_handover(|_, _| false);
    }

    /// The poll confirming the peripheral's acknowledgement is lost.
    #[test]
    fn force_handover_survives_a_lost_confirmation() {
        let mut stage = 0;
        force_handover(move |side, frame| match (stage, side, &frame.3) {
            (0, Side::Peripheral, SplitMessage::TransportOverrideAck(_)) => {
                stage = 1;
                false
            }
            (1, Side::Central, _) => {
                stage = 2;
                true
            }
            _ => false,
        });
    }

    /// The peripheral's acknowledgement itself is lost and retransmitted.
    #[test]
    fn force_handover_survives_a_lost_acknowledgement() {
        let mut lost = false;
        force_handover(move |side, frame| {
            let first_ack =
                !lost && side == Side::Peripheral && matches!(frame.3, SplitMessage::TransportOverrideAck(_));
            lost |= first_ack;
            first_ack
        });
    }

    /// The central applies a force as soon as it reads the acknowledgement,
    /// so a peripheral that has queued one is committed even if the central
    /// never confirms receiving it. Only a session restart, which discards
    /// the acknowledgement unread, cancels.
    // Under `dfu_split` the peripheral reads its own image through linker
    // symbols that only firmware defines.
    #[cfg(not(feature = "dfu_split"))]
    #[test]
    fn peripheral_commits_a_force_once_its_acknowledgement_is_queued() {
        selector::initialize(true);
        let wire = Wire::new(|_, _| false);
        let mut peripheral =
            crate::split::peripheral::SplitPeripheral::new(HalfDuplexPeripheralDriver::new(wire.end(Side::Peripheral)));
        let mut central = SerialSplitDriver::new(wire.end(Side::Central));
        let poll = SplitMessage::HalfDuplexPoll;
        let force = |generation| SplitMessage::TransportOverride {
            generation,
            mode: selector::FORCE_BLE,
        };

        let script = async {
            central.write_frame(RESET_FLAG, 0, 8, &poll).await.unwrap();
            Timer::after_millis(10).await;
            central.write_frame(SEQ_FLAG, 0, 8, &force(1)).await.unwrap();
            central.write_frame(0, 0, 8, &poll).await.unwrap();
            Timer::after_millis(10).await;
            central.write_frame(RESET_FLAG, 0, 8, &poll).await.unwrap();
            Timer::after(CONTROL_FLUSH_TIMEOUT * 2).await;
            assert_eq!(
                selector::forced_mode(),
                selector::FORCE_AUTO,
                "a restarted session never delivered the acknowledgement"
            );

            central.write_frame(SEQ_FLAG, 0, 8, &force(2)).await.unwrap();
            central.write_frame(0, 0, 8, &poll).await.unwrap();
            Timer::after(CONTROL_FLUSH_TIMEOUT * 2).await;
            assert_eq!(
                selector::forced_mode(),
                selector::FORCE_BLE,
                "the central read the acknowledgement and left without confirming it"
            );
        };
        crate::test_support::test_block_on(select(peripheral.run(), script));
    }

    /// A peripheral that restarts alone — a reboot, or a cable-detect flap
    /// only it saw — holds none of the session the central is still running.
    /// The link must renegotiate at once, without waiting for the central to
    /// send something, and the manager must sync its state again.
    #[test]
    fn peripheral_restart_is_renegotiated_and_resynced() {
        selector::initialize(true);
        let wire = Wire::new(|_, _| false);
        let outgoing = RefCell::new(VecDeque::new());
        let log = RefCell::new(PeripheralLog::default());
        let restart: Cell<Option<bool>> = Cell::new(None);
        let mut keys = KeyboardEvent::subscriber();

        let peripheral = async {
            let mut driver = HalfDuplexPeripheralDriver::new(wire.end(Side::Peripheral));
            loop {
                let restarted = poll_fn(|_| match restart.take() {
                    Some(reboot) => Poll::Ready(reboot),
                    None => Poll::Pending,
                });
                match select(peripheral_app(&mut driver, &outgoing, &log), restarted).await {
                    Either::Second(true) => driver = HalfDuplexPeripheralDriver::new(wire.end(Side::Peripheral)),
                    Either::Second(false) => driver.begin_session(),
                    Either::First(()) => unreachable!(),
                }
            }
        };
        let script = async {
            settled("the session is up", || connection_syncs(&log) == 1).await;
            for (session, reboot) in [(1, None), (2, Some(true)), (3, Some(false))] {
                if reboot.is_some() {
                    // Idle first: a control write still awaiting its
                    // acknowledgement would notice the restart by itself.
                    Timer::after_millis(20).await;
                    restart.set(reboot);
                    let wait = poll_fn(|_| {
                        if connection_syncs(&log) == session {
                            Poll::Ready(())
                        } else {
                            Poll::Pending
                        }
                    });
                    with_timeout(Duration::from_millis(100), wait)
                        .await
                        .expect("an idle central renegotiates with the restarted peripheral and syncs again");
                }
                for pressed in [true, false] {
                    outgoing
                        .borrow_mut()
                        .push_back(SplitMessage::Key(KeyboardEvent::key(0, 0, pressed)));
                    let key = with_timeout(Duration::from_secs(1), keys.next_message_pure())
                        .await
                        .expect("key events reach the central");
                    assert_eq!(key, KeyboardEvent::key(0, 0, pressed));
                }
                let layer = session as u8;
                let state = crate::split::SplitLayerState::new(layer, 0, 1 | (1 << layer));
                crate::split::update_layer_state(state);
                publish_event(LayerChangeEvent::new(layer));
                settled("the layer reaches the peripheral", || {
                    log.borrow()
                        .received
                        .iter()
                        .any(|m| matches!(m, SplitMessage::LayerState(actual) if *actual == state))
                })
                .await;
            }
        };
        crate::test_support::test_block_on(select3(auto_central(&wire), peripheral, script));
    }

    /// A peripheral that keeps answering while the oldest frame stays
    /// unacknowledged is not in this session. Retransmitting must not hide
    /// that from the central.
    #[test]
    fn central_restarts_a_session_whose_replies_never_acknowledge() {
        let never_acks = || encode_with(0, 0, 8, &SplitMessage::HalfDuplexIdle);
        let replies = core::iter::once(reset_echo())
            .chain(core::iter::repeat_with(never_acks).take(STUCK_ACK_EXCHANGES as usize))
            .chain([reset_echo()]);
        let mut driver = central(FakeSerial::new(replies));
        block_on(driver.write(&SplitMessage::Key(KeyboardEvent::key(0, 0, true)))).unwrap();

        let err = block_on(driver.read()).expect_err("the session is reported lost");
        assert!(matches!(err, SplitDriverError::Disconnected));

        block_on(driver.exchange()).unwrap();
        let writes = decoded_writes(&driver.serial.serial.writes);
        assert_eq!(writes.last().unwrap().0, RESET_FLAG, "the next exchange renegotiates");
        assert!(!driver.session_fresh, "and the peripheral's echo opens the new session");
    }
}
