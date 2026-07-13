use crate::utils::log_device_label;
use bluer::l2cap::{Security, SecurityLevel, SeqPacket, Socket, SocketAddr};
use bluer::{Address, AddressType, Error, Result};
use log::{debug, error, info};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::{Mutex, mpsc};
use tokio::task::JoinSet;
use tokio::time::{Duration, Instant, sleep};
use tokio_util::sync::CancellationToken;

const PSM_ATT: u16 = 0x001F;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(200);
const SEND_QUEUE_TIMEOUT: Duration = Duration::from_secs(2);

const OPCODE_WRITE_REQUEST: u8 = 0x12;
const OPCODE_READ_REQUEST: u8 = 0x0A;
const OPCODE_HANDLE_VALUE_NTF: u8 = 0x1B;
const OPCODE_WRITE_RESPONSE: u8 = 0x13;
const OPCODE_READ_RESPONSE: u8 = 0x0B;
const OPCODE_ERROR_RESPONSE: u8 = 0x01;
const RESPONSE_TIMEOUT: u64 = 5000;
const MAX_TRANSIENT_SEND_ATTEMPTS: usize = 10;
const SEND_RETRY_BASE_DELAY: Duration = Duration::from_millis(50);

#[repr(u16)]
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ATTHandles {
    AirPodsTransparency = 0x18,
    AirPodsLoudSoundReduction = 0x1B,
    AirPodsHearingAid = 0x2A,
    NothingEverything = 0x8002,
    NothingEverythingRead = 0x8005, // for some reason, and not the same as the write handle
}

#[repr(u16)]
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ATTCCCDHandles {
    Transparency = ATTHandles::AirPodsTransparency as u16 + 1,
    LoudSoundReduction = ATTHandles::AirPodsLoudSoundReduction as u16 + 1,
    HearingAid = ATTHandles::AirPodsHearingAid as u16 + 1,
}

impl TryFrom<ATTHandles> for ATTCCCDHandles {
    type Error = Error;

    fn try_from(handle: ATTHandles) -> std::result::Result<Self, Self::Error> {
        match handle {
            ATTHandles::AirPodsTransparency => Ok(ATTCCCDHandles::Transparency),
            ATTHandles::AirPodsLoudSoundReduction => Ok(ATTCCCDHandles::LoudSoundReduction),
            ATTHandles::AirPodsHearingAid => Ok(ATTCCCDHandles::HearingAid),
            ATTHandles::NothingEverything | ATTHandles::NothingEverythingRead => {
                Err(Error::from(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("No CCCD for {handle:?} handle"),
                )))
            }
        }
    }
}

struct ATTManagerState {
    sender: Option<mpsc::Sender<Vec<u8>>>,
    listeners: HashMap<u16, Vec<mpsc::Sender<Vec<u8>>>>,
    disconnect_subscribers: Vec<mpsc::UnboundedSender<()>>,
}

impl ATTManagerState {
    fn new() -> Self {
        ATTManagerState {
            sender: None,
            listeners: HashMap::new(),
            disconnect_subscribers: Vec::new(),
        }
    }
}

#[derive(Clone)]
pub struct ATTManager {
    state: Arc<Mutex<ATTManagerState>>,
    response_rx: Arc<Mutex<mpsc::Receiver<Vec<u8>>>>,
    response_tx: mpsc::Sender<Vec<u8>>,
    request_lock: Arc<Mutex<()>>,
    tasks: Arc<Mutex<JoinSet<()>>>,
    cancellation_token: CancellationToken,
    owns_task_set: bool,
}

