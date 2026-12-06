use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use socket2::{Domain, Protocol, SockAddr, Socket, Type};
use thiserror::Error;
use tokio::net::UdpSocket;
use zb_crypto::{AntiReplayTracker, CryptoError, SessionAead, ZbAeadCipher, slot_wire_bytes};
use zb_proto::wire::{
    SLOT_OUTER_HEADER_OFFSET, parse_punch_probe, slot_commit_payload, slot_index_inbound_wire,
    slot_write_outer_header,
};
use zb_proto::{
    AEAD_TAG_BYTES, ArenaSlabPool, ChannelId, DEFAULT_MEDIA_UDP_PORT, MAX_MEDIA_UDP_PORT,
    OuterFlags, OuterHeader, PACKET_HEADROOM_BYTES, PACKET_MAX_PAYLOAD_BYTES, PacketSlot,
    ProtoError, PunchProbePacket, build_implicit_nonce,
};

use crate::contract::{NetError, SOCKET_RECV_SEND_BUF_BYTES};

const OUTER_HEADER_BYTES: usize = core::mem::size_of::<OuterHeader>();
const BUFFER_SIZE_FALLBACKS: [usize; 4] = [
    SOCKET_RECV_SEND_BUF_BYTES,
    2 * 1024 * 1024,
    1024 * 1024,
    512 * 1024,
];

/// Differentiated Services Code Point (DSCP) QoS classes mapped to IPv4 TOS / IPv6 TCLASS.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DscpClass {
    Default = 0,
    /// AF41 (DSCP 34) - Multimedia streaming
    Af41 = 34 << 2,
    /// CS4 (DSCP 32) - Real-time interactive video
    Cs4 = 32 << 2,
    /// EF (DSCP 46) - Expedited Forwarding (ultra-low latency input/gaming)
    Ef = 46 << 2,
}

#[derive(Debug, Error)]
pub enum MuxError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("protocol error: {0}")]
    Proto(#[from] ProtoError),
    #[error("crypto error: {0}")]
    Crypto(#[from] CryptoError),
    #[error("session id mismatch: expected {expected:#010x}, got {actual:#010x}")]
    SessionMismatch { expected: u32, actual: u32 },
    #[error("unencrypted packet rejected on encrypted data channel {0:?}")]
    UnencryptedDataRejected(ChannelId),
    #[error("packet direction flag mismatch")]
    DirectionMismatch,
    #[error("encrypted data received without active crypto session")]
    NoActiveSession,
    #[error("arena slab pool exhausted")]
    SlabExhausted,
}

impl From<MuxError> for NetError {
    fn from(err: MuxError) -> Self {
        match err {
            MuxError::Io(e) => NetError::Io(e),
            MuxError::Proto(e) => NetError::Proto(e),
            other => NetError::Signaling(other.to_string()),
        }
    }
}

/// Per-session zero-copy AEAD & 128-bit anti-replay state bound to `SinglePortMux`.
pub struct MuxCryptoSession {
    session_id: u32,
    dir_h2c: bool,
    key_epoch: u32,
    tx_seq: u64,
    tx_cipher: ZbAeadCipher,
    rx_cipher: ZbAeadCipher,
    anti_replay: AntiReplayTracker,
    active_peer_addr: SocketAddr,
    auto_migrate: bool,
}

impl MuxCryptoSession {
    pub fn new(
        session_id: u32,
        dir_h2c: bool,
        key_epoch: u32,
        tx_cipher: ZbAeadCipher,
        rx_cipher: ZbAeadCipher,
        active_peer_addr: SocketAddr,
    ) -> Self {
        Self {
            session_id,
            dir_h2c,
            key_epoch,
            tx_seq: 1,
            tx_cipher,
            rx_cipher,
            anti_replay: AntiReplayTracker::new(),
            active_peer_addr,
            auto_migrate: true,
        }
    }

    /// Configures whether authenticated packets from a new source address immediately
    /// overwrite `active_peer_addr` (`true`) or defer address promotion to `MigrationController`
    /// after `PATH_CHALLENGE` / `PATH_RESPONSE` validation (`false`).
    #[inline]
    pub const fn with_auto_migrate(mut self, enabled: bool) -> Self {
        self.auto_migrate = enabled;
        self
    }

    #[inline]
    pub const fn auto_migrate(&self) -> bool {
        self.auto_migrate
    }

    #[inline]
    pub fn set_auto_migrate(&mut self, enabled: bool) {
        self.auto_migrate = enabled;
    }

    #[inline]
    pub const fn session_id(&self) -> u32 {
        self.session_id
    }

    #[inline]
    pub const fn dir_h2c(&self) -> bool {
        self.dir_h2c
    }

    #[inline]
    pub const fn key_epoch(&self) -> u32 {
        self.key_epoch
    }

    #[inline]
    pub const fn next_tx_seq(&self) -> u64 {
        self.tx_seq
    }

    #[inline]
    pub const fn active_peer_addr(&self) -> SocketAddr {
        self.active_peer_addr
    }

    #[inline]
    pub fn set_active_peer_addr(&mut self, addr: SocketAddr) {
        self.active_peer_addr = addr;
    }

    #[inline]
    pub const fn anti_replay(&self) -> &AntiReplayTracker {
        &self.anti_replay
    }

    #[inline]
    pub fn anti_replay_mut(&mut self) -> &mut AntiReplayTracker {
        &mut self.anti_replay
    }
}

/// Dispatched packet event returned by [`SinglePortMux::recv_dispatch_slot`].
/// For `EncryptedData` and `Handshake`, the plaintext payload resides directly in
/// `slot.buf[PACKET_HEADROOM_BYTES..PACKET_HEADROOM_BYTES + payload_len]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MuxEvent {
    EncryptedData {
        channel: ChannelId,
        outer: OuterHeader,
        full_seq_64: u64,
        payload_len: usize,
        src: SocketAddr,
        migrated: bool,
    },
    Handshake {
        outer: OuterHeader,
        payload_len: usize,
        src: SocketAddr,
    },
    PunchProbe {
        packet: PunchProbePacket,
        src: SocketAddr,
    },
}

