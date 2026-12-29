//! RDP-UDP multitransport sideband.
//!
//! When the server issues its Initiate Multitransport Request offering reliable
//! UDP (`UdpFecR`), this opens a UDP socket alongside the TCP connection and
//! runs the RDPEUDP2 + TLS + RDPEMT tunnel over it. The graphics (EGFX)
//! dynamic channel is then moved onto that tunnel via Soft-Sync, taking the
//! desktop's pixels off TCP — where a VPN's single-queue congestion control
//! and head-of-line blocking cap the session at single-digit frame rates.
//!
//! The tunnel is driven by tokio, but the session thread is plain blocking
//! code. `UdpTunnel` bridges the two with ordinary channels: a background task
//! pulls higher-layer DVC payloads out of the tunnel, and another pushes the
//! replies back in. The session loop just polls the bridge.
//!
//! The auto-detect probes the server starts right after the tunnel comes up
//! ride RDPEMT sub-headers beside the payloads ([MS-RDPBCGR] 1.3.9). The
//! crate passes them through and the application is expected to answer, so
//! the pull task keeps an `AutoDetectResponder` and replies inline — a probe
//! nobody answers leaves the server's bandwidth estimate for this transport
//! stuck at a pessimistic default.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use ironrdp_pdu::rdp::multitransport::{MultitransportRequestPdu, RequestedProtocol};
use ironrdp_rdpemt::{SubHeaderType, TunnelSubHeader};
use ironrdp_rdpeudp::ConnectionConfig;
use ironrdp_rdpeudp_tokio::{MultitransportBootstrap, TunnelMessage, UdpTlsConfig};

use super::autodetect::{sub_header_reply, AutoDetectResponder};

/// The wall-clock time in whole milliseconds, for heartbeat bookkeeping.
fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| u64::try_from(elapsed.as_millis()).ok())
        .unwrap_or(0)
}

/// How long the whole sideband bootstrap (RDPEUDP2 + TLS + RDPEMT) may take
/// before giving up and staying on TCP. The default per-phase timeouts inside
/// the crate add up to well over this, so the outer bound is what a stalled
/// server is held to.
const BOOTSTRAP_TIMEOUT: Duration = Duration::from_secs(30);

/// Whether this request should open the reliable UDP sideband.
///
/// Only `UdpFecR` is handled: the lossy variant (`UdpFecL`) has no
/// implementation in the RDP-UDP crates, so it is always declined rather than
/// opening a tunnel the client cannot actually use.
pub(crate) fn accept_reliable_udp(request: &MultitransportRequestPdu, udp_enabled: bool) -> bool {
    udp_enabled && request.requested_protocol == RequestedProtocol::UdpFecR
}

/// An established RDP-UDP sideband, bridged to the blocking session thread.
///
/// The tokio runtime that drives the RDPEUDP2 / TLS / RDPEMT background tasks
/// is held by this handle; dropping the tunnel — with the session — shuts the
/// sideband down.
pub(crate) struct UdpTunnel {
    _runtime: tokio::runtime::Runtime,
    recv: mpsc::Receiver<Vec<u8>>,
    send: tokio::sync::mpsc::Sender<TunnelMessage>,
    /// Set by the pull task the moment it exits, so a death of the tunnel is
    /// visible to the session without peeking the receive queue.
    down: Arc<AtomicBool>,
    /// Cumulative DVC payloads and bytes the tunnel delivered, for the
    /// session-side heartbeat: frozen-server vs wedged-transport shows up here.
    rx_payloads: Arc<AtomicU64>,
    rx_bytes: Arc<AtomicU64>,
    /// Unix-ms timestamp of the last delivered payload, same purpose.
    last_rx_ms: Arc<AtomicU64>,
    /// Replies the session attempted to push back through the tunnel: queued
    /// into the bridge, which drops on backlog or death with its own warning.
    tx_replies: AtomicU64,
}