impl ATTManager {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel(8);
        ATTManager {
            state: Arc::new(Mutex::new(ATTManagerState::new())),
            response_rx: Arc::new(Mutex::new(rx)),
            response_tx: tx,
            request_lock: Arc::new(Mutex::new(())),
            tasks: Arc::new(Mutex::new(JoinSet::new())),
            cancellation_token: CancellationToken::new(),
            owns_task_set: true,
        }
    }

    pub fn cancel(&self) {
        self.cancellation_token.cancel();
    }

    pub fn cancellation_token(&self) -> CancellationToken {
        self.cancellation_token.clone()
    }

    pub fn is_connected_now(&self) -> bool {
        !self.cancellation_token.is_cancelled()
    }

    fn worker_clone(&self) -> Self {
        Self {
            state: Arc::clone(&self.state),
            response_rx: Arc::clone(&self.response_rx),
            response_tx: self.response_tx.clone(),
            request_lock: Arc::clone(&self.request_lock),
            tasks: Arc::new(Mutex::new(JoinSet::new())),
            cancellation_token: self.cancellation_token.clone(),
            owns_task_set: false,
        }
    }

    pub async fn connect(&mut self, addr: Address) -> Result<()> {
        info!(
            "ATTManager connecting to {} on PSM {PSM_ATT:#06X}...",
            log_device_label(&addr.to_string())
        );
        debug!("ATT transport address: {addr}");
        let target_sa = SocketAddr::new(addr, AddressType::BrEdr, PSM_ATT);

        let socket = Socket::new_seq_packet()?;
        socket.set_security(Security {
            level: SecurityLevel::Medium,
            key_size: 0,
        })?;
        let seq_packet_result =
            tokio::time::timeout(CONNECT_TIMEOUT, socket.connect(target_sa)).await;
        let seq_packet = match seq_packet_result {
            Ok(Ok(s)) => Arc::new(s),
            Ok(Err(e)) => {
                error!("L2CAP connect failed: {e}");
                return Err(e.into());
            }
            Err(_) => {
                error!("L2CAP connect timed out");
                return Err(Error::from(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "Connection timeout",
                )));
            }
        };

        // Wait for connection to be fully established
        let start = Instant::now();
        loop {
            match seq_packet.peer_addr() {
                Ok(peer) if peer.cid != 0 => break,
                Ok(_) => {}
                Err(e) => {
                    if e.raw_os_error() == Some(107) {
                        // ENOTCONN
                        error!("Peer has disconnected during connection setup.");
                        return Err(e.into());
                    }
                    error!("Error getting peer address: {e}");
                }
            }
            if start.elapsed() >= CONNECT_TIMEOUT {
                error!("Timed out waiting for L2CAP connection to be fully established.");
                return Err(Error::from(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "Connection timeout",
                )));
            }
            sleep(POLL_INTERVAL).await;
        }

        info!(
            "ATT L2CAP connection established with {}",
            log_device_label(&addr.to_string())
        );

        let (tx, rx) = mpsc::channel(128);
        let state = ATTManagerState::new();
        {
            let mut s = self.state.lock().await;
            *s = state;
            s.sender = Some(tx);
        }

        let manager_recv = self.worker_clone();
        let manager_send = self.worker_clone();
        let mut tasks = self.tasks.lock().await;
        while tasks.try_join_next().is_some() {}
        tasks.spawn(recv_thread(manager_recv, seq_packet.clone()));
        tasks.spawn(send_thread(
            manager_send,
            rx,
            seq_packet,
            self.cancellation_token(),
        ));

        Ok(())
    }

    pub async fn register_listener(&self, handle: ATTHandles, tx: mpsc::Sender<Vec<u8>>) {
        let mut state = self.state.lock().await;
        state.listeners.entry(handle as u16).or_default().push(tx);
    }

    pub async fn subscribe_disconnect(&self, tx: mpsc::UnboundedSender<()>) {
        let mut state = self.state.lock().await;
        let disconnected = state.sender.is_none();
        state.disconnect_subscribers.push(tx.clone());
        drop(state);
        if disconnected {
            let _ = tx.send(());
        }
    }

    #[allow(dead_code)]
    pub async fn enable_notifications(&self, handle: ATTHandles) -> Result<()> {
        self.write_cccd(handle.try_into()?, &[0x01, 0x00]).await
    }

    #[allow(dead_code)]
    pub async fn read(&self, handle: ATTHandles) -> Result<Vec<u8>> {
        let lsb = (handle as u16 & 0xFF) as u8;
        let msb = ((handle as u16 >> 8) & 0xFF) as u8;
        let pdu = vec![OPCODE_READ_REQUEST, lsb, msb];
        self.execute_request(&pdu, OPCODE_READ_RESPONSE).await
    }

    pub async fn write(&self, handle: ATTHandles, value: &[u8]) -> Result<()> {
        let lsb = (handle as u16 & 0xFF) as u8;
        let msb = ((handle as u16 >> 8) & 0xFF) as u8;
        let mut pdu = vec![OPCODE_WRITE_REQUEST, lsb, msb];
        pdu.extend_from_slice(value);
        self.execute_request(&pdu, OPCODE_WRITE_RESPONSE).await?;
        Ok(())
    }

    #[allow(dead_code)]
    async fn write_cccd(&self, handle: ATTCCCDHandles, value: &[u8]) -> Result<()> {
        let lsb = (handle as u16 & 0xFF) as u8;
        let msb = ((handle as u16 >> 8) & 0xFF) as u8;
        let mut pdu = vec![OPCODE_WRITE_REQUEST, lsb, msb];
        pdu.extend_from_slice(value);
        self.execute_request(&pdu, OPCODE_WRITE_RESPONSE).await?;
        Ok(())
    }

    async fn send_packet(&self, data: &[u8]) -> Result<()> {
        let sender = self.state.lock().await.sender.clone();
        if let Some(sender) = sender {
            tokio::select! {
                () = self.cancellation_token.cancelled() => Err(Error::from(std::io::Error::new(
                    std::io::ErrorKind::NotConnected,
                    "ATT connection cancelled",
                ))),
                result = tokio::time::timeout(SEND_QUEUE_TIMEOUT, sender.send(data.to_vec())) => match result {
                    Ok(Ok(())) => Ok(()),
                    Ok(Err(error)) => {
                        error!("Failed to send packet to channel: {error}");
                        Err(Error::from(std::io::Error::new(
                            std::io::ErrorKind::NotConnected,
                            "L2CAP send channel closed",
                        )))
                    }
                    Err(_) => Err(Error::from(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "ATT send queue remained full",
                    ))),
                },
            }
        } else {
            error!("Cannot send packet, sender is not available.");
            Err(Error::from(std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "L2CAP stream not connected",
            )))
        }
    }

    async fn execute_request(&self, pdu: &[u8], expected_opcode: u8) -> Result<Vec<u8>> {
        let _request_guard = self.request_lock.lock().await;
        if self.cancellation_token.is_cancelled() {
            return Err(Error::from(std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "ATT connection is closed",
            )));
        }
        self.send_packet(pdu).await?;
        let response = self.read_response().await?;
        let validation = validate_att_response(pdu[0], expected_opcode, &response);
        if validation.is_err() && response_desynchronizes_stream(pdu[0], expected_opcode, &response)
        {
            // A structurally malformed or unrelated response means request/response
            // correlation can no longer be trusted. Keep valid ATT Error Responses
            // usable, but close a desynchronized stream before a late packet can be
            // mistaken for the next serialized request.
            self.cancellation_token.cancel();
        }
        validation.map_err(Error::from)
    }

    async fn read_response(&self) -> Result<Vec<u8>> {
        debug!("Waiting for response...");
        let mut rx = self.response_rx.lock().await;
        match tokio::time::timeout(Duration::from_millis(RESPONSE_TIMEOUT), rx.recv()).await {
            Ok(Some(resp)) => Ok(resp),
            Ok(None) => Err(Error::from(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "Response channel closed",
            ))),
            Err(_) => {
                self.cancellation_token.cancel();
                Err(Error::from(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "ATT response timeout; connection cancelled to prevent response mis-correlation",
                )))
            }
        }
    }
}