/// Single-port UDP multiplexer (default `47990`, stepping `47990..=48010`) supporting
/// first-byte channel routing and zero-copy, zero-allocation in-place AEAD on `PacketSlot`.
pub struct SinglePortMux {
    socket: UdpSocket,
    local_addr: SocketAddr,
    recv_buf_bytes: usize,
    send_buf_bytes: usize,
}

impl SinglePortMux {
    /// Binds on `0.0.0.0`, stepping ports `47990..=48010` on `AddrInUse` with `DscpClass::Cs4`.
    pub fn bind_default() -> Result<Self, NetError> {
        Self::bind_stepping(
            IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            DEFAULT_MEDIA_UDP_PORT,
            MAX_MEDIA_UDP_PORT,
            DscpClass::Cs4,
        )
    }

    /// Binds on `bind_ip`, automatically stepping `start_port..=end_port` when `AddrInUse` occurs.
    pub fn bind_stepping(
        bind_ip: IpAddr,
        start_port: u16,
        end_port: u16,
        dscp: DscpClass,
    ) -> Result<Self, NetError> {
        let mut last_err = None;
        for port in start_port..=end_port {
            let addr = SocketAddr::new(bind_ip, port);
            match Self::bind_explicit(addr, dscp) {
                Ok(mux) => return Ok(mux),
                Err(NetError::Io(err)) if err.kind() == ErrorKind::AddrInUse => {
                    tracing::debug!(port, "UDP media port in use, stepping to next port");
                    last_err = Some(err);
                }
                Err(err) => return Err(err),
            }
        }
        Err(NetError::Io(last_err.unwrap_or_else(|| {
            std::io::Error::new(
                ErrorKind::AddrInUse,
                format!("all UDP ports {start_port}..={end_port} exhausted"),
            )
        })))
    }