impl UdpTunnel {
    /// Open the sideband for `request`, or `None` when it cannot be established.
    ///
    /// `None` is not a failure worth surfacing: the caller declines the
    /// request and the session simply stays on TCP, which is how it worked
    /// before the sideband.
    pub(crate) fn try_bootstrap(
        request: &MultitransportRequestPdu,
        server_addr: SocketAddr,
        server_name: &str,
        udp_enabled: bool,
    ) -> Option<Self> {
        if !accept_reliable_udp(request, udp_enabled) {
            tracing::debug!(
                protocol = ?request.requested_protocol,
                udp_enabled,
                "rdp-udp: sideband declined"
            );
            return None;
        }

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .ok()?;

        let mut bootstrap = MultitransportBootstrap::new(request.clone());
        // The sideband's TLS uses the default permissive certificate policy,
        // matching the primary connection (`upgrade_tls` accepts any cert there
        // too). What protects this channel is the 16-byte `security_cookie`
        // from the request: it binds the sideband to the already-authenticated
        // TCP session, so an on-path attacker cannot open their own tunnel.
        let tls = UdpTlsConfig::new(server_addr.to_string());
        // A borrowing block: `connect` needs `&mut bootstrap`, which must stay
        // alive afterwards for `take_transport`.
        let attempt = runtime.block_on(async {
            tokio::time::timeout(
                BOOTSTRAP_TIMEOUT,
                bootstrap.connect(server_addr, server_name.to_owned(), ConnectionConfig::default(), tls),
            )
            .await
        });

        match attempt {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::warn!("rdp-udp: sideband connect failed ({error}); staying on TCP");
                return None;
            }
            Err(_) => {
                tracing::warn!("rdp-udp: sideband bootstrap timed out; staying on TCP");
                return None;
            }
        }

        let mut transport = bootstrap.take_transport()?;
        let sender = transport.sender();

        // Two background tasks bridge the async tunnel to this blocking thread:
        // one pulls higher-layer DVC payloads out, the other pushes the replies
        // back in. Both run on the single-thread runtime held below.
        //
        // The pull side is a std channel: the session thread drains it with a
        // non-blocking `try_recv`, and the unbounded send never actually blocks
        // the worker. The push side is a tokio channel: the session thread feeds
        // it with a blocking-safe `try_send`, and the task awaits `recv()`.
        let (recv_tx, recv_rx) = mpsc::channel();
        let (send_tx, mut send_rx) = tokio::sync::mpsc::channel::<TunnelMessage>(256);
        // The pull task is the only reader of the tunnel. When it exits — the
        // tunnel died, or the session took its receiver with it — the sideband
        // is over, and the session needs to know that without a blocking read.
        let down = Arc::new(AtomicBool::new(false));
        let down_task = down.clone();
        let rx_payloads = Arc::new(AtomicU64::new(0));
        let rx_bytes = Arc::new(AtomicU64::new(0));
        let last_rx_ms = Arc::new(AtomicU64::new(0));
        let (rx_payloads_task, rx_bytes_task, last_rx_ms_task) =
            (rx_payloads.clone(), rx_bytes.clone(), last_rx_ms.clone());
        runtime.spawn(async move {
            // A bandwidth window counts only what this tunnel delivered, so it
            // lives here, next to the receipts.
            let mut autodetect = AutoDetectResponder::default();
            let sender = transport.sender();
            let alive = loop {
                match transport.recv_message().await {
                    Some(message) => {
                        // Auto-detect probes ride the sub-headers ([MS-RDPBCGR] 1.3.9);
                        // the crate hands them to the application to answer.
                        let mut replies: Vec<TunnelSubHeader> = Vec::new();
                        for sub_header in &message.sub_headers {
                            if sub_header.sub_header_type != SubHeaderType::AutoDetectRequest {
                                continue;
                            }
                            if let Some(data) = sub_header_reply(&mut autodetect, sub_header) {
                                replies.push(TunnelSubHeader {
                                    sub_header_type: SubHeaderType::AutoDetectResponse,
                                    data,
                                });
                            }
                        }
                        if !replies.is_empty() {
                            if sender
                                .send_message(TunnelMessage {
                                    sub_headers: replies,
                                    data: Vec::new(),
                                })
                                .await
                                .is_err()
                            {
                                break false;
                            }
                        }
                        autodetect.record_bytes(message.data.len());
                        // A zero-length higher-layer payload is not a DVC PDU (those
                        // are at least one byte): it is an RDPEMT frame that carried
                        // only sub-headers, which the loop above has already answered.
                        if message.data.is_empty() {
                            continue;
                        }
                        let len = message.data.len();
                        if recv_tx.send(message.data).is_err() {
                            // The session took its receiver with it: the tunnel is
                            // done, and the session already knows it is too.
                            break true;
                        }
                        rx_payloads_task.fetch_add(1, Ordering::Relaxed);
                        rx_bytes_task.fetch_add(len as u64, Ordering::Relaxed);
                        last_rx_ms_task.store(unix_ms(), Ordering::Relaxed);
                    }
                    // The tunnel is over.
                    None => break false,
                }
            };
            if !alive {
                down_task.store(true, Ordering::Release);
            }
        });
        runtime.spawn(async move {
            while let Some(message) = send_rx.recv().await {
                if sender.send_message(message).await.is_err() {
                    break;
                }
            }
        });