impl Drop for ATTManager {
    fn drop(&mut self) {
        if self.owns_task_set && Arc::strong_count(&self.tasks) == 1 {
            self.cancellation_token.cancel();
            if let Ok(mut tasks) = self.tasks.try_lock() {
                tasks.abort_all();
            }
        }
    }
}

async fn recv_thread(manager: ATTManager, sp: Arc<SeqPacket>) {
    let token = manager.cancellation_token();
    let mut buf = vec![0u8; 1024];
    loop {
        let recv_result = tokio::select! {
            () = token.cancelled() => {
                info!("ATT recv thread cancelled.");
                break;
            }
            result = sp.recv(&mut buf) => result,
        };
        match recv_result {
            Ok(0) => {
                info!("Remote closed the connection.");
                break;
            }
            Ok(n) => {
                let data = &buf[..n];
                debug!("Received {n}-byte ATT packet with opcode {:#04x}", data[0]);
                if data.is_empty() {
                    continue;
                }
                if data[0] == OPCODE_HANDLE_VALUE_NTF {
                    if data.len() < 3 {
                        error!("ATT notification packet too short: {} bytes", data.len());
                        continue;
                    }
                    // Notification
                    let handle = u16::from(data[1]) | (u16::from(data[2]) << 8);
                    let value = data[3..].to_vec();
                    let state = manager.state.lock().await;
                    if let Some(listeners) = state.listeners.get(&handle) {
                        for listener in listeners {
                            if let Err(error) = listener.try_send(value.clone()) {
                                debug!(
                                    "Dropping an ATT notification because its bounded listener queue is unavailable: {error}"
                                );
                            }
                        }
                    }
                } else if matches!(
                    data[0],
                    OPCODE_WRITE_RESPONSE | OPCODE_READ_RESPONSE | OPCODE_ERROR_RESPONSE
                ) {
                    if let Err(error) = manager.response_tx.try_send(data.to_vec()) {
                        error!(
                            "Dropping ATT response because response queue is unavailable: {error}"
                        );
                        break;
                    }
                } else {
                    debug!("Ignoring unsolicited ATT opcode {:#04x}", data[0]);
                }
            }
            Err(e) => {
                error!("read error: {e}");
                break;
            }
        }
    }
    finalize_connection(&manager).await;
}