    /// Binds an exact `SocketAddr` (supports port `0` for ephemeral OS assignment in tests),
    /// configures `4 MiB` `SO_RCVBUF`/`SO_SNDBUF` (gracefully tolerating OS caps), and applies DSCP QoS.
    pub fn bind_explicit(addr: SocketAddr, dscp: DscpClass) -> Result<Self, NetError> {
        let domain = if addr.is_ipv6() {
            Domain::IPV6
        } else {
            Domain::IPV4
        };
        let sock = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
        let (recv_buf_bytes, send_buf_bytes) = configure_socket_buffers(&sock);
        apply_dscp(&sock, addr.is_ipv6(), dscp);

        sock.bind(&SockAddr::from(addr))?;
        sock.set_nonblocking(true)?;

        let std_sock: std::net::UdpSocket = sock.into();
        let local_addr = std_sock.local_addr()?;
        let socket = UdpSocket::from_std(std_sock)?;

        tracing::debug!(
            %local_addr,
            recv_buf_bytes,
            send_buf_bytes,
            ?dscp,
            "SinglePortMux bound"
        );

        Ok(Self {
            socket,
            local_addr,
            recv_buf_bytes,
            send_buf_bytes,
        })
    }

    #[inline]
    pub const fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    #[inline]
    pub const fn local_port(&self) -> u16 {
        self.local_addr.port()
    }

    #[inline]
    pub const fn recv_buf_bytes(&self) -> usize {
        self.recv_buf_bytes
    }

    #[inline]
    pub const fn send_buf_bytes(&self) -> usize {
        self.send_buf_bytes
    }

    #[inline]
    pub fn socket(&self) -> &UdpSocket {
        &self.socket
    }

    /// Atomically swaps the underlying UDP socket during 0-RTT interface migration
    /// (e.g., Wi-Fi <-> 5G) or Relay-to-P2P promotion, returning the previous socket.
    pub fn swap_socket(&mut self, new_socket: UdpSocket) -> Result<UdpSocket, NetError> {
        let new_local_addr = new_socket.local_addr()?;
        let old_socket = std::mem::replace(&mut self.socket, new_socket);
        self.local_addr = new_local_addr;
        Ok(old_socket)
    }

    /// Consumes this mux and returns the underlying `UdpSocket`.
    #[inline]
    pub fn into_socket(self) -> UdpSocket {
        self.socket
    }

    /// Encrypts the plaintext already residing at `slot.buf[64..64+payload_len]` in-place,
    /// prepends the 12-byte `OuterHeader` at `slot.buf[52..64]`, appends the 16-byte AEAD tag
    /// at `slot.buf[64+payload_len..+16]`, and transmits directly with ZERO heap allocations.
    pub async fn send_encrypted_slot(
        &self,
        session: &mut MuxCryptoSession,
        slot: &mut PacketSlot,
        channel: ChannelId,
        payload_len: usize,
        urgent: bool,
        target: SocketAddr,
    ) -> Result<usize, MuxError> {
        if payload_len > PACKET_MAX_PAYLOAD_BYTES {
            return Err(MuxError::Proto(ProtoError::PayloadTooLarge {
                len: payload_len,
                max: PACKET_MAX_PAYLOAD_BYTES,
            }));
        }

        let full_seq = session.tx_seq;
        let mut flags = OuterFlags::ENCRYPTED;
        if session.dir_h2c {
            flags |= OuterFlags::DIR_H2C;
        }
        if urgent {
            flags |= OuterFlags::URGENT;
        }
        if (session.key_epoch & 1) != 0 {
            flags |= OuterFlags::KEY_PHASE;
        }

        let outer = OuterHeader {
            channel_type: channel as u8,
            flags: flags.bits(),
            hdr_ext: (session.key_epoch as u16) & 0x000F,
            session_id: session.session_id,
            packet_seq: full_seq as u32,
        };

        slot.payload_offset = PACKET_HEADROOM_BYTES as u16;
        slot_commit_payload(slot, payload_len)?;
        slot_write_outer_header(slot, &outer)?;

        let nonce = build_implicit_nonce(session.dir_h2c, session.key_epoch, full_seq);
        let ct_with_tag_len =
            session
                .tx_cipher
                .encrypt_in_place(slot, OUTER_HEADER_BYTES, payload_len, &nonce)?;
        slot.total_wire_len = (OUTER_HEADER_BYTES + ct_with_tag_len) as u32;

        let wire = slot_wire_bytes(slot, OUTER_HEADER_BYTES)?;
        let sent = self.socket.send_to(wire, target).await?;
        session.tx_seq = session.tx_seq.wrapping_add(1);
        Ok(sent)
    }

