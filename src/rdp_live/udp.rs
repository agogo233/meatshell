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

use std::net::SocketAddr;
use std::sync::mpsc;
use std::time::Duration;

use ironrdp_pdu::rdp::multitransport::{MultitransportRequestPdu, RequestedProtocol};
use ironrdp_rdpeudp::ConnectionConfig;
use ironrdp_rdpeudp_tokio::{MultitransportBootstrap, UdpTlsConfig};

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
    send: tokio::sync::mpsc::Sender<Vec<u8>>,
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
        let (send_tx, mut send_rx) = tokio::sync::mpsc::channel(256);
        runtime.spawn(async move {
            while let Some(payload) = transport.recv().await {
                // A zero-length higher-layer payload is not a DVC PDU (those
                // are at least one byte): it is an RDPEMT frame carrying only
                // sub-headers, such as the auto-detect exchange the server
                // starts right after the tunnel comes up. Skipping it limits
                // the queue to payloads the session can actually decode.
                if payload.is_empty() {
                    continue;
                }
                if recv_tx.send(payload).is_err() {
                    break;
                }
            }
        });
        runtime.spawn(async move {
            while let Some(payload) = send_rx.recv().await {
                if sender.send(payload).await.is_err() {
                    break;
                }
            }
        });

        tracing::debug!("rdp-udp: sideband up (reliable UDP + TLS + RDPEMT)");
        Some(Self {
            _runtime: runtime,
            recv: recv_rx,
            send: send_tx,
        })
    }

    /// The next higher-layer DVC payload that arrived over the tunnel, if any.
    pub(crate) fn try_recv(&self) -> Option<Vec<u8>> {
        self.recv.try_recv().ok()
    }

    /// Push a DVC reply back through the tunnel.
    ///
    /// The bridge channel is bounded; if it is momentarily full the reply is
    /// dropped and logged rather than stalling the session thread.
    pub(crate) fn send(&self, payload: Vec<u8>) {
        if self.send.try_send(payload).is_err() {
            tracing::warn!("rdp-udp: reply dropped, sideband is backlogged");
        }
    }
}