fn validate_att_response(
    request_opcode: u8,
    expected_opcode: u8,
    response: &[u8],
) -> std::io::Result<Vec<u8>> {
    let Some(&opcode) = response.first() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "empty ATT response",
        ));
    };
    if opcode == OPCODE_ERROR_RESPONSE {
        if response.len() != 5 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "malformed ATT Error Response",
            ));
        }
        if response[1] != request_opcode {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "ATT Error Response belongs to opcode {:#04x}, expected {request_opcode:#04x}",
                    response[1]
                ),
            ));
        }
        let handle = u16::from_le_bytes([response[2], response[3]]);
        let error_code = response[4];
        let kind = match error_code {
            0x01 => std::io::ErrorKind::InvalidInput,
            0x02 | 0x03 | 0x05 | 0x08 | 0x0C | 0x0F => std::io::ErrorKind::PermissionDenied,
            0x06 | 0x07 | 0x0D => std::io::ErrorKind::InvalidData,
            _ => std::io::ErrorKind::Other,
        };
        return Err(std::io::Error::new(
            kind,
            format!("ATT error 0x{error_code:02x} for handle 0x{handle:04x}"),
        ));
    }
    if opcode != expected_opcode {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "unexpected ATT response opcode {opcode:#04x}; expected {expected_opcode:#04x}"
            ),
        ));
    }
    if expected_opcode == OPCODE_WRITE_RESPONSE && response.len() != 1 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "malformed ATT Write Response",
        ));
    }
    Ok(response[1..].to_vec())
}

fn response_desynchronizes_stream(
    request_opcode: u8,
    expected_opcode: u8,
    response: &[u8],
) -> bool {
    let Some(&opcode) = response.first() else {
        return true;
    };
    if opcode == OPCODE_ERROR_RESPONSE {
        return response.len() != 5 || response[1] != request_opcode;
    }
    opcode != expected_opcode || (expected_opcode == OPCODE_WRITE_RESPONSE && response.len() != 1)
}

async fn finalize_connection(manager: &ATTManager) {
    let disconnect_subscribers = {
        let mut state = manager.state.lock().await;
        if state.sender.is_none() {
            return;
        }

        state.sender = None;
        state.listeners.clear();

        std::mem::take(&mut state.disconnect_subscribers)
    };

    manager.cancellation_token.cancel();
    for subscriber in disconnect_subscribers {
        let _ = subscriber.send(());
    }
}