    /// Acquires a `PacketSlot` from `pool`, invokes `write_payload` directly on the slot's
    /// 64-byte aligned payload region, encrypts in-place, transmits, and guarantees slot release.
    pub async fn send_encrypted_from_pool<F>(
        &self,
        pool: &mut ArenaSlabPool,
        session: &mut MuxCryptoSession,
        channel: ChannelId,
        urgent: bool,
        target: SocketAddr,
        write_payload: F,
    ) -> Result<usize, MuxError>
    where
        F: FnOnce(&mut [u8]) -> Result<usize, MuxError>,
    {
        let idx = pool.acquire().ok_or(MuxError::SlabExhausted)?;
        let res = {
            let slot = pool.slot_mut(idx)?;
            let payload_len = write_payload(
                &mut slot.buf[PACKET_HEADROOM_BYTES..PACKET_HEADROOM_BYTES + PACKET_MAX_PAYLOAD_BYTES],
            )?;
            self.send_encrypted_slot(session, slot, channel, payload_len, urgent, target)
                .await
        };
        let _ = pool.release(idx);
        res
    }

    /// Sends an unencrypted datagram (used for `0xF0` Handshake and `0xF1` PunchProbe).
    pub async fn send_raw(&self, bytes: &[u8], target: SocketAddr) -> Result<usize, NetError> {
        Ok(self.socket.send_to(bytes, target).await?)
    }

    /// Receives a UDP datagram directly into `slot.buf[SLOT_OUTER_HEADER_OFFSET..]`,
    /// dispatches by first-byte `ChannelId`, and for encrypted channels (`0x01..=0x05`) runs
    /// two-phase `pre_check -> decrypt_in_place -> commit` with ZERO heap allocation.
    pub async fn recv_dispatch_slot(
        &self,
        slot: &mut PacketSlot,
        session: Option<&mut MuxCryptoSession>,
    ) -> Result<MuxEvent, MuxError> {
        let (wire_len, src) = self
            .socket
            .recv_from(&mut slot.buf[SLOT_OUTER_HEADER_OFFSET..])
            .await?;
        self.dispatch_inbound_slot(slot, wire_len, src, session)
    }