        tracing::debug!("rdp-udp: sideband up (reliable UDP + TLS + RDPEMT)");
        Some(Self {
            _runtime: runtime,
            recv: recv_rx,
            send: send_tx,
            down,
            rx_payloads,
            rx_bytes,
            last_rx_ms,
            tx_replies: AtomicU64::new(0),
        })
    }

    /// The next higher-layer DVC payload that arrived over the tunnel, if any.
    pub(crate) fn try_recv(&self) -> Option<Vec<u8>> {
        self.recv.try_recv().ok()
    }

    /// Whether the tunnel itself is over: the pull task sets this the moment it
    /// exits because the sideband died (or its write pump did). An idle tunnel
    /// keeps the flag clear, so this is a death signal, not a silence one.
    pub(crate) fn is_disconnected(&self) -> bool {
        self.down.load(Ordering::Acquire)
    }

    /// Cumulative tunnel counters for the session-side heartbeat: payloads and
    /// bytes delivered, replies pushed back, whether the pull task is gone, and
    /// the Unix-ms timestamp of the last delivered payload.
    pub(crate) fn stats(&self) -> (u64, u64, u64, u64, bool) {
        (
            self.rx_payloads.load(Ordering::Relaxed),
            self.rx_bytes.load(Ordering::Relaxed),
            self.tx_replies.load(Ordering::Relaxed),
            self.last_rx_ms.load(Ordering::Relaxed),
            self.down.load(Ordering::Acquire),
        )
    }

    /// Push a DVC reply back through the tunnel; `true` when the sideband
    /// took it.
    ///
    /// The bridge channel is bounded; if it is full the reply is dropped and
    /// logged rather than stalling the session thread, and the caller keeps
    /// whatever it was trying to say so it can be tried again.
    pub(crate) fn send(&self, payload: Vec<u8>) -> bool {
        self.tx_replies.fetch_add(1, Ordering::Relaxed);
        if let Err(error) = self.send.try_send(TunnelMessage::from(payload)) {
            match error {
                tokio::sync::mpsc::error::TrySendError::Full(_) => {
                    tracing::warn!("rdp-udp: reply dropped, sideband is backlogged");
                }
                tokio::sync::mpsc::error::TrySendError::Closed(_) => {
                    // The write pump exited with the receiver dropped: the
                    // sideband is over, so say so now instead of waiting for
                    // the pull task to notice it separately.
                    self.down.store(true, Ordering::Release);
                    tracing::warn!("rdp-udp: reply dropped, the sideband is down");
                }
            }
            return false;
        }
        true
    }
}