async fn send_thread(
    manager: ATTManager,
    mut rx: mpsc::Receiver<Vec<u8>>,
    sp: Arc<SeqPacket>,
    token: CancellationToken,
) {
    let mut transport_failed = false;
    loop {
        let data = tokio::select! {
            () = token.cancelled() => {
                info!("ATT send thread cancelled.");
                break;
            }
            data = rx.recv() => match data {
                Some(data) => data,
                None => break,
            },
        };
        let mut attempt = 1usize;
        loop {
            let result = tokio::select! {
                () = token.cancelled() => break,
                result = sp.send(&data) => result,
            };
            match result {
                Ok(_) => {
                    debug!("Sent {}-byte ATT packet", data.len());
                    break;
                }
                Err(error)
                    if is_transient_not_connected(&error)
                        && attempt < MAX_TRANSIENT_SEND_ATTEMPTS =>
                {
                    log::warn!(
                        "ATT transport is not connected yet; retrying send ({}/{})",
                        attempt + 1,
                        MAX_TRANSIENT_SEND_ATTEMPTS
                    );
                    let backoff = SEND_RETRY_BASE_DELAY.saturating_mul(attempt as u32);
                    tokio::select! {
                        () = token.cancelled() => break,
                        () = sleep(backoff) => {}
                    }
                    attempt += 1;
                }
                Err(error) => {
                    error!("Failed to send ATT data after {attempt} attempt(s): {error}");
                    transport_failed = true;
                    break;
                }
            }
        }
        if transport_failed || token.is_cancelled() {
            break;
        }
    }
    finalize_connection(&manager).await;
    info!("send thread finished.");
}

fn is_transient_not_connected(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::NotConnected || error.raw_os_error() == Some(107)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_write_and_read_responses() {
        assert_eq!(
            validate_att_response(OPCODE_WRITE_REQUEST, OPCODE_WRITE_RESPONSE, &[0x13])
                .expect("write response"),
            Vec::<u8>::new()
        );
        assert_eq!(
            validate_att_response(OPCODE_READ_REQUEST, OPCODE_READ_RESPONSE, &[0x0B, 1, 2])
                .expect("read response"),
            vec![1, 2]
        );
    }

    #[test]
    fn decodes_att_error_response_instead_of_accepting_it() {
        let error = validate_att_response(
            OPCODE_WRITE_REQUEST,
            OPCODE_WRITE_RESPONSE,
            &[
                OPCODE_ERROR_RESPONSE,
                OPCODE_WRITE_REQUEST,
                0x02,
                0x80,
                0x03,
            ],
        )
        .expect_err("ATT error must fail the request");

        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(error.to_string().contains("0x8002"));
    }

    #[test]
    fn rejects_wrong_or_malformed_response_opcodes() {
        assert!(
            validate_att_response(OPCODE_WRITE_REQUEST, OPCODE_WRITE_RESPONSE, &[0x0B]).is_err()
        );
        assert!(
            validate_att_response(OPCODE_WRITE_REQUEST, OPCODE_WRITE_RESPONSE, &[0x13, 0x00])
                .is_err()
        );
    }

    #[test]
    fn only_malformed_or_unrelated_responses_desynchronize_the_stream() {
        assert!(response_desynchronizes_stream(
            OPCODE_WRITE_REQUEST,
            OPCODE_WRITE_RESPONSE,
            &[]
        ));
        assert!(response_desynchronizes_stream(
            OPCODE_WRITE_REQUEST,
            OPCODE_WRITE_RESPONSE,
            &[OPCODE_READ_RESPONSE]
        ));
        assert!(response_desynchronizes_stream(
            OPCODE_WRITE_REQUEST,
            OPCODE_WRITE_RESPONSE,
            &[OPCODE_ERROR_RESPONSE, OPCODE_READ_REQUEST, 0x02, 0x80, 0x03]
        ));
        assert!(!response_desynchronizes_stream(
            OPCODE_WRITE_REQUEST,
            OPCODE_WRITE_RESPONSE,
            &[
                OPCODE_ERROR_RESPONSE,
                OPCODE_WRITE_REQUEST,
                0x02,
                0x80,
                0x03
            ]
        ));
    }

    #[tokio::test]
    async fn disconnect_is_marked_inactive_before_subscribers_are_notified() {
        let manager = ATTManager::new();
        let (sender, _receiver) = mpsc::channel(1);
        manager.state.lock().await.sender = Some(sender);
        let (disconnect_tx, mut disconnect_rx) = mpsc::unbounded_channel();
        manager.subscribe_disconnect(disconnect_tx).await;

        finalize_connection(&manager).await;

        disconnect_rx.recv().await.expect("disconnect notification");
        assert!(!manager.is_connected_now());
    }
}