    /// Synchronous first-byte dispatch + in-place decryption over a datagram already placed at
    /// `slot.buf[SLOT_OUTER_HEADER_OFFSET..SLOT_OUTER_HEADER_OFFSET + wire_len]`.
    pub fn dispatch_inbound_slot(
        &self,
        slot: &mut PacketSlot,
        wire_len: usize,
        src: SocketAddr,
        session: Option<&mut MuxCryptoSession>,
    ) -> Result<MuxEvent, MuxError> {
        if wire_len == 0 {
            return Err(MuxError::Proto(ProtoError::BufferTooSmall {
                expected: 1,
                actual: 0,
            }));
        }
        let max_wire = slot.buf.len().saturating_sub(SLOT_OUTER_HEADER_OFFSET);
        if wire_len > max_wire {
            return Err(MuxError::Proto(ProtoError::PayloadTooLarge {
                len: wire_len,
                max: max_wire,
            }));
        }

        let first_byte = slot.buf[SLOT_OUTER_HEADER_OFFSET];
        let channel = ChannelId::from_u8(first_byte)
            .ok_or(MuxError::Proto(ProtoError::UnknownChannel(first_byte)))?;

        match channel {
            ChannelId::PunchProbe => {
                let raw = &slot.buf[SLOT_OUTER_HEADER_OFFSET..SLOT_OUTER_HEADER_OFFSET + wire_len];
                let (packet, _) = parse_punch_probe(raw)?;
                Ok(MuxEvent::PunchProbe { packet, src })
            }
            ChannelId::Handshake => {
                let outer = slot_index_inbound_wire(slot, wire_len, false)?;
                Ok(MuxEvent::Handshake {
                    outer,
                    payload_len: slot.payload_len as usize,
                    src,
                })
            }
            ChannelId::VideoStream
            | ChannelId::AudioStream
            | ChannelId::RealtimeInput
            | ChannelId::ReliableControl
            | ChannelId::ProbeHeartbeat => {
                let sess = session.ok_or(MuxError::NoActiveSession)?;
                let outer = slot_index_inbound_wire(slot, wire_len, true)?;

                let flags = OuterFlags::from_bits_truncate(outer.flags);
                if !flags.contains(OuterFlags::ENCRYPTED) {
                    return Err(MuxError::UnencryptedDataRejected(channel));
                }
                if outer.session_id != sess.session_id {
                    return Err(MuxError::SessionMismatch {
                        expected: sess.session_id,
                        actual: outer.session_id,
                    });
                }

                let incoming_dir_h2c = flags.contains(OuterFlags::DIR_H2C);
                if incoming_dir_h2c == sess.dir_h2c {
                    return Err(MuxError::DirectionMismatch);
                }

                let full_seq_64 = sess.anti_replay.expand_wire_seq(outer.packet_seq);
                let nonce = build_implicit_nonce(incoming_dir_h2c, sess.key_epoch, full_seq_64);
                let ct_with_tag_len = (slot.payload_len as usize) + AEAD_TAG_BYTES;

                // Two-phase anti-replay + in-place AEAD: pre_check -> decrypt_in_place -> commit.
                let plaintext_len = sess.anti_replay.decrypt_and_commit(
                    &sess.rx_cipher,
                    slot,
                    OUTER_HEADER_BYTES,
                    ct_with_tag_len,
                    &nonce,
                    full_seq_64,
                )?;
                slot.payload_len = plaintext_len as u16;

                let migrated = if sess.active_peer_addr != src {
                    if sess.auto_migrate {
                        sess.active_peer_addr = src;
                    }
                    true
                } else {
                    false
                };

                Ok(MuxEvent::EncryptedData {
                    channel,
                    outer,
                    full_seq_64,
                    payload_len: plaintext_len,
                    src,
                    migrated,
                })
            }
        }
    }
}

fn configure_socket_buffers(sock: &Socket) -> (usize, usize) {
    for &size in &BUFFER_SIZE_FALLBACKS {
        if sock.set_recv_buffer_size(size).is_ok() {
            break;
        }
    }
    for &size in &BUFFER_SIZE_FALLBACKS {
        if sock.set_send_buffer_size(size).is_ok() {
            break;
        }
    }
    let actual_rx = sock.recv_buffer_size().unwrap_or(0);
    let actual_tx = sock.send_buffer_size().unwrap_or(0);
    (actual_rx, actual_tx)
}

fn apply_dscp(sock: &Socket, is_ipv6: bool, dscp: DscpClass) {
    if dscp == DscpClass::Default {
        return;
    }
    if !is_ipv6 {
        if let Err(err) = sock.set_tos(dscp as u32) {
            tracing::debug!(error = %err, ?dscp, "IPv4 DSCP/TOS marking not permitted by OS");
        }
    } else {
        #[cfg(any(
            target_os = "android",
            target_os = "dragonfly",
            target_os = "freebsd",
            target_os = "fuchsia",
            target_os = "linux",
            target_os = "macos",
            target_os = "netbsd",
            target_os = "openbsd"
        ))]
        if let Err(err) = sock.set_tclass_v6(dscp as u32) {
            tracing::debug!(error = %err, ?dscp, "IPv6 DSCP/TCLASS marking not permitted by OS");
        }
    }
}
