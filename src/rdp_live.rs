//! In-process RDP client (#558).
//!
//! Handing the session to an external client (`mstsc`, `xfreerdp`) means the
//! desktop lives in someone else's window, so the tab can only show a card and
//! the connection is one more window to manage. This module speaks RDP itself
//! instead: IronRDP negotiates the session, decodes the graphics updates into an
//! RGBA buffer, and the tab paints that buffer. Input travels back the same way.
//!
//! Everything here blocks and lives on its own thread: the UI thread only ever
//! copies a frame out of a mutex and pushes encoded input into a channel, so a
//! slow server cannot stall the window.

use std::io::Write as _;
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};

use ironrdp_blocking::Framed;
use ironrdp_connector::credssp::{CredsspProcessGenerator, CredsspSequence, KerberosConfig};
use ironrdp_connector::connection_activation::{ConnectionActivationFactory, ConnectionActivationState};
use ironrdp_connector::{
    ClientConnector, ClientConnectorState, ConnectionOutcome, ConnectionResult, ConnectorErrorKind,
    Credentials, MultitransportResult, Sequence as _, ServerName, State as _, Written,
};
use ironrdp_pdu::WriteBuf;
use ironrdp_displaycontrol::client::DisplayControlClient;
use ironrdp_displaycontrol::pdu::MonitorLayoutEntry;
use ironrdp_dvc::pdu::SoftSyncTunnelType;
use ironrdp_dvc::DrdynvcClient;
use ironrdp_pdu::geometry::{InclusiveRectangle, Rectangle as _};
use ironrdp_pdu::gcc::{ConnectionType, KeyboardType, MultiTransportFlags};
use ironrdp_pdu::input::fast_path::{FastPathInputEvent, KeyboardFlags};
use ironrdp_pdu::input::mouse::PointerFlags;
use ironrdp_pdu::input::MousePdu;
use ironrdp_pdu::rdp::capability_sets::{MajorPlatformType, RailSupportLevel};
use ironrdp_pdu::rdp::client_info::{CompressionType, PerformanceFlags, TimezoneInfo};
use ironrdp_session::image::DecodedImage;
use ironrdp_session::{ActiveStage, ActiveStageBuilder, ActiveStageOutput};
use sspi::credssp::ClientState;
use sspi::generator::GeneratorState;
use sspi::network_client::NetworkClient;

use crate::i18n::t;

mod autodetect;
mod udp;
use self::autodetect::flush_probe_summary_if_due;
use self::udp::UdpTunnel;

/// How long a socket read may block before the worker looks for input again.
/// A keystroke waits at most this long, and the server's own frames arrive well
/// within it. Partial PDUs stay in the read buffer, so a timeout in the middle
/// of one costs nothing but a wakeup.
const READ_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(8);

/// The most bare pointer moves the wire gets per second.
///
/// A tab reports every mouse sample, and a high-polling mouse is a thousand of
/// them a second; the far side handles input one event at a time on the same
/// side that is repainting the desktop. Sending all of them puts the move the
/// user is waiting for behind a queue of positions that are already stale,
/// which reads exactly as "the cursor follows the mouse but every click lands
/// late" (#625). Moves are therefore paced — 100 per second is what the system
/// client asks for, and it is more than any window can show. Anything carrying
/// a button is never held back: a click must not wait for the next slot.
const MOVE_INTERVAL: std::time::Duration = std::time::Duration::from_millis(10);

/// The handshake is a conversation with several round trips, so it gets the
/// usual connect budget instead of the polling timeout above.
const HANDSHAKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// How long to wait for a desktop resize to go out before deciding the
/// server cannot honour it: the Display Control channel opens right after the
/// logon, so anything later is a server that will never offer it. The bound
/// also caps the wait for a backlogged sideband or a renegotiation, which
/// close on their own timescales.
const RESIZE_GIVE_UP: std::time::Duration = std::time::Duration::from_secs(5);

/// How long a size switch may take before it is worth a line in the log. A
/// renegotiation is a handful of round trips; this is the point where a server
/// that is not going to answer is worth naming.
const REACTIVATION_WARN: std::time::Duration = std::time::Duration::from_secs(5);

/// When the desktop takes longer than this to come back at the new size, the
/// session is over: the whole connection is parked on that exchange, so the tab
/// shows neither a picture that moves nor a cursor that goes anywhere. Handing
/// the tab a failed card lets the user reconnect instead of typing into a void.
const REACTIVATION_GIVE_UP: std::time::Duration = std::time::Duration::from_secs(20);

/// The most input kept while the desktop renegotiates its size. A switch takes
/// a few dozen milliseconds, so this only bounds a pathological burst.
const MAX_DEFERRED_INPUT: usize = 256;

/// The smallest gap between two pushes. It is not a frame-rate limit: a tail is
/// the end of one repaint, and publishing it immediately lets the frame rate
/// follow the server instead of a client-side clock. This only stops one burst
/// from being announced twice before the reader has moved on.
const FRAME_MIN_GAP: std::time::Duration = std::time::Duration::from_millis(1);

/// How often the clipboard channel's own expiries are driven. IronRDP suggests
/// five seconds; locks and transfers time out after sixty.
#[cfg(any(target_os = "macos", target_os = "linux"))]
const CLIPBOARD_TIMEOUT_TICK: std::time::Duration = std::time::Duration::from_secs(5);

/// A frame normally waits for the end of the burst it belongs to. Past this age
/// it goes out anyway: a stream that never pauses (video, a progress bar in a
/// loop) would otherwise hold the picture until the traffic stopped. Half a
/// frame at 60 Hz is the budget — a continuous stream must not be capped at
/// the leisurely rate of the safety valve.
const FRAME_MAX_HOLD: std::time::Duration = std::time::Duration::from_millis(8);

/// Everything needed to open a session.
pub(crate) struct Config {
    pub(crate) host: String,
    pub(crate) port: u16,
    /// The local folder to hand the far side as a disk (`src/rdp_share.rs`).
    /// `None` opens the session without drive redirection.
    pub(crate) share: Option<std::path::PathBuf>,
    /// The clipboard bridge for this connection (`src/rdp_clip.rs`): a factory
    /// for the channel's backend plus the queue of messages the UI-thread
    /// clipboard produces. `None` opens the session without a clipboard.
    /// Only read on macOS/Linux; Windows opens the session with no clipboard.
    #[cfg_attr(not(any(target_os = "macos", target_os = "linux")), allow(dead_code))]
    pub(crate) clipboard: Option<crate::rdp_clip::Link>,
    pub(crate) user: String,
    pub(crate) domain: String,
    pub(crate) password: String,
    pub(crate) width: u16,
    pub(crate) height: u16,
    /// Whether to negotiate the EGFX dynamic channel for GFX codecs (RFX,
    /// ClearCodec, …) instead of legacy bitmap updates.
    pub(crate) gfx: bool,
    /// Advertise the version 10 capability sets so the server can send H.264
    /// AVC444. Off means AVC420 only (the set mstsc negotiates); see
    /// [`GfxHandler::capabilities`] for why 444 must be asked for explicitly.
    pub(crate) avc444: bool,
    /// Decline the reliable-UDP sideband outright. Set by the automatic
    /// fallback after the sideband drops mid-session: the retry connects over
    /// TCP, and only that one attempt is affected.
    pub(crate) force_no_udp: bool,
}

/// The decoded desktop, shared between the worker (writing) and the UI (reading
/// one frame at a time).
#[derive(Default)]
pub(crate) struct Frame {
    pub(crate) width: u16,
    pub(crate) height: u16,
    /// Tightly packed RGBA, `width * height * 4` bytes.
    pub(crate) pixels: Vec<u8>,
    /// Bumped on every change, so the UI can skip a frame it already showed.
    pub(crate) seq: u64,
}

/// Who draws the pointer, and with what.
///
/// RDP leaves the pointer to the client: the far side either sends a bitmap to
/// draw at the mouse position, or says "use your own default pointer"
/// (`TS_PTRMSGTYPE_SYSTEM` / `SYSPTR_DEFAULT`) — which is what a Windows server
/// sends for the standard arrow.
///
/// The tab draws it itself, at the position the mouse actually has. The other
/// reading — let IronRDP paint the pointer into the frame and show that frame —
/// only moves the pointer when the desktop repaints, and paints nothing at all
/// in the default-pointer case, which left the arrow frozen or missing (#625).
pub(crate) enum Pointer {
    /// The far side hid the pointer: draw nothing.
    Hidden,
    /// The far side asked for the client's own pointer.
    System,
    /// A bitmap to draw at the mouse position, anchored at its hotspot.
    Bitmap(PointerBitmap),
}

/// The far side's pointer, decoded to RGBA by IronRDP.
pub(crate) struct PointerBitmap {
    pub(crate) width: u16,
    pub(crate) height: u16,
    /// Where the arrow's tip is, from the bitmap's top-left corner.
    pub(crate) hotspot_x: u16,
    pub(crate) hotspot_y: u16,
    /// `width * height` pixels, four bytes each, alpha not premultiplied.
    pub(crate) pixels: Vec<u8>,
}

/// What the worker reports back to the window.
pub(crate) enum Event {
    /// The session is up: the desktop size is known and frames will follow.
    Connected { width: u16, height: u16 },
    /// The server switched the desktop to a new size, so the tab has to scale
    /// the frame differently from now on.
    Resized { width: u16, height: u16 },
    /// A new frame is in the shared buffer.
    Frame,
    /// Which pointer the tab should draw from now on.
    Pointer(Pointer),
    /// The Soft-Sync'd sideband died after the switch: the tunnel is gone,
    /// this attempt ends, and the tab reconnects with the reliable-UDP offer
    /// declined. Only the immediate retry is affected — a later, fresh
    /// attempt gets the tunnel again.
    RetryTcpOnly,
    /// The far side ended the session on its own: it logged off, or the desktop
    /// was closed. This is not a failure — nothing went wrong on the wire — but
    /// the tab still has to stop showing a desktop that no longer exists.
    Exited,
    /// The session could not be started, or ended with an error.
    Failed(String),
}

/// Input the user produced in the tab, in remote desktop coordinates.
pub(crate) enum Input {
    Pointer { x: u16, y: u16, buttons: PointerFlags },
    Wheel { x: u16, y: u16, units: i16, up: bool, horizontal: bool },
    /// Ctrl + wheel, which is how every desktop application zooms: a pinch on
    /// the trackpad becomes a gesture the far side already understands, with no
    /// help from the server.
    Zoom { x: u16, y: u16, units: i16, zoom_in: bool },
    /// A key with a known scan code (`extended` covers arrows and the Ins/Del
    /// block, which share codes with the numpad).
    Scan { code: u8, extended: bool, down: bool },
    /// Text with no useful scan code (CJK, accented letters, emoji input).
    Text { ch: char, down: bool },
    /// The tab changed size: ask the server for a desktop of exactly this size,
    /// so the frame fills the tab instead of being letterboxed inside it.
    Resize { width: u16, height: u16 },
}

/// What the session costs, counted as it runs.
///
/// RDP carries no CPU or memory figures — there is no agent on the far side to
/// ask — so the stream itself is the only honest thing the monitor panel can
/// show for a remote desktop: how much is coming down, how much is going up,
/// and how many frames that buys.
#[derive(Default)]
pub(crate) struct Meter {
    bytes_in: AtomicU64,
    bytes_out: AtomicU64,
    frames: AtomicU64,
}

impl Meter {
    pub(crate) fn bytes_in(&self) -> u64 {
        self.bytes_in.load(Ordering::Relaxed)
    }

    pub(crate) fn bytes_out(&self) -> u64 {
        self.bytes_out.load(Ordering::Relaxed)
    }

    pub(crate) fn frames(&self) -> u64 {
        self.frames.load(Ordering::Relaxed)
    }

    fn took(&self, bytes: usize) {
        self.bytes_in.fetch_add(bytes as u64, Ordering::Relaxed);
    }

    fn sent(&self, bytes: usize) {
        self.bytes_out.fetch_add(bytes as u64, Ordering::Relaxed);
    }

    fn framed(&self) {
        self.frames.fetch_add(1, Ordering::Relaxed);
    }
}

/// A running session: the input channel to its thread.
///
/// The frame buffer is not here on purpose — the tab owns the `Arc` it handed
/// to `spawn` and paints from that, so a second handle would only be a way to
/// read pixels that are already one deref away.
pub(crate) struct Live {
    input: Sender<Input>,
    meter: Arc<Meter>,
}

impl Live {
    pub(crate) fn send(&self, input: Input) {
        // A closed channel means the worker is gone: typing into a dead session
        // should do nothing, not panic.
        let _ = self.input.send(input);
    }

    /// The counters behind the monitor panel.
    pub(crate) fn meter(&self) -> Arc<Meter> {
        self.meter.clone()
    }
}

/// Start the session on its own thread and return the handle immediately.
///
/// `on_event` runs on that thread; the caller bounces into the UI event loop
/// itself, because `Event::Frame` is only a nudge — the pixels are read from the
/// shared buffer.
pub(crate) fn connect(
    config: Config,
    frame: Arc<Mutex<Frame>>,
    on_event: impl Fn(Event) + Send + 'static,
) -> Live {
    let (input, requests) = mpsc::channel();
    let meter = Arc::new(Meter::default());
    let worker_meter = meter.clone();
    // The callback is shared between the session thread and the spawn-failure
    // path below, so it goes through an `Arc` instead of being moved away.
    let on_event: Arc<dyn Fn(Event) + Send + Sync> = Arc::new(on_event);
    // A failed spawn must not take the process down (release builds
    // panic=abort): report it through the normal event path so the tab shows
    // a failed state and the user can reconnect, exactly like a session that
    // died on the wire.
    if let Err(error) = std::thread::Builder::new()
        .name("rdp-session".to_string())
        .spawn({
            let on_event = on_event.clone();
            move || run(config, &frame, requests, &*on_event, &worker_meter)
        })
    {
        on_event(Event::Failed(format!(
            "cannot start the session thread: {error}"
        )));
    }
    Live { input, meter }
}

// `config.clipboard.take()` below needs `mut`, but that path is macOS/Linux
// only. On Windows the embedded clipboard is not used and `config` is read-only.
#[cfg_attr(
    not(any(target_os = "macos", target_os = "linux")),
    allow(unused_mut)
)]
fn run(
    mut config: Config,
    frame: &Mutex<Frame>,
    requests: Receiver<Input>,
    on_event: &dyn Fn(Event),
    meter: &Meter,
) {
    let (result, framed, udp) = match handshake(&config) {
        Ok(opened) => opened,
        Err(message) => {
            tracing::warn!("rdp: {} — {message}", config.host);
            on_event(Event::Failed(message));
            return;
        }
    };

    let (width, height) = (result.desktop_size.width, result.desktop_size.height);
    {
        let Ok(mut frame) = frame.lock() else {
            return;
        };
        frame.width = width;
        frame.height = height;
        frame.pixels = vec![0; usize::from(width) * usize::from(height) * 4];
        frame.seq = frame.seq.wrapping_add(1);
    }
    on_event(Event::Connected { width, height });

    let image = DecodedImage::new(
        ironrdp_graphics::image_processing::PixelFormat::RgbA32,
        width,
        height,
    );
    // The clipboard queue belongs to this connection; the UI thread keeps the
    // platform side and no longer needs the receiving end.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let clipboard = config.clipboard.take().map(|link| link.messages);
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let clipboard = None;
    // A resize makes the server start the connection sequence over from the
    // capability exchange, so the factory that builds it is kept for the whole
    // session.
    let activation = ConnectionActivationFactory::new(
        connector_config(&config),
        result.io_channel_id,
        result.user_channel_id,
    );
    report_end(
        session_loop(
            frame,
            on_event,
            result,
            framed,
            image,
            requests,
            activation,
            meter,
            udp,
            clipboard,
        ),
        &config.host,
        on_event,
    );
}

/// Why `session_loop` returned without an error. The two ways a session can end
/// cleanly are very different to the window: one has to be shown, the other has
/// nobody left to show it to.
enum End {
    /// The far side closed the desktop: the session is over, and the tab still
    /// thinks it is running unless it is told.
    ServerClosed,
    /// The tab went away, which closed the input channel. Reporting anything
    /// here would only talk to a card that is already gone — or worse, to one
    /// that a reconnect has just replaced.
    TabGone,
}

/// Tell the window how the session ended.
///
/// A clean close is not an error, so it must not go through `Failed`: the tab
/// would claim the connection broke when the far side simply hung up.
fn report_end(end: Result<End, String>, host: &str, on_event: &dyn Fn(Event)) {
    match end {
        Ok(End::TabGone) => {}
        Ok(End::ServerClosed) => {
            tracing::info!("rdp: {host} closed the desktop");
            on_event(Event::Exited);
        }
        Err(message) => {
            tracing::warn!("rdp: session with {host} ended — {message}");
            on_event(Event::Failed(message));
        }
    }
}

/// Wall-clock milliseconds, for the sideband heartbeat.
fn epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| u64::try_from(elapsed.as_millis()).ok())
        .unwrap_or(0)
}

/// How often the sideband heartbeat prints its counters while the graphics
/// ride the tunnel.
const HEARTBEAT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

/// A rate-limited view of the sideband while the graphics ride it: how much
/// came in, how much was pushed back, and how long either transport has been
/// silent. A server that walked away from the tunnel shows up as `rx_idle_s`
/// and `tcp_idle_s` growing while nothing moves; distinguishes "the far side
/// stopped sending" from "this side stopped delivering" at a glance. The rate
/// limit is per session, so two tabs never starve each other's heartbeat.
fn tunnel_heartbeat(
    udp: &UdpTunnel,
    switch_at: std::time::Instant,
    last_tcp_recv: Option<std::time::Instant>,
    last_heartbeat: &mut Option<std::time::Instant>,
) {
    if last_heartbeat.is_some_and(|at| at.elapsed() < HEARTBEAT_INTERVAL) {
        return;
    }
    *last_heartbeat = Some(std::time::Instant::now());
    let now_ms = epoch_ms();
    let (rx_payloads, rx_bytes, tx_replies, last_rx_ms, down) = udp.stats();
    let since_switch_s = switch_at.elapsed().as_secs();
    let rx_idle_s = if last_rx_ms == 0 {
        since_switch_s
    } else {
        now_ms.saturating_sub(last_rx_ms) / 1000
    };
    let tcp_idle_s = last_tcp_recv
        .map(|at| at.elapsed().as_secs())
        .unwrap_or(since_switch_s);
    tracing::debug!(
        rx_payloads,
        rx_bytes,
        tx_replies,
        rx_idle_s,
        tcp_idle_s,
        down,
        "rdp: RDP-UDP heartbeat"
    );
}

fn session_loop(
    frame: &Mutex<Frame>,
    on_event: &dyn Fn(Event),
    result: ConnectionResult,
    mut framed: Upgraded,
    mut image: DecodedImage,
    requests: Receiver<Input>,
    activation: ConnectionActivationFactory,
    meter: &Meter,
    udp: Option<UdpTunnel>,
    #[cfg_attr(
        not(any(target_os = "macos", target_os = "linux")),
        allow(unused_variables)
    )]
    clipboard: Option<std::sync::mpsc::Receiver<ironrdp_cliprdr::backend::ClipboardMessage>>,
) -> Result<End, String> {
    let mut stage = ActiveStageBuilder {
        static_channels: result.static_channels,
        user_channel_id: result.user_channel_id,
        io_channel_id: result.io_channel_id,
        message_channel_id: result.message_channel_id,
        share_id: result.share_id,
        compression_type: result.compression_type,
        enable_server_pointer: result.enable_server_pointer,
        pointer_software_rendering: result.pointer_software_rendering,
    }
    .build();

    // Offer the reliable-UDP tunnel to the DRDYNVC Soft-Sync exchange. It must
    // be armed before the server's SoftSyncRequest can arrive, otherwise the
    // server never moves the graphics channel onto it.
    if udp.is_some() {
        if let Err(error) = stage.enable_reliable_udp_dvc_tunnel() {
            tracing::warn!("rdp: RDP-UDP tunnel could not be armed for Soft-Sync: {error}");
        }
    }

    // What the server allows for a repaint on demand, negotiated once at logon.
    // After a size switch the far side need not redraw what it thinks is
    // unchanged, so this is the only way to get a whole desktop back.
    let (refresh_rect_support, suppress_output_support) =
        (result.refresh_rect_support, result.suppress_output_support);

    let mut last_push = std::time::Instant::now() - FRAME_MIN_GAP;
    // When the oldest unpainted change arrived, if there is one.
    let mut pending: Option<std::time::Instant> = None;
    // The frame the shared buffer was last given, so a decoded image that changed
    // shape underneath it can be noticed.
    let mut frame_size = (image.width(), image.height());
    let (io_channel_id, user_channel_id) = (activation.io_channel_id(), activation.user_channel_id());
    // The size the tab wants, until the server has been told about it.
    let mut wanted: Option<(u16, u16)> = None;
    let mut wanted_at = std::time::Instant::now();
    // The connection sequence the server restarted for a resize. Bitmap updates
    // cannot be decoded until it has run to the end.
    let mut reactivation: Option<ironrdp_connector::connection_activation::ConnectionActivationSequence> =
        None;
    // Log the Soft-Sync tunnel switch once per connection, so a tunnel failure has a time
    // anchor: when the switch was observed and how long before the first failed payload.
    let mut udp_switch_logged = false;
    let mut udp_switch_at: Option<std::time::Instant> = None;
    // When TCP last delivered a PDU, for the sideband heartbeat's silence math.
    let mut last_tcp_recv: Option<std::time::Instant> = None;
    let mut last_heartbeat: Option<std::time::Instant> = None;
    // Same, for the first time the tunnel drain actually painted pixels: proves the
    // graphics channel's data reached the compositor.
    let mut first_tunnel_paint_logged = false;
    // When that renegotiation began, and whether it has been complained about —
    // a switch that never finishes is invisible on screen but fatal to input.
    let mut reactivating_since = std::time::Instant::now();
    let mut reactivation_warned = false;
    // Input the user produced while the desktop was renegotiating. The share id
    // it would be encoded with is not valid until the sequence finalizes, so it
    // is held here — dropping it made every click during a window resize land
    // on nothing.
    let mut deferred: Vec<Input> = Vec::new();
    // The newest move held back by `MOVE_INTERVAL`, if the wire just got one.
    let mut held_move: Option<Input> = None;
    // When a bare move last went out; moves wait `MOVE_INTERVAL` from here.
    let mut last_move = std::time::Instant::now() - MOVE_INTERVAL;
    // What the pacer did this second, so a report of a laggy click can be read
    // against how much of the wire the moves were taking (#625).
    let (mut moves_sent, mut moves_dropped) = (0u32, 0u32);
    let mut counted_from = std::time::Instant::now();
    // Locks and file transfers inside the clipboard channel expire on their own
    // clock, which only moves when it is driven.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let mut clipboard_driven = std::time::Instant::now();

    loop {
        // Clipboard first: a paste the user just made should not wait behind a
        // frame, and a read Finder is blocking on should be answered at once.
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        if let Some(messages) = clipboard.as_ref() {
            service_clipboard(messages, &mut stage, &mut framed, meter)?;
            if clipboard_driven.elapsed() >= CLIPBOARD_TIMEOUT_TICK {
                drive_clipboard_timeouts(&mut stage, &mut framed, meter)?;
                clipboard_driven = std::time::Instant::now();
            }
        }

        // A renegotiation that never finishes parks the whole session: input is
        // held back, the far side sends nothing, and the tab looks alive while
        // nothing it receives does anything. Say so once, then end the session
        // so the card can offer a reconnect.
        if reactivation.is_some() {
            let stalled = reactivating_since.elapsed();
            if !reactivation_warned && stalled >= REACTIVATION_WARN {
                reactivation_warned = true;
                tracing::warn!("rdp: the desktop has not finished switching size after {stalled:?}");
            }
            if stalled >= REACTIVATION_GIVE_UP {
                return Err(t(
                    "调整远程桌面大小时连接停滞",
                    "the remote desktop stalled while switching size",
                )
                .to_string());
            }
        }

        // Input first: a keystroke typed now should not wait for the next frame.
        // Everything queued is sent as one batch, so a drag does not turn into
        // one TLS record per pixel.
        let mut batch = std::mem::take(&mut deferred);
        // Whatever was held by the pacer goes first, so the move the user made
        // last is the one a new move replaces.
        if let Some(held) = held_move.take() {
            merge(&mut batch, held);
        }
        loop {
            match requests.try_recv() {
                Ok(input) => merge(&mut batch, input),
                Err(TryRecvError::Empty) => break,
                // The tab is gone; so is the session.
                Err(TryRecvError::Disconnected) => return Ok(End::TabGone),
            }
        }

        let mut events = Vec::new();
        if reactivation.is_some() {
            // While the connection sequence is being renegotiated the share id
            // the input is encoded with is no longer valid, so the batch waits
            // it out — held, not dropped: a click made while the window is
            // dragged to a new size must still land once the desktop is back.
            for input in batch.drain(..) {
                merge(&mut deferred, input);
            }
            if deferred.len() > MAX_DEFERRED_INPUT {
                deferred.drain(..deferred.len() - MAX_DEFERRED_INPUT);
            }
        } else {
            // Bare moves are paced; a batch that carries a button, a wheel or a
            // key is sent as it stands — see `pace_moves`.
            let queued = batch.len();
            if let Some(newest) = pace_moves(&mut batch, last_move.elapsed() >= MOVE_INTERVAL) {
                moves_dropped = moves_dropped.saturating_add(queued.saturating_sub(1) as u32);
                held_move = Some(newest);
            }
            let sending_move = batch.iter().any(is_plain_move);
            for input in batch {
                match input {
                    Input::Resize { width, height } => {
                        // A desktop that is already that size needs no
                        // renegotiation: the request may have been made before
                        // the last switch, which settled on this very size.
                        if (image.width(), image.height()) != (width, height) {
                            wanted = Some((width, height));
                            wanted_at = std::time::Instant::now();
                        }
                    }
                    other => events.extend(encode(other, &mut stage, &mut image)),
                }
            }
            if !events.is_empty() {
                let outputs = stage
                    .process_fastpath_input(&mut image, &events)
                    .map_err(|error| format!("{}: {error}", t("无法发送输入", "cannot send input")))?;
                write_frames(outputs, &mut framed, meter)?;
                if sending_move {
                    last_move = std::time::Instant::now();
                    moves_sent = moves_sent.saturating_add(1);
                }
                let (painted, resized) = copy_damage(&mut stage, &mut image, frame);
                if let Some((width, height)) = resized {
                    on_event(Event::Resized { width, height });
                }
                if painted && pending.is_none() {
                    pending = Some(std::time::Instant::now());
                }
            }
        }

        // How much of the wire the pointer was taking. A tab reporting a high
        // polling mouse floods the far side with positions it can no longer
        // use, and the click the user is waiting for queues behind them; the
        // two numbers are what tells that apart from a slow link (#625).
        if counted_from.elapsed() >= std::time::Duration::from_secs(1) {
            if moves_sent > 0 || moves_dropped > 0 {
                tracing::debug!(
                    "rdp: {moves_sent} pointer moves/s sent, {moves_dropped} stale ones dropped"
                );
            }
            (moves_sent, moves_dropped) = (0, 0);
            counted_from = std::time::Instant::now();
        }

        // The desktop follows the shape of the tab. The frame is not reallocated
        // here: only the server's Deactivate All PDU, handled below, says that
        // the new size actually took effect.
        //
        // Nothing is asked for while the connection sequence is being
        // renegotiated: the Display Control channel is mid-handshake, and a
        // second monitor layout sent there is what left a session waiting for a
        // reply the server had already stopped sending.
        if reactivation.is_some() {
            // Whatever is waiting goes out when the desktop is back, and the
            // clock behind "this server cannot resize" starts then, not now.
            wanted_at = std::time::Instant::now();
        } else if let Some((width, height)) = wanted {
            // The channel opens a moment after the logon, so a size asked for
            // too early waits for it instead of being dropped. The channel is
            // also rebuilt during a reactivation, so a request waits for that.
            if reactivation.is_none()
                && stage.display_control_ready() == Some(true)
                && ask_for_size(&mut stage, &mut framed, width, height, meter, udp.as_ref())?
            {
                // Sent: it is spent.
                wanted = None;
            } else if wanted.is_some() && wanted_at.elapsed() >= RESIZE_GIVE_UP {
                // No Display Control on this server, or the sideband never
                // took the request: the desktop keeps the size it was opened
                // at, and the tab scales it to fit.
                tracing::info!("rdp: no display control here; the desktop keeps its own size");
                wanted = None;
            }
        }

        // Not the tail: nothing has been read since the last PDU, so a push
        // here would be the mid-repaint one. Only a frame that has waited past
        // `FRAME_MAX_HOLD` goes out from this point.
        publish_if_due(on_event, &mut pending, &mut last_push, meter, false);

        // RDP-UDP sideband: once Soft-Sync has moved the graphics channel onto
        // the tunnel, the desktop's pixels arrive here instead of over TCP.
        // Drain whatever is waiting and composite it, before the TCP read.
        //
        // Only drain after the Soft-Sync request has been processed: the server
        // starts sending on the tunnel the moment it sends that request (which
        // rides TCP), so payloads can land before the switch completes. They
        // then wait in the channel and are drained on the iteration where the
        // switch has been observed.
        if let Some(udp) = &udp {
            if stage.reliable_udp_dvc_tunnel_in_use() {
                if !udp_switch_logged {
                    udp_switch_logged = true;
                    udp_switch_at = Some(std::time::Instant::now());
                    tracing::info!(
                        "rdp: RDP-UDP soft-sync in effect; DVC payloads drain on the tunnel"
                    );
                }
                // A stalled server stops probing too, so the summary's pending
                // counts need a flush that does not wait for the next probe.
                flush_probe_summary_if_due();
                // A payload that cannot be processed means the DVC state
                // desynced under us, and only a fresh connection repairs it —
                // the same remedy a dropped sideband gets below, so a broken
                // tunnel never takes a running desktop with it. The retry
                // connects TCP-only, where a decode failure still fails the
                // session as before instead of looping.
                let (terminated, painted, resized) =
                    match process_udp_payloads(udp, &mut stage, &mut image, frame, meter) {
                        Ok(value) => value,
                        Err(message) => {
                            tracing::warn!(%message, "rdp: RDP-UDP tunnel failed; falling back to TCP");
                            on_event(Event::RetryTcpOnly);
                            return Ok(End::TabGone);
                        }
                    };
                if let Some((width, height)) = resized {
                    on_event(Event::Resized { width, height });
                }
                if painted {
                    if !first_tunnel_paint_logged {
                        first_tunnel_paint_logged = true;
                        tracing::debug!("rdp: RDP-UDP first tunnel-composited frame painted");
                    }
                    if pending.is_none() {
                        pending = Some(std::time::Instant::now());
                    }
                }
                if let Some(switch_at) = udp_switch_at {
                    tunnel_heartbeat(udp, switch_at, last_tcp_recv, &mut last_heartbeat);
                }
                // The switch was observed and the sideband then died: the
                // graphics are stuck on a tunnel that no longer exists, and
                // the only remedy is a fresh connection without it.
                if udp_switch_logged && udp.is_disconnected() {
                    tracing::info!("rdp: RDP-UDP sideband dropped after the Soft-Sync switch; falling back to TCP");
                    on_event(Event::RetryTcpOnly);
                    return Ok(End::TabGone);
                }
                if terminated {
                    publish_if_due(on_event, &mut pending, &mut last_push, meter, true);
                    return Ok(End::ServerClosed);
                }
            }
        }

        let (action, payload) = match framed.read_pdu() {
            Ok(frame) => frame,
            // Nothing left to read: everything the server has sent so far has
            // been folded into the buffer, so this is where the picture is
            // whole. It is also how a client-side cursor move gets on screen —
            // nothing came from the server, and the wait simply expires.
            Err(error)
                if error.kind() == std::io::ErrorKind::WouldBlock
                    || error.kind() == std::io::ErrorKind::TimedOut =>
            {
                publish_if_due(on_event, &mut pending, &mut last_push, meter, true);
                continue;
            }
            Err(error) => return Err(format!("{}: {error}", t("连接已中断", "the connection was lost"))),
        };
        meter.took(payload.len());
        last_tcp_recv = Some(std::time::Instant::now());

        if let Some(sequence) = reactivation.as_mut() {
            let step = |sequence: &mut ironrdp_connector::connection_activation::ConnectionActivationSequence,
                        input: &[u8],
                        framed: &mut Upgraded|
             -> Result<(), String> {
                let mut buffer = WriteBuf::new();
                let written = sequence.step(input, None, &mut buffer).map_err(|error| {
                    format!(
                        "{}: {}",
                        t("无法重新协商远程桌面", "cannot renegotiate the remote desktop"),
                        error.report()
                    )
                })?;
                if let Written::Size(_) = written {
                    framed.write_all(buffer.filled()).map_err(write_error)?;
                    meter.sent(buffer.filled().len());
                }
                Ok(())
            };
            step(sequence, &payload, &mut framed)?;
            // Several steps of the sequence only write — the Synchronize, the
            // control messages, the font list — so they are run right away
            // instead of waiting for a PDU that would never come.
            while sequence.next_pdu_hint().is_none() && !sequence.state().is_terminal() {
                let mut buffer = WriteBuf::new();
                let written = sequence.step(&[], None, &mut buffer).map_err(|error| {
                    format!(
                        "{}: {}",
                        t("无法重新协商远程桌面", "cannot renegotiate the remote desktop"),
                        error.report()
                    )
                })?;
                if let Written::Size(_) = written {
                    framed.write_all(buffer.filled()).map_err(write_error)?;
                    meter.sent(buffer.filled().len());
                }
            }
            let state = sequence.connection_activation_state();
            if let ConnectionActivationState::Finalized {
                desktop_size,
                share_id,
                enable_server_pointer,
                pointer_software_rendering,
                static_channel_chunk_size,
                ..
            } = state
            {
                let (width, height) = (desktop_size.width, desktop_size.height);
                let reactivated = stage.reactivate(
                    io_channel_id,
                    user_channel_id,
                    share_id,
                    enable_server_pointer,
                    pointer_software_rendering,
                    static_channel_chunk_size,
                );
                if !reactivated {
                    // The stage kept the old share id and channel state; the
                    // session goes on, but every input is now addressed to a
                    // desk the server no longer knows about.
                    tracing::warn!("rdp: the server announced an invalid channel chunk size");
                }
                resize_image(&mut image, frame, width, height);
                frame_size = (width, height);
                // The local picture is the old desktop stretched into the new
                // shape, and the far side need not repaint what it thinks is
                // unchanged. Asking for the whole desktop is what turns that
                // stand-in into the real thing — without it the tab can sit on
                // a stale frame, where a click looks like it did nothing.
                match stage.request_full_redraw(
                    width,
                    height,
                    refresh_rect_support,
                    suppress_output_support,
                ) {
                    Ok(requests) => {
                        for request in requests {
                            framed.write_all(&request).map_err(write_error)?;
                            meter.sent(request.len());
                        }
                    }
                    Err(error) => tracing::warn!("rdp: cannot ask for a repaint: {error}"),
                }
                reactivation = None;
                tracing::debug!("rdp: desktop is now {width}x{height}");
                // The buffer now holds the old picture stretched to the new
                // shape, which is what the tab was already showing — but the
                // tab still holds the *old* buffer, and the size it reads off
                // it is what the pointer is mapped through. Handing over the
                // new one is what keeps the geometry and the picture the same.
                pending = Some(std::time::Instant::now());
                on_event(Event::Resized { width, height });
            } else if sequence.connection_activation_state().is_terminal() {
                // Redirection or an outright failure: the session cannot go on.
                return Err(t("远程桌面要求重新连接", "the remote desktop asked for a new connection").to_string());
            }
            continue;
        }

        let outputs = stage
            .process(&mut image, action, &payload, None)
            .map_err(|error| {
                format!(
                    "{}: {}",
                    t("无法解析远程画面", "cannot decode the remote screen"),
                    error.report()
                )
            })?;

        let mut terminated = false;
        // The graphics pipeline answers a resolution request with
        // `ResetGraphics`, which resizes the decoded image in place — cleared —
        // and never sends a Deactivate All (MS-RDPEDISP 1.3). The shared frame,
        // the tab's desktop size and the pointer mapping all hang off this
        // buffer: left alone, the frame keeps the old geometry, every later
        // update is refused as out of bounds, and clicks are mapped to a desktop
        // that no longer exists — the picture freezes and nothing responds
        // (#647). Taking the cleared pixels instead shows a black desktop until
        // the far side repaints, so the old picture is stretched into the new
        // shape and the repaint replaces it.
        let (image_width, image_height) = (image.width(), image.height());
        if (image_width, image_height) != frame_size && image_width > 0 && image_height > 0 {
            resize_frame(frame, image_width, image_height);
            frame_size = (image_width, image_height);
            match stage.request_full_redraw(
                image_width,
                image_height,
                refresh_rect_support,
                suppress_output_support,
            ) {
                Ok(requests) => {
                    for request in requests {
                        framed.write_all(&request).map_err(write_error)?;
                        meter.sent(request.len());
                    }
                }
                Err(error) => tracing::warn!("rdp: cannot ask for a repaint: {error}"),
            }
            tracing::debug!("rdp: the graphics pipeline switched to {image_width}x{image_height}");
            pending = Some(std::time::Instant::now());
            on_event(Event::Resized {
                width: image_width,
                height: image_height,
            });
        }
        for output in &outputs {
            match output {
                ActiveStageOutput::ResponseFrame(frame) => {
                    framed.write_all(frame).map_err(write_error)?;
                    meter.sent(frame.len());
                }
                // The server is about to redraw the desktop at the size that was
                // asked for: this is the point where the local image has to
                // change shape, before the first update of the new size arrives.
                // The server is starting the connection sequence again — that
                // is how a desktop resize is carried out. The new geometry only
                // becomes known once the sequence finalizes.
                ActiveStageOutput::DeactivateAll => {
                    if reactivation.is_none() {
                        tracing::debug!("rdp: the server is restarting the connection sequence");
                        reactivation = Some(activation.create());
                        reactivating_since = std::time::Instant::now();
                        reactivation_warned = false;
                    }
                }
                ActiveStageOutput::Terminate(_) => terminated = true,
                // Network probes reach this point already answered: the pinned
                // ironrdp-session replies to the RTT and bandwidth measurements
                // inside its X.224 processor, so nothing is owed over TCP.
                ActiveStageOutput::AutoDetect(_) => {}
                // A layout the far side announces on its own — a display that
                // changed on the remote machine, or a resize this client asked
                // for that the server applied without restarting the sequence.
                // The pointer is mapped through the desktop's size, so a size
                // that arrives here and is ignored leaves every click after it
                // aimed at a desktop that is no longer there.
                // The far side reports its own display layout. A change of size
                // among these is announced ahead of the switching mechanism that
                // actually carries it out — a deactivation sequence, or a
                // `ResetGraphics` on the graphics pipeline, both handled above —
                // so this is only worth saying out loud.
                ActiveStageOutput::MonitorLayout(monitors) => {
                    let (width, height) = layout_size(&monitors);
                    tracing::debug!(
                        "rdp: the far side announced a {width}x{height} layout, \
                         the frame is {}x{}",
                        image.width(),
                        image.height()
                    );
                }
                // Anything else may still say something about the pointer (#625).
                other => {
                    if let Some(pointer) = pointer_change(other) {
                        on_event(Event::Pointer(pointer));
                    }
                }
            }
        }
        let (painted, resized) = copy_damage(&mut stage, &mut image, frame);
        if let Some((width, height)) = resized {
            on_event(Event::Resized { width, height });
        }
        if painted && pending.is_none() {
            pending = Some(std::time::Instant::now());
        }

        if terminated {
            // The picture as it stood is the last thing worth showing, so it
            // goes out now rather than waiting for a tail that never comes.
            publish_if_due(on_event, &mut pending, &mut last_push, meter, true);
            return Ok(End::ServerClosed);
        }
    }
}

/// Ask the server for a desktop of exactly `width`×`height`.
///
/// The tab wants the desktop to fill it, and the only way to get that is for the
/// far side to change resolution: scaling the frame to fit would either leave
/// bars (letterboxing) or smear the picture. Nothing is reallocated here — the
/// server may not honour the request, and `pending` is spent only when the
/// acknowledgement arrives.
///
/// The Display Control channel may already be riding the RDP-UDP tunnel after
/// a Soft-Sync switch, so the request is routed to the transport the channel
/// was moved to instead of always over TCP; a channel that cannot be reached
/// the way it was offered is a reason to keep the size, not to end the
/// session.
///
/// `Ok(true)` means the request left this end. `Ok(false)` means it could
/// not be sent — no usable channel, an encode failure of the PDU itself, or a
/// backlogged sideband — and the caller keeps the size to try again on a
/// later pass; the wait is bounded by `RESIZE_GIVE_UP`, after which the tab
/// keeps showing the frame at its own size, scaled. (A transport write error
/// still ends the session through the usual `?`.)
fn ask_for_size(
    stage: &mut ActiveStage,
    framed: &mut Upgraded,
    width: u16,
    height: u16,
    meter: &Meter,
    udp: Option<&UdpTunnel>,
) -> Result<bool, String> {
    // Width must be even and both sides within 200..=8192; the server ignores a
    // layout PDU that breaks that, so it is clamped here instead.
    let (width, height) = MonitorLayoutEntry::adjust_display_size(u32::from(width), u32::from(height));
    let (Ok(width), Ok(height)) = (u16::try_from(width), u16::try_from(height)) else {
        return Ok(false);
    };
    let Some(batch) = stage.prepare_resize(u32::from(width), u32::from(height), None, None) else {
        return Ok(false);
    };
    let batch = match batch {
        Ok(batch) => batch,
        Err(error) => {
            // An encoding failure is not worth ending a running session over:
            // the desktop keeps the size it has and the next request retries.
            tracing::warn!("rdp: resize request could not be encoded: {error}");
            return Ok(false);
        }
    };
    match stage.dvc_tunnel_for_channel(batch.channel_id()) {
        // A lossy routing can never be the answer: the sideband is only ever
        // opened for the reliable variant, so this arm sees it not at all.
        Some(SoftSyncTunnelType::RELIABLE_UDP) if udp.is_some() => {
            let udp = udp.expect("the guard above is this branch");
            let mut sent = true;
            for message in batch.messages() {
                let bytes = message
                    .encode_unframed_pdu()
                    .map_err(|error| format!("{}: {error}", t("无法调整远程桌面大小", "cannot resize the remote desktop")))?;
                let len = bytes.len();
                // A dropped request is not a sent one: the caller keeps its
                // `wanted` size and tries again on a later pass (or the
                // sideband flags itself down and the session retries instead).
                if !udp.send(bytes) {
                    sent = false;
                    break;
                }
                meter.sent(len);
            }
            if !sent {
                return Ok(false);
            }
        }
        _ => {
            let bytes = stage
                .encode_dvc_messages(batch.into_messages())
                .map_err(|error| {
                    format!("{}: {error}", t("无法调整远程桌面大小", "cannot resize the remote desktop"))
                })?;
            framed.write_all(&bytes).map_err(write_error)?;
            meter.sent(bytes.len());
        }
    }
    tracing::debug!("rdp: asking for a {width}x{height} desktop");
    Ok(true)
}

/// Give the decoded desktop and the shared frame the size the server switched
/// to, carrying the picture that is on screen into the new geometry.
///
/// Used for a deactivation sequence, where the stage hands back a brand-new
/// buffer: nothing of the old desktop survives in it, so the old frame is all
/// there is to show until the far side repaints.
fn resize_image(image: &mut DecodedImage, frame: &Mutex<Frame>, width: u16, height: u16) {
    *image = DecodedImage::new(
        ironrdp_graphics::image_processing::PixelFormat::RgbA32,
        width,
        height,
    );
    resize_frame(frame, width, height);
}

/// Resize only the shared frame, leaving the session image alone. Used when the
/// image has already been resized by the graphics pipeline (a GFX
/// `ResetGraphics`), so rebuilding it here would throw away freshly painted
/// pixels; all that is stale then is the frame the UI is still holding.
fn resize_frame(frame: &Mutex<Frame>, width: u16, height: u16) {
    let Ok(mut frame) = frame.lock() else {
        return;
    };
    let (old_width, old_height) = (usize::from(frame.width), usize::from(frame.height));
    let (new_width, new_height) = (usize::from(width), usize::from(height));
    let mut pixels = vec![0u8; new_width * new_height * 4];
    let known = old_width > 0
        && old_height > 0
        && frame.pixels.len() >= old_width * old_height * 4
        && new_width > 0
        && new_height > 0;
    if known {
        let old = &frame.pixels;
        // Nearest neighbour: this is one transitional frame, and a stretch of a
        // stretch is not worth a resampling filter.
        let column: Vec<usize> = (0..new_width).map(|x| x * old_width / new_width).collect();
        for y in 0..new_height {
            let source = (y * old_height / new_height) * old_width;
            let row = &mut pixels[y * new_width * 4..(y + 1) * new_width * 4];
            for (x, from) in column.iter().enumerate() {
                let at = (source + from) * 4;
                row[x * 4..x * 4 + 4].copy_from_slice(&old[at..at + 4]);
            }
        }
    }
    frame.width = width;
    frame.height = height;
    frame.pixels = pixels;
    frame.seq = frame.seq.wrapping_add(1);
}

/// Tell the window there is something new to paint.
///
/// Only at the end of a burst. A repaint arrives as a run of update PDUs — a
/// window dragged across the desktop is dozens of them — and pushing after
/// whichever one happened to land on the interval boundary put a half-painted
/// desktop on screen: new content above, the old one below, a seam that moved
/// with the traffic. `at_tail` is true when the connection had nothing left to
/// read, which is the only moment the picture is known to be whole.
///
/// `pending` is when the oldest unpainted change arrived. A burst that never
/// ends — video, a spinner — would otherwise keep the picture waiting, so past
/// `FRAME_MAX_HOLD` it goes out anyway. The age of the *change* is what counts:
/// measuring from the last push instead would fire on the first update after a
/// quiet spell, which is exactly the moment a burst begins.
fn publish_if_due(
    on_event: &dyn Fn(Event),
    pending: &mut Option<std::time::Instant>,
    last_push: &mut std::time::Instant,
    meter: &Meter,
    at_tail: bool,
) {
    let Some(since) = *pending else {
        return;
    };
    if last_push.elapsed() < FRAME_MIN_GAP {
        return;
    }
    if !at_tail && since.elapsed() < FRAME_MAX_HOLD {
        return;
    }
    on_event(Event::Frame);
    meter.framed();
    *last_push = std::time::Instant::now();
    *pending = None;
}

/// A bare pointer move: the only input that may be dropped or delayed.
///
/// A press carries `DOWN`, a release carries just the button bit, a wheel
/// carries wheel flags — none of them is this, so none of them is ever held.
fn is_plain_move(input: &Input) -> bool {
    let Input::Pointer { buttons, .. } = input else {
        return false;
    };
    buttons.contains(PointerFlags::MOVE) && !buttons.contains(PointerFlags::DOWN)
}

/// Drop stale moves and hand back the one worth keeping, when the wire is not
/// due for another.
///
/// `due` is false while the last move is younger than `MOVE_INTERVAL`. In that
/// case every position in the batch is already out of date — the mouse has
/// moved past them while they queued — so only the newest survives, and it is
/// returned to be sent on a later turn. A batch that carries anything else is
/// left untouched and sent immediately: a click waiting behind a move is a
/// click that lands late.
fn pace_moves(batch: &mut Vec<Input>, due: bool) -> Option<Input> {
    if due || batch.is_empty() || !batch.iter().all(is_plain_move) {
        return None;
    }
    let newest = batch.pop();
    batch.clear();
    newest
}

/// Fold one input into the batch waiting to be sent.
///
/// A plain move supersedes the move before it — the intermediate positions are
/// already stale — but anything else keeps its place, because a click must
/// still arrive after the move that placed it.
fn merge(batch: &mut Vec<Input>, input: Input) {
    if let Input::Resize { .. } = input {
        // Only the newest size matters: dragging the window edge would
        // otherwise queue one resolution change per pixel.
        batch.retain(|queued| !matches!(queued, Input::Resize { .. }));
        batch.push(input);
        return;
    }
    if is_plain_move(&input) {
        if let Some(Input::Pointer { buttons: previous, .. }) = batch.last() {
            if previous.contains(PointerFlags::MOVE) && !previous.contains(PointerFlags::DOWN) {
                *batch.last_mut().expect("just matched") = input;
                return;
            }
        }
    }
    batch.push(input);
}

/// Turn one UI input into the wire events the session understands. Pointer
/// moves also update the client-side pointer sprite, hence the `&mut image`.
fn encode(input: Input, stage: &mut ActiveStage, image: &mut DecodedImage) -> Vec<FastPathInputEvent> {
    match input {
        Input::Pointer { x, y, buttons } => {
            stage.update_mouse_pos(x, y);
            let _ = image;
            vec![FastPathInputEvent::MouseEvent(MousePdu {
                // The caller decides: MOVE for a move, DOWN for a press, neither
                // for a release. Forcing MOVE here made every "up" a move.
                flags: buttons,
                number_of_wheel_rotation_units: 0,
                x_position: x,
                y_position: y,
            })]
        }
        Input::Wheel { x, y, units, up, horizontal } => vec![FastPathInputEvent::MouseEvent(MousePdu {
            flags: if horizontal {
                PointerFlags::HORIZONTAL_WHEEL
            } else {
                PointerFlags::VERTICAL_WHEEL
            } | if up {
                PointerFlags::empty()
            } else {
                PointerFlags::WHEEL_NEGATIVE
            },
            number_of_wheel_rotation_units: units,
            x_position: x,
            y_position: y,
        })],
        Input::Zoom { x, y, units, zoom_in } => {
            let wheel = FastPathInputEvent::MouseEvent(MousePdu {
                flags: PointerFlags::VERTICAL_WHEEL
                    | if zoom_in {
                        PointerFlags::empty()
                    } else {
                        PointerFlags::WHEEL_NEGATIVE
                    },
                number_of_wheel_rotation_units: units,
                x_position: x,
                y_position: y,
            });
            // Control down, the wheel, Control up: one pinch reads as one
            // Ctrl+wheel burst, and the modifier is never left held down if the
            // gesture stops mid-way. 0x1D is the physical Control scan code.
            vec![
                FastPathInputEvent::KeyboardEvent(KeyboardFlags::empty(), 0x1D),
                wheel,
                FastPathInputEvent::KeyboardEvent(KeyboardFlags::RELEASE, 0x1D),
            ]
        }
        Input::Scan { code, extended, down } => {
            let mut flags = KeyboardFlags::empty();
            if extended {
                flags |= KeyboardFlags::EXTENDED;
            }
            if !down {
                flags |= KeyboardFlags::RELEASE;
            }
            vec![FastPathInputEvent::KeyboardEvent(flags, code)]
        }
        Input::Text { ch, down } => {
            let Ok(code) = u16::try_from(u32::from(ch)) else {
                return Vec::new();
            };
            let mut flags = KeyboardFlags::empty();
            if !down {
                flags |= KeyboardFlags::RELEASE;
            }
            vec![FastPathInputEvent::UnicodeKeyboardEvent(flags, code)]
        }
        // A resize is not an input event: it rides the Display Control channel,
        // which the session loop handles before this point.
        Input::Resize { .. } => Vec::new(),
    }
}

/// The bounding box of an announced monitor layout, in remote pixels.
///
/// RDP measures a monitor's origin from the top-left of the primary one, so a
/// desktop of several screens is the union of the rectangles; a single screen
/// is simply its own width and height.
fn layout_size(monitors: &[ironrdp_pdu::gcc::Monitor]) -> (u16, u16) {
    let (mut left, mut top, mut right, mut bottom) = (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
    for monitor in monitors {
        left = left.min(monitor.left);
        top = top.min(monitor.top);
        right = right.max(monitor.right);
        bottom = bottom.max(monitor.bottom);
    }
    if monitors.is_empty() || right <= left || bottom <= top {
        return (0, 0);
    }
    (
        u16::try_from(right - left).unwrap_or(0),
        u16::try_from(bottom - top).unwrap_or(0),
    )
}

/// Which pointer an output asks for, if it says anything about the pointer.
///
/// `PointerDefault` is the far side saying "show your own pointer", and
/// `PointerHidden` that it is out of sight. A `PointerBitmap` is the shape the
/// tab has to draw, which is where the hotspot and the pixels come from.
fn pointer_change(output: &ActiveStageOutput) -> Option<Pointer> {
    match output {
        ActiveStageOutput::PointerDefault => Some(Pointer::System),
        ActiveStageOutput::PointerHidden => Some(Pointer::Hidden),
        ActiveStageOutput::PointerBitmap(pointer) => Some(Pointer::Bitmap(PointerBitmap {
            width: pointer.width,
            height: pointer.height,
            hotspot_x: pointer.hotspot_x,
            hotspot_y: pointer.hotspot_y,
            pixels: pointer.bitmap_data.clone(),
        })),
        _ => None,
    }
}

fn write_frames(outputs: Vec<ActiveStageOutput>, framed: &mut Upgraded, meter: &Meter) -> Result<(), String> {
    for output in outputs {
        if let ActiveStageOutput::ResponseFrame(frame) = output {
            framed.write_all(&frame).map_err(write_error)?;
            meter.sent(frame.len());
        }
    }
    Ok(())
}

fn write_error(error: std::io::Error) -> String {
    format!("{}: {error}", t("无法写入远程连接", "cannot write to the connection"))
}

/// Pull every DVC payload already waiting on the RDP-UDP tunnel, composite it
/// into the session image, and push the pipeline's replies back through the
/// tunnel instead of the main connection.
///
/// Each payload is painted as soon as it is processed: the session clears its
/// damage list at the start of every tunnel call, so painting only once after
/// the whole batch would drop every frame completed before the last payload.
///
/// Returns `(terminated, painted, resized)`: `terminated` when the server ended
/// the session, `painted` when any payload produced new pixels, and `resized`
/// when the image changed shape underneath us.
fn process_udp_payloads(
    udp: &UdpTunnel,
    stage: &mut ActiveStage,
    image: &mut DecodedImage,
    frame: &Mutex<Frame>,
    meter: &Meter,
) -> Result<(bool, bool, Option<(u16, u16)>), String> {
    let mut terminated = false;
    let mut painted = false;
    let mut resized = None;
    let mut count = 0usize;
    let mut drain_bytes = 0usize;
    let mut max_len = 0usize;
    // Which channels' DVC traffic is actually riding the tunnel: a per-channel
    // histogram over this drain. The channel id sits at byte1 for the PDU
    // families that carry one (cmd 1,2,3,4,6,7 — the high nibble of byte0);
    // Capability/SoftSync (5,8,9) carry no channel.
    let mut chan_hist: [u32; 32] = [0; 32];
    // Data-family payloads at or above this size are the graphics (H.264)
    // payload, not control chatter.
    const BIG: usize = 512;
    let mut big_data = 0u32;
    while let Some(payload) = udp.try_recv() {
        count += 1;
        drain_bytes += payload.len();
        max_len = max_len.max(payload.len());
        if let Some(&b0) = payload.first() {
            let cmd = (b0 >> 4) & 0x0f;
            if matches!(cmd, 0x02 | 0x03 | 0x06 | 0x07) && payload.len() >= BIG {
                big_data += 1;
            }
            if matches!(cmd, 0x01 | 0x02 | 0x03 | 0x04 | 0x06 | 0x07) {
                let ch = usize::from(payload.get(1).copied().unwrap_or(0));
                if ch < 32 {
                    chan_hist[ch] += 1;
                }
            }
        }
        meter.took(payload.len());
        let (batch, outputs) =
            match stage.process_dvc_tunnel(image, SoftSyncTunnelType::RELIABLE_UDP, &payload) {
                Ok(value) => value,
                Err(error) => {
                    // 诊断：`{error}` 只有 Display 首层（`[payload error] PDU error`），子因藏在 source 链里
                    // （通道未选中 / PDU 解码失败 / 管线语义，各自文案不同）。DRDYNVC 用紧凑 1 字节头：
                    // byte0 高 4 位是 PDU 类型（cmd），Data/Create/Close 的 channelId 紧跟在 byte0 后
                    // （小 id 为 1 字节，即 byte1），首 32 字节 hex 可据此读出类型与通道号。
                    let mut chain = vec![error.to_string()];
                    let mut source = std::error::Error::source(&error);
                    while let Some(cause) = source {
                        chain.push(cause.to_string());
                        source = std::error::Error::source(cause);
                    }
                    let head_hex = payload
                        .iter()
                        .take(32)
                        .map(|b| format!("{:02x}", *b))
                        .collect::<Vec<_>>()
                        .join(" ");
                    tracing::warn!(
                        payload_len = payload.len(),
                        head_hex = %head_hex,
                        error_chain = %chain.join(" | "),
                        "rdp: RDP-UDP DVC tunnel payload failed to process"
                    );
                    return Err(format!(
                        "{}: {error}",
                        t("无法解析远程画面", "cannot decode the remote screen")
                    ));
                }
            };
        // Replies stay unframed on the tunnel: encode each and hand it to the
        // sideband rather than the main connection.
        for message in batch.messages() {
            let bytes = message
                .encode_unframed_pdu()
                .map_err(|error| format!("{}: {error}", t("无法发送输入", "cannot send input")))?;
            let len = bytes.len();
            // The first replies name the channel they rode, so a missing frame
            // acknowledgement is visible in the log instead of guessed at.
            // "queued" is exact: the sideband may still drop it, with its own
            // warning line when it does.
            static REPLY_LOGGED: AtomicU64 = AtomicU64::new(0);
            if REPLY_LOGGED.load(Ordering::Relaxed) < 8 {
                let n = REPLY_LOGGED.fetch_add(1, Ordering::Relaxed) + 1;
                tracing::debug!(
                    reply = n,
                    channel = batch.channel_id(),
                    len,
                    "rdp-udp: tunnel reply queued"
                );
            }
            udp.send(bytes);
            meter.sent(len);
        }
        for output in &outputs {
            if matches!(output, ActiveStageOutput::Terminate(_)) {
                terminated = true;
            }
        }
        let (chunk_painted, chunk_resized) = copy_damage(stage, image, frame);
        painted |= chunk_painted;
        if chunk_resized.is_some() {
            resized = chunk_resized;
        }
    }
    // A rate-limited look at the tunnel's flow: which channels are riding it,
    // and whether any large graphics payloads are among them (`big_data`).
    if count > 0 {
        use std::sync::atomic::{AtomicU64, Ordering};
        static LAST_FLOW_LOG: AtomicU64 = AtomicU64::new(0);
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
            .unwrap_or(0);
        if now_ms.saturating_sub(LAST_FLOW_LOG.load(Ordering::Relaxed)) >= 3000 {
            LAST_FLOW_LOG.store(now_ms, Ordering::Relaxed);
            let channels = chan_hist
                .iter()
                .enumerate()
                .filter(|(_, c)| **c > 0)
                .map(|(i, c)| format!("ch{i}x{c}"))
                .collect::<Vec<_>>()
                .join(" ");
            tracing::debug!(
                count,
                bytes = drain_bytes,
                max_len,
                big_data,
                channels = %channels,
                "rdp: RDP-UDP tunnel drain (per call)"
            );
        }
    }
    Ok((terminated, painted, resized))
}

/// Refresh the shared buffer for whatever the last call changed. Returns
/// `(painted, resized)`: the latter is set when the image size changed underneath
/// us, which the tab has to hear about so it scales the new frame correctly.
fn copy_damage(
    stage: &mut ActiveStage,
    image: &mut DecodedImage,
    frame: &Mutex<Frame>,
) -> (bool, Option<(u16, u16)>) {
    // A GFX ResetGraphics resizes the image without the connection sequence a
    // bitmap resize goes through. Bring the frame along first: otherwise every
    // damage region below would fail the size check and the picture would freeze.
    let resized = frame
        .lock()
        .is_ok_and(|f| (f.width, f.height) != (image.width(), image.height()));
    let resized = if resized {
        let size = (image.width(), image.height());
        resize_frame(frame, size.0, size.1);
        Some(size)
    } else {
        None
    };

    let damaged = stage.take_damage_regions();
    if damaged.is_empty() {
        return (false, resized);
    }
    let Ok(mut frame) = frame.lock() else {
        return (false, resized);
    };
    for rect in &damaged {
        blit(image, rect, &mut frame.pixels);
    }
    frame.seq = frame.seq.wrapping_add(1);
    // A rate-limited look at what this refresh actually covered: how many
    // damaged rectangles, their combined bounding box, and the canvas it was
    // blitted into. A box far smaller than the image, while the picture still
    // reads as half-painted, is damage that never reached the compositor.
    {
        use std::sync::atomic::{AtomicU64, Ordering};
        static LAST_COVERAGE_LOG: AtomicU64 = AtomicU64::new(0);
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
            .unwrap_or(0);
        if now_ms.saturating_sub(LAST_COVERAGE_LOG.load(Ordering::Relaxed)) >= 3000 {
            LAST_COVERAGE_LOG.store(now_ms, Ordering::Relaxed);
            let (left, top, right, bottom) = damaged.iter().fold(
                (u32::MAX, u32::MAX, 0u32, 0u32),
                |(left, top, right, bottom), rect| {
                    (
                        left.min(u32::from(rect.left)),
                        top.min(u32::from(rect.top)),
                        right.max(u32::from(rect.right)),
                        bottom.max(u32::from(rect.bottom)),
                    )
                },
            );
            tracing::debug!(
                rects = damaged.len(),
                bbox = %format!("{left}..{right} x {top}..{bottom}"),
                image = %format!("{}x{}", image.width(), image.height()),
                frame = %format!("{}x{}", frame.width, frame.height),
                "rdp: damage coverage"
            );
        }
    }
    (true, resized)
}

/// Copy one damaged rectangle out of the session image into the RGBA buffer.
///
/// `DecodedImage` keeps the whole screen with its own stride, so a rectangle's
/// rows are not contiguous with each other.
///
/// A pixel the far side has not painted is left alone. A `ResetGraphics` — what
/// the graphics pipeline answers a size change with — zero-fills the session
/// image, and the session then widens the *first* update after it to the whole
/// image (`ActiveStage::widen_to_full_refresh`). That region is the whole
/// desktop, but only part of it carries pixels: copying it in full replaces the
/// stretched picture with black everywhere the far side has not repainted yet,
/// and a server that then sends only what changed leaves it black for the rest
/// of the session. Every codec writes an opaque alpha byte (H.264, RemoteFX and
/// the bitmap paths all do), so four zero bytes are exactly a pixel nobody has
/// written since the image was cleared, and the pixel already in the frame is
/// the better answer — it is the desktop as it was, which is what the stretch
/// put there.
fn blit(image: &DecodedImage, rect: &InclusiveRectangle, out: &mut [u8]) {
    copy_painted(image.data(), image.stride(), usize::from(image.width()), rect, out);
}

/// Copy one rectangle out of a buffer of `stride`-byte rows into one of
/// `width`-pixel rows, leaving alone the pixels the far side has not painted.
///
/// A pixel of four zero bytes is one nobody has written since the session image
/// was cleared — every codec stamps an opaque alpha byte — so the pixel already
/// in the destination is the better answer. Splitting this out of [`blit`] is
/// what lets the rule be tested without a live session: only the session can
/// hand out a `DecodedImage`, and only through the protocol.
fn copy_painted(source: &[u8], stride: usize, width: usize, rect: &InclusiveRectangle, out: &mut [u8]) {
    const UNPAINTED: [u8; 4] = [0, 0, 0, 0];
    let row = usize::from(rect.width()) * 4;
    let left = usize::from(rect.left) * 4;
    let top = usize::from(rect.top);
    for y in 0..usize::from(rect.height()) {
        let from = (top + y) * stride + left;
        let to = (top + y) * width * 4 + left;
        if from + row > source.len() || to + row > out.len() {
            return;
        }
        let source = &source[from..from + row];
        let target = &mut out[to..to + row];
        // The common case after a reset and before any repaint: the row is
        // entirely the clears, and it keeps the picture that was there.
        if source.iter().all(|&byte| byte == 0) {
            continue;
        }
        // A row the repaint only partly covers: the painted pixels go in, the
        // cleared ones stay as they were.
        if source.chunks_exact(4).any(|pixel| pixel == UNPAINTED) {
            for (target, source) in target.chunks_exact_mut(4).zip(source.chunks_exact(4)) {
                if source != UNPAINTED {
                    target.copy_from_slice(source);
                }
            }
        } else {
            target.copy_from_slice(source);
        }
    }
}

/// Passive EGFX handler: `ActiveStage` composites decoded frames into the
/// session image itself, so this only chooses the capability sets the client
/// advertises, logs the set the server confirms, and keeps a per-codec frame
/// count for diagnosing a session that stays slow.
struct GfxHandler {
    avc444: bool,
    counts: CodecCounts,
    last_counts_log: std::time::Instant,
}

#[derive(Default)]
struct CodecCounts {
    frames: u64,
    avc420: u64,
    avc444: u64,
    rfx: u64,
    clear: u64,
    planar: u64,
    raw: u64,
    alpha: u64,
}

impl GfxHandler {
    fn new(avc444: bool) -> Self {
        Self {
            avc444,
            counts: CodecCounts::default(),
            last_counts_log: std::time::Instant::now(),
        }
    }

    fn log_counts_if_due(&mut self) {
        const EVERY: std::time::Duration = std::time::Duration::from_secs(5);
        if self.last_counts_log.elapsed() < EVERY {
            return;
        }
        self.last_counts_log = std::time::Instant::now();
        let c = &self.counts;
        tracing::debug!(
            frames = c.frames,
            avc420 = c.avc420,
            avc444 = c.avc444,
            rfx = c.rfx,
            clear = c.clear,
            planar = c.planar,
            raw = c.raw,
            alpha = c.alpha,
            // Cumulative: bitmap updates, not frames — one frame may arrive as
            // many tiles (progressive) and `frames` counts the completions.
            "rdp: gfx counters"
        );
    }
}

impl ironrdp_egfx::client::GraphicsPipelineHandler for GfxHandler {
    /// Which EGFX capability sets to advertise.
    ///
    /// The server picks the strongest advertised set. The version 10 sets
    /// (`V10` … `V10_7`) imply AVC444; with the AVC444 policy left disabled a
    /// Windows server does not downgrade to AVC420 — it just never sends H.264
    /// at all and stays on RFX (single-digit frame rates on a public link).
    /// mstsc avoids that by advertising AVC420 through `V8_1` only, so that is
    /// the default here; the version 10 sets are opt-in per session.
    fn capabilities(&self) -> Vec<ironrdp_egfx::pdu::CapabilitySet> {
        use ironrdp_egfx::pdu::{
            CapabilitiesV10Flags, CapabilitiesV103Flags, CapabilitiesV104Flags,
            CapabilitiesV107Flags, CapabilitiesV81Flags, CapabilitiesV8Flags, CapabilitySet,
        };
        if !self.avc444 {
            return vec![
                CapabilitySet::V8_1 {
                    flags: CapabilitiesV81Flags::AVC420_ENABLED | CapabilitiesV81Flags::SMALL_CACHE,
                },
                CapabilitySet::V8 {
                    flags: CapabilitiesV8Flags::SMALL_CACHE,
                },
            ];
        }
        // Mirror of the ironrdp-egfx default (keep in sync with the pinned
        // 0.5 series): leads with AVC444 and keeps AVC420/V8 as fallbacks.
        vec![
            CapabilitySet::V10_7 {
                flags: CapabilitiesV107Flags::SMALL_CACHE,
            },
            CapabilitySet::V10_6 {
                flags: CapabilitiesV104Flags::SMALL_CACHE,
            },
            CapabilitySet::V10_5 {
                flags: CapabilitiesV104Flags::SMALL_CACHE,
            },
            CapabilitySet::V10_4 {
                flags: CapabilitiesV104Flags::SMALL_CACHE,
            },
            CapabilitySet::V10_3 {
                flags: CapabilitiesV103Flags::empty(),
            },
            CapabilitySet::V10_2 {
                flags: CapabilitiesV10Flags::SMALL_CACHE,
            },
            CapabilitySet::V10_1,
            CapabilitySet::V10 {
                flags: CapabilitiesV10Flags::SMALL_CACHE,
            },
            CapabilitySet::V8_1 {
                flags: CapabilitiesV81Flags::AVC420_ENABLED | CapabilitiesV81Flags::SMALL_CACHE,
            },
            CapabilitySet::V8 {
                flags: CapabilitiesV8Flags::SMALL_CACHE,
            },
        ]
    }

    fn on_capabilities_confirmed(&mut self, caps: &ironrdp_egfx::pdu::CapabilitySet) {
        // The set the server picked decides everything after this point: AVC
        // means H.264 frames, V8 means RFX. A public-internet session that ends
        // up on V8 is the one that crawls, so this is the line to watch.
        tracing::info!("rdp: graphics capability set confirmed: {caps:?}");
    }

    fn on_bitmap_updated(&mut self, update: &ironrdp_egfx::client::BitmapUpdate) {
        use ironrdp_egfx::pdu::Codec1Type;
        match update.codec_id {
            Codec1Type::Avc420 => self.counts.avc420 += 1,
            Codec1Type::Avc444 | Codec1Type::Avc444v2 => self.counts.avc444 += 1,
            Codec1Type::RemoteFx => self.counts.rfx += 1,
            Codec1Type::ClearCodec => self.counts.clear += 1,
            Codec1Type::Planar => self.counts.planar += 1,
            Codec1Type::Alpha => self.counts.alpha += 1,
            // Progressive tiles are delivered as uncompressed after decoding.
            Codec1Type::Uncompressed => self.counts.raw += 1,
        }
        self.log_counts_if_due();
    }

    fn on_frame_complete(&mut self, _frame_id: u32) {
        self.counts.frames += 1;
        self.log_counts_if_due();
    }
}

/// The H.264 (AVC444/AVC420) decoder for the graphics pipeline.
///
/// Bundled OpenH264 compiles in-tree, so the only failure mode is the decoder
/// refusing to start; when that happens the pipeline falls back to the legacy
/// codecs instead of breaking the connection.
fn load_h264_decoder() -> Option<Box<dyn ironrdp_egfx::decode::H264Decoder>> {
    match ironrdp_egfx::decode::OpenH264Decoder::new() {
        Ok(decoder) => Some(Box::new(decoder)),
        Err(error) => {
            tracing::warn!("rdp: H.264 decoder unavailable: {error}; using legacy codecs");
            None
        }
    }
}

fn connector_config(config: &Config) -> ironrdp_connector::Config {
    ironrdp_connector::Config {
        desktop_size: ironrdp_connector::DesktopSize {
            width: config.width,
            height: config.height,
        },
        monitor_layout: None,
        desktop_scale_factor: 0,
        desktop_physical_size: None,
        desktop_orientation: None,
        device_scale_factor: None,
        monitor_extended_layout: None,
        relative_mouse_input: false,
        // TLS and NLA are both advertised, so a Windows server picks NLA while
        // xrdp (which has no NLA) still gets TLS. Standard RDP security is not
        // implemented by IronRDP, so it is not advertised either.
        enable_tls: true,
        enable_credssp: true,
        enable_standard_rdp_security: false,
        credentials: Credentials::UsernamePassword {
            username: config.user.clone(),
            password: config.password.clone(),
        },
        domain: if config.domain.is_empty() {
            None
        } else {
            Some(config.domain.clone())
        },
        client_build: 0,
        client_name: "meatshell".to_owned(),
        keyboard_type: KeyboardType::IBM_ENHANCED,
        keyboard_subtype: 0,
        keyboard_functional_keys_count: 12,
        keyboard_layout: 0,
        connection_type: ConnectionType::Lan,
        ime_file_name: String::new(),
        bitmap: None,
        dig_product_id: String::new(),
        client_dir: String::new(),
        alternate_shell: String::new(),
        work_dir: String::new(),
        remote_application_mode: false,
        rail_support_level: RailSupportLevel::SUPPORTED,
        platform: platform(),
        hardware_id: None,
        request_data: None,
        // Servers without NLA (xrdp among them) never see the password during
        // the handshake: they fall back to their own login window and the tab
        // would open onto a form nobody filled in. The flag makes the client
        // info carry the credentials, which is what a saved-password client
        // does.
        autologon: true,
        enable_audio_playback: false,
        enable_audio_capture: false,
        performance_flags: PerformanceFlags::default(),
        license_cache: None,
        timezone_info: TimezoneInfo::default(),
        // Bulk compression stays off: xrdp's compressed stream does not survive
        // IronRDP's decompressor today, and the bandwidth only matters on a
        // slow link.
        compression_type: None::<CompressionType>,
        enable_server_pointer: true,
        // The tab draws the pointer, so IronRDP must not paint it into the
        // frame: a composited pointer can only move when the desktop repaints,
        // which is what made the arrow crawl and, for the standard one, vanish
        // altogether (#625). Accelerated mode hands the bitmap over instead —
        // straight alpha, which is what the renderer wants.
        pointer_software_rendering: false,
        // Advertise reliable UDP multitransport with Soft-Sync: a willing
        // server sends its Initiate Multitransport Request and the transport
        // is wired through `UdpTunnel` (ironrdp-rdpeudp-tokio). Without the
        // advertisement the server never asks and the session stays TCP-only
        // — the single-digit-fps path over a VPN. FECR only: the lossy
        // variant has no implementation in the RDP-UDP crates.
        multitransport_flags: Some(
            MultiTransportFlags::TRANSPORT_TYPE_UDP_FECR | MultiTransportFlags::SOFT_SYNC_TCP_TO_UDP,
        ),
        support_dyn_vc_gfx_protocol: config.gfx,
    }
}

fn platform() -> MajorPlatformType {
    if cfg!(windows) {
        MajorPlatformType::WINDOWS
    } else if cfg!(target_os = "macos") {
        MajorPlatformType::MACINTOSH
    } else {
        MajorPlatformType::UNIX
    }
}

type Upgraded = Framed<tokio_rustls::rustls::StreamOwned<tokio_rustls::rustls::ClientConnection, TcpStream>>;

fn handshake(config: &Config) -> Result<(ConnectionResult, Upgraded, Option<UdpTunnel>), String> {
    use std::net::ToSocketAddrs as _;

    let address = (config.host.as_str(), config.port)
        .to_socket_addrs()
        .map_err(|error| format!("{}: {error}", t("无法解析主机", "cannot resolve the host")))?
        .next()
        .ok_or_else(|| t("主机没有可用地址", "the host has no usable address").to_string())?;

    let tcp = TcpStream::connect(address)
        .map_err(|error| format!("{}: {error}", t("无法连接远程桌面", "cannot reach the remote desktop")))?;
    tcp.set_read_timeout(Some(HANDSHAKE_TIMEOUT))
        .map_err(|error| format!("{}: {error}", t("无法设置读超时", "cannot set the read timeout")))?;
    let _ = tcp.set_nodelay(true);
    let client_addr = tcp
        .local_addr()
        .map_err(|error| format!("{}: {error}", t("无法读取本地地址", "cannot read the local address")))?;

    let mut framed = Framed::new(tcp);
    // The Display Control channel is what lets the desktop be resized to the
    // tab, instead of connecting at one fixed size and being letterboxed
    // whenever the window has another shape. It rides on the dynamic channel
    // multiplexer, which has to be registered as a static channel of its own.
    let dynamic = DrdynvcClient::new()
        .with_dynamic_channel(DisplayControlClient::new(|_| Ok(Vec::new())));
    // GFX frames arrive on the graphics DVC. Registering the pipeline lets
    // `ActiveStage` decode and composite them into the same image; without it
    // the server would have no player to negotiate EGFX with.
    let dynamic = if config.gfx {
        // The decoder is what lets us advertise H.264 at all: without it every
        // capability set that implies it is filtered out of the advertisement
        // and the server falls back to V8 (RFX/ClearCodec), which on a public
        // network crawls at single-digit frame rates. A decoder that fails to
        // start still leaves us on V8, so the connection never depends on it.
        // AVC444 is opt-in: advertising only the version 10 sets (the old
        // behaviour) makes a server whose AVC444 policy is disabled stop at
        // RFX instead of using AVC420, so the default offers V8_1 alone.
        dynamic.with_dynamic_channel(ironrdp_egfx::client::GraphicsPipelineClient::new(
            Box::new(GfxHandler::new(config.avc444)),
            load_h264_decoder(),
        ))
    } else {
        dynamic
    };
    let connector = ClientConnector::new(connector_config(config), client_addr)
        .with_static_channel(dynamic)
        // [MS-RDPEFS] Appendix A: the far side only speaks RDPDR to a client
        // that also offers rdpsnd, so the sound channel is announced even
        // though nothing is played here (`enable_audio_playback` is off). It
        // answers nothing and drops what arrives.
        .with_static_channel(SilentSound);
    // Drive redirection: the folder this tab shares appears on the far side as
    // a disk, and the drag between it and the remote desktop is a plain file
    // move the far side performs (`src/rdp_share.rs`). The channel is
    // registered either way — with no folder it simply announces no device —
    // so the connector's type stays the same on both paths.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let connector = connector.with_static_channel(drive_channel(config.share.as_deref()));
    // The clipboard channel. It is also what makes "drag a file out of the
    // remote window" possible at all: the remote's drag publishes the file list
    // on the clipboard, and the platform backend turns it into local file URLs
    // whose bytes Finder pulls on demand (`src/rdp_clip.rs`).
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let mut connector = match config.clipboard.as_ref() {
        Some(link) => connector.with_static_channel(cliprdr_channel(&link.factory)),
        None => connector,
    };
    // Windows has neither channel, so nothing above rebinds it as mutable.
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let mut connector = connector;
    let should_upgrade = ironrdp_blocking::connect_begin(&mut framed, &mut connector)
        .map_err(|error| format!("{}: {}", t("握手失败", "the handshake failed"), error.report()))?;

    let stream = framed.into_inner_no_leftover();
    let (stream, server_public_key) = upgrade_tls(stream, &config.host)?;
    let _ = ironrdp_blocking::mark_as_upgraded(should_upgrade, &mut connector);
    let mut framed = Framed::new(stream);

    let mut network_client = HttpNetworkClient;
    // Drive the sequence to the end ourselves instead of the blocking crate's
    // `connect_finalize`, which auto-declines the server's multitransport
    // request. This is the only way to take up the reliable-UDP sideband: the
    // server surfaces the request, we open the tunnel, and report the outcome.
    let (outcome, udp) = connect_finalize(
        connector,
        &mut framed,
        &mut network_client,
        config.host.clone().into(),
        server_public_key,
        None,
        address,
        // The automatic fallback after a stalled tunnel reconnects with the
        // sideband declined; the environment switch still applies to fresh
        // attempts.
        rdp_udp_enabled() && !config.force_no_udp,
    )
    .map_err(|error| logon_failure(&error, config))?;
    let result = outcome
        .into_connected()
        .map_err(|error| {
            format!(
                "{}: {}",
                t("服务器要求重定向", "the server asked for a redirection"),
                error.report()
            )
        })?;

    // From here on the worker polls: short reads, then look for input. The
    // timeout must be set on the very socket the loop reads from: setting it
    // through a second handle left the 20s handshake value in force on
    // Windows, so after Soft-Sync (TCP goes quiet) the loop woke only once a
    // time the timeout expired — pixels, input and frame acknowledgements
    // all ran in 20s batches.
    {
        let (tls_stream, _) = framed.get_inner_mut();
        tls_stream
            .get_ref()
            .set_read_timeout(Some(READ_TIMEOUT))
            .map_err(|error| format!("{}: {error}", t("无法设置读超时", "cannot set the read timeout")))?;
    }
    tracing::debug!("rdp: session read timeout is now {READ_TIMEOUT:?}");

    Ok((result, framed, udp))
}

/// Whether to take up the RDP-UDP sideband when a server offers it.
///
/// `MEATSHELL_RDP_UDP=0` switches it off again without a rebuild — the fallback
/// is the TCP-only path the session always ran before the sideband existed.
fn rdp_udp_enabled() -> bool {
    std::env::var_os("MEATSHELL_RDP_UDP").is_none_or(|value| value != "0")
}

/// Drive the rest of the connection sequence, answering the server's
/// Initiate Multitransport Request instead of auto-declining it.
///
/// Mirrors `ironrdp_blocking::connect_finalize`, whose CredSSP step and
/// auto-decline of multitransport are private; the only change is that the
/// multitransport branch below opens the reliable-UDP sideband when it is
/// offered, and hands it back to the caller.
fn connect_finalize(
    mut connector: ClientConnector,
    framed: &mut Upgraded,
    network_client: &mut HttpNetworkClient,
    server_name: ServerName,
    server_public_key: Vec<u8>,
    kerberos_config: Option<KerberosConfig>,
    server_addr: SocketAddr,
    udp_enabled: bool,
) -> Result<(ConnectionOutcome, Option<UdpTunnel>), ironrdp_connector::ConnectorError> {
    let mut buf = WriteBuf::new();
    let mut udp: Option<UdpTunnel> = None;

    if connector.should_perform_credssp() {
        perform_credssp_step(
            &mut connector,
            framed,
            network_client,
            &mut buf,
            &server_name,
            server_public_key,
            kerberos_config,
        )?;
    }

    let outcome = loop {
        if connector.should_perform_multitransport() {
            let request = connector.multitransport_request().expect("pending request");
            let written = if udp.is_none() {
                match UdpTunnel::try_bootstrap(request, server_addr, server_name.as_str(), udp_enabled) {
                    Some(tunnel) => {
                        udp = Some(tunnel);
                        connector.complete_multitransport(MultitransportResult::Success, &mut buf)?
                    }
                    None => connector.skip_multitransport(&mut buf)?,
                }
            } else {
                // The reliable sideband is already up; a second request (the
                // lossy variant, when the server offers both) is declined.
                connector.skip_multitransport(&mut buf)?
            };
            if written.size().is_some() {
                framed
                    .write_all(buf.filled())
                    .map_err(|error| ironrdp_connector::custom_err!("write all", error))?;
            }
            continue;
        }

        ironrdp_blocking::single_sequence_step(framed, &mut connector, &mut buf)?;

        if let Some(outcome) = connector.state.take_outcome() {
            break outcome;
        }
    };

    match &outcome {
        ConnectionOutcome::Connected(_) => tracing::info!("Connected with success"),
        ConnectionOutcome::Redirected(redirection) => {
            tracing::info!(session_id = redirection.session_id, "Server redirected the connection")
        }
    }

    Ok((outcome, udp))
}

/// The CredSSP (NLA) step of the connection sequence.
///
/// Copied from `ironrdp-blocking` 0.12, where it is private to
/// `connect_finalize`; only the following multitransport step differs here.
fn perform_credssp_step(
    connector: &mut ClientConnector,
    framed: &mut Upgraded,
    network_client: &mut HttpNetworkClient,
    buf: &mut WriteBuf,
    server_name: &ServerName,
    server_public_key: Vec<u8>,
    kerberos_config: Option<KerberosConfig>,
) -> Result<(), ironrdp_connector::ConnectorError> {
    debug_assert!(connector.should_perform_credssp());

    let selected_protocol = match connector.state {
        ClientConnectorState::Credssp { selected_protocol, .. } => selected_protocol,
        _ => return Err(ironrdp_connector::general_err!("invalid connector state for the CredSSP sequence")),
    };

    let (mut sequence, mut ts_request) = CredsspSequence::init(
        connector.config.credentials.clone(),
        connector.config.domain.as_deref(),
        selected_protocol,
        server_name.clone(),
        server_public_key,
        kerberos_config,
    )?;

    loop {
        let client_state = {
            let mut generator = sequence.process_ts_request(ts_request);
            resolve_generator(&mut generator, network_client)?
        };

        buf.clear();
        let written = sequence.handle_process_result(client_state, buf)?;

        if let Some(response_len) = written.size() {
            let response = &buf[..response_len];
            tracing::trace!(response_len, "Send response");
            framed
                .write_all(response)
                .map_err(|error| ironrdp_connector::custom_err!("write all", error))?;
        }

        let Some(next_pdu_hint) = sequence.next_pdu_hint() else {
            break;
        };

        tracing::debug!(
            connector.state = connector.state.name(),
            hint = ?next_pdu_hint,
            "Wait for PDU"
        );

        let pdu = framed
            .read_by_hint(next_pdu_hint)
            .map_err(|error| ironrdp_connector::custom_err!("read frame by hint", error))?;

        tracing::trace!(length = pdu.len(), "PDU received");

        if let Some(next_request) = sequence.decode_server_message(&pdu)? {
            ts_request = next_request;
        } else {
            break;
        }
    }

    connector.mark_credssp_as_done();

    Ok(())
}

/// Drive the CredSSP generator's network round trips to completion.
///
/// Copied from `ironrdp-blocking` 0.12 (private there).
fn resolve_generator(
    generator: &mut CredsspProcessGenerator<'_>,
    network_client: &mut HttpNetworkClient,
) -> Result<ClientState, ironrdp_connector::ConnectorError> {
    use ironrdp_connector::ConnectorErrorKind;

    let mut state = generator.start();

    loop {
        match state {
            GeneratorState::Suspended(request) => {
                let response = network_client
                    .send(&request)
                    .map_err(|error| ironrdp_connector::ConnectorError::new("network client send", ConnectorErrorKind::Credssp(error)))?;
                state = generator.resume(Ok(response));
            }
            GeneratorState::Completed(client_state) => {
                break client_state.map_err(|error| {
                    ironrdp_connector::ConnectorError::new("CredSSP", ConnectorErrorKind::Credssp(error))
                });
            }
        }
    }
}

/// Why a logon failed, in words the card can act on.
///
/// IronRDP's `Display` stops at the stage — `[CredSSP] CredSSP` — and keeps the
/// actual cause (a refused password, a certificate the server will not accept,
/// an account that may not log on here) in the source chain, which `{error}`
/// never reaches. `report()` walks it, so the card says what went wrong instead
/// of naming the same stage twice and leaving the user with nothing to try.
fn logon_failure(error: &ironrdp_connector::ConnectorError, config: &Config) -> String {
    let prefix = t(
        "登录远程桌面失败",
        "logging on to the remote desktop failed",
    );
    // CredSSP has nothing to present for an empty user name, so the far side
    // never shows its own login form and the attempt dies before anything can
    // be read back. Point at the setting that is missing instead of relaying
    // that bare rejection.
    if config.user.trim().is_empty() && matches!(error.kind(), ConnectorErrorKind::Credssp(_)) {
        return format!(
            "{prefix}: {}",
            t(
                "会话没有填写用户名，而服务端要求先登录（NLA）",
                "the session has no user name, and the server requires a logon first (NLA)"
            )
        );
    }
    format!("{prefix}: {}", error.report())
}

/// The channel name the far side knows the sound service by.
const RDPSND_CHANNEL: ironrdp_pdu::gcc::ChannelName =
    ironrdp_pdu::gcc::ChannelName::from_static(b"rdpsnd\0\0");

/// The drive this machine announces, and the name Explorer shows for it.
///
/// RDPDR allows device ids 1..=26 for drives (`C:`..`Z:`); one is enough here.
/// Drive redirection (`drive_channel`) is macOS/Linux only; Windows uses mstsc.
#[cfg(any(target_os = "macos", target_os = "linux"))]
const SHARE_DEVICE_ID: u32 = 1;
#[cfg(any(target_os = "macos", target_os = "linux"))]
const SHARE_NAME: &str = "meatshell";

/// A sound channel that plays nothing.
///
/// It exists only because [MS-RDPEFS] Appendix A<1> has the far side withhold
/// RDPDR traffic from a client that does not announce rdpsnd. The protocol's
/// own format negotiation is answered with silence, which leaves the session
/// with no audio — the same state as `enable_audio_playback: false` below.
///
/// [MS-RDPEFS] Appendix A<1>: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/fd28bfd9-dae2-4a78-abe1-b4efa208b7aa
#[derive(Debug)]
struct SilentSound;

ironrdp_core::impl_as_any!(SilentSound);

impl ironrdp_svc::SvcProcessor for SilentSound {
    fn channel_name(&self) -> ironrdp_pdu::gcc::ChannelName {
        RDPSND_CHANNEL
    }

    fn process(&mut self, _payload: &[u8]) -> ironrdp_pdu::PduResult<Vec<ironrdp_svc::SvcMessage>> {
        Ok(Vec::new())
    }
}

impl ironrdp_svc::SvcClientProcessor for SilentSound {}

/// The RDPDR channel, serving `share` as a disk to the far side.
///
/// With no folder the channel still answers the handshake but announces no
/// device: the far side then shows no extra disk and everything else about the
/// session is unchanged.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn drive_channel(share: Option<&std::path::Path>) -> ironrdp_rdpdr::Rdpdr {
    use ironrdp_rdpdr::{NoopRdpdrBackend, Rdpdr};

    let computer = hostname::get()
        .ok()
        .and_then(|name| name.into_string().ok())
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| SHARE_NAME.to_owned());
    let Some(dir) = share else {
        return Rdpdr::new(Box::new(NoopRdpdrBackend), computer);
    };
    tracing::info!(
        "rdp: sharing {} with the far side as \"{}\"",
        dir.display(),
        SHARE_NAME
    );
    // The backend resolves every path the far side sends one component at a
    // time below this directory, rejecting `..` and never following symlinks,
    // so the share cannot be escaped.
    let backend = ironrdp_rdpdr_native::backend::NixRdpdrBackend::new(dir.to_string_lossy().into_owned());
    Rdpdr::new(Box::new(backend), computer)
        .with_drives(Some(vec![(SHARE_DEVICE_ID, SHARE_NAME.to_owned())]))
}

/// The CLIPRDR channel, backed by the platform clipboard on the UI thread.
///
/// The channel object itself belongs to this (session) thread; only the
/// platform half stays on the UI thread, reached through the factory's message
/// queue.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn cliprdr_channel(
    factory: &Box<dyn ironrdp_cliprdr::backend::CliprdrBackendFactory + Send>,
) -> ironrdp_cliprdr::CliprdrClient {
    ironrdp_cliprdr::CliprdrClient::new(factory.build_cliprdr_backend())
}

/// Turn what the UI-thread clipboard produced into CLIPRDR PDUs.
///
/// Each [`ClipboardMessage`] is one thing the platform backend wants said on
/// the wire; the channel answers with the PDUs to send, which go out the same
/// way every other static-channel message does.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn service_clipboard(
    messages: &std::sync::mpsc::Receiver<ironrdp_cliprdr::backend::ClipboardMessage>,
    stage: &mut ActiveStage,
    framed: &mut Upgraded,
    meter: &Meter,
) -> Result<(), String> {
    use ironrdp_cliprdr::backend::ClipboardMessage;

    loop {
        let message = match messages.try_recv() {
            Ok(message) => message,
            Err(_) => return Ok(()),
        };
        let Some(cliprdr) = stage.get_svc_processor_mut::<ironrdp_cliprdr::CliprdrClient>() else {
            // No channel in this session: drop the queue rather than growing it.
            return Ok(());
        };
        let outgoing = match message {
            ClipboardMessage::SendInitiateCopy(formats) => cliprdr.initiate_copy(&formats),
            ClipboardMessage::SendFormatData(response) => cliprdr.submit_format_data(response),
            ClipboardMessage::SendInitiatePaste(format) => cliprdr.initiate_paste(format),
            ClipboardMessage::SendFileContentsRequest(request) => {
                cliprdr.request_file_contents(request)
            }
            ClipboardMessage::SendFileContentsResponse(response) => {
                cliprdr.submit_file_contents(response)
            }
            ClipboardMessage::SendInitiateFileCopy(files) => cliprdr.initiate_file_copy(files),
            ClipboardMessage::Error(error) => {
                tracing::warn!("rdp: clipboard: {error}");
                continue;
            }
        };
        let outgoing = match outgoing {
            Ok(outgoing) => outgoing,
            Err(error) => {
                tracing::warn!("rdp: clipboard: {error}");
                continue;
            }
        };
        let frame = stage
            .process_svc_processor_messages(outgoing)
            .map_err(|error| format!("{}: {error}", t("无法编码剪贴板消息", "cannot encode clipboard messages")))?;
        framed.write_all(&frame).map_err(write_error)?;
        meter.sent(frame.len());
    }
}

/// Drive the channel's own timers (lock expiry, stale transfers).
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn drive_clipboard_timeouts(
    stage: &mut ActiveStage,
    framed: &mut Upgraded,
    meter: &Meter,
) -> Result<(), String> {
    let Some(cliprdr) = stage.get_svc_processor_mut::<ironrdp_cliprdr::CliprdrClient>() else {
        return Ok(());
    };
    let outgoing = match cliprdr.drive_timeouts() {
        Ok(outgoing) => outgoing,
        Err(error) => {
            tracing::warn!("rdp: clipboard: {error}");
            return Ok(());
        }
    };
    let frame = stage
        .process_svc_processor_messages(outgoing)
        .map_err(|error| format!("{}: {error}", t("无法编码剪贴板消息", "cannot encode clipboard messages")))?;
    if !frame.is_empty() {
        framed.write_all(&frame).map_err(write_error)?;
        meter.sent(frame.len());
    }
    Ok(())
}

fn upgrade_tls(
    stream: TcpStream,
    host: &str,
) -> Result<
    (
        tokio_rustls::rustls::StreamOwned<tokio_rustls::rustls::ClientConnection, TcpStream>,
        Vec<u8>,
    ),
    String,
> {
    use tokio_rustls::rustls;

    // Two crypto providers are in the dependency tree (`ring` for the SSH stack,
    // `aws-lc-rs` for HTTP), so rustls refuses to pick one on its own. `ring` is
    // already built and linked, which keeps the binary free of a second crypto
    // library.
    let _ = rustls::crypto::ring::default_provider().install_default();

    // The certificate is not what protects the logon here: CredSSP proves the
    // server's public key, and xrdp ships a self-signed certificate anyway. This
    // is the same `cert:ignore` policy the FreeRDP command line already uses.
    let mut client = rustls::client::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AcceptAnyCertificate))
        .with_no_client_auth();
    // CredSSP does not support TLS resumption (MS-CSSP 3.1.5).
    client.resumption = rustls::client::Resumption::disabled();

    let name = host
        .to_string()
        .try_into()
        .map_err(|_| format!("{}: {host}", t("主机名无效", "invalid host name")))?;
    let connection = rustls::ClientConnection::new(Arc::new(client), name)
        .map_err(|error| format!("{}: {error}", t("TLS 初始化失败", "TLS setup failed")))?;
    let mut tls = rustls::StreamOwned::new(connection, stream);
    tls.flush()
        .map_err(|error| format!("{}: {error}", t("TLS 握手失败", "the TLS handshake failed")))?;

    let certificate = tls
        .conn
        .peer_certificates()
        .and_then(|certificates| certificates.first())
        .ok_or_else(|| t("服务器没有提供证书", "the server presented no certificate").to_string())?;
    let public_key = server_public_key(certificate)?;
    Ok((tls, public_key))
}

fn server_public_key(certificate: &[u8]) -> Result<Vec<u8>, String> {
    use x509_cert::der::Decode as _;

    let certificate = x509_cert::Certificate::from_der(certificate)
        .map_err(|error| format!("{}: {error}", t("无法解析服务器证书", "cannot parse the server certificate")))?;
    certificate
        .tbs_certificate
        .subject_public_key_info
        .subject_public_key
        .as_bytes()
        .map(<[u8]>::to_vec)
        .ok_or_else(|| t("证书公钥无效", "the certificate key is malformed").to_string())
}

/// CredSSP asks the client to post its tokens over HTTP(S) — that is how NLA
/// talks to a Windows logon server. `ureq` is already in the tree for release
/// checks, so no second HTTP stack is needed.
struct HttpNetworkClient;

impl sspi::network_client::NetworkClient for HttpNetworkClient {
    fn send(&self, request: &sspi::generator::NetworkRequest) -> sspi::Result<Vec<u8>> {
        use sspi::network_client::NetworkProtocol;

        let response = match request.protocol {
            NetworkProtocol::Http | NetworkProtocol::Https => {
                let response = ureq::post(request.url.as_str())
                    .set("Content-Type", "application/sspi-kerberos")
                    .send_bytes(&request.data)
                    .map_err(|error| {
                        sspi::Error::new(
                            sspi::ErrorKind::InternalError,
                            format!("HTTP request failed: {error}"),
                        )
                    })?;
                let mut body = Vec::new();
                use std::io::Read as _;
                response
                    .into_reader()
                    .take(1 << 20)
                    .read_to_end(&mut body)
                    .map_err(|error| {
                        sspi::Error::new(
                            sspi::ErrorKind::InternalError,
                            format!("cannot read the response: {error}"),
                        )
                    })?;
                body
            }
            other => {
                return Err(sspi::Error::new(
                    sspi::ErrorKind::InternalError,
                    format!("{other:?} transport is not supported"),
                ));
            }
        };
        Ok(response)
    }
}

#[derive(Debug)]
struct AcceptAnyCertificate;

impl tokio_rustls::rustls::client::danger::ServerCertVerifier for AcceptAnyCertificate {
    fn verify_server_cert(
        &self,
        _: &tokio_rustls::rustls::pki_types::CertificateDer<'_>,
        _: &[tokio_rustls::rustls::pki_types::CertificateDer<'_>],
        _: &tokio_rustls::rustls::pki_types::ServerName<'_>,
        _: &[u8],
        _: tokio_rustls::rustls::pki_types::UnixTime,
    ) -> Result<tokio_rustls::rustls::client::danger::ServerCertVerified, tokio_rustls::rustls::Error> {
        Ok(tokio_rustls::rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &tokio_rustls::rustls::pki_types::CertificateDer<'_>,
        _: &tokio_rustls::rustls::DigitallySignedStruct,
    ) -> Result<tokio_rustls::rustls::client::danger::HandshakeSignatureValid, tokio_rustls::rustls::Error>
    {
        Ok(tokio_rustls::rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _: &[u8],
        _: &tokio_rustls::rustls::pki_types::CertificateDer<'_>,
        _: &tokio_rustls::rustls::DigitallySignedStruct,
    ) -> Result<tokio_rustls::rustls::client::danger::HandshakeSignatureValid, tokio_rustls::rustls::Error>
    {
        Ok(tokio_rustls::rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<tokio_rustls::rustls::SignatureScheme> {
        use tokio_rustls::rustls::SignatureScheme;
        vec![
            SignatureScheme::RSA_PKCS1_SHA1,
            SignatureScheme::ECDSA_SHA1_Legacy,
            SignatureScheme::RSA_PKCS1_SHA256,
            SignatureScheme::ECDSA_NISTP256_SHA256,
            SignatureScheme::RSA_PKCS1_SHA384,
            SignatureScheme::ECDSA_NISTP384_SHA384,
            SignatureScheme::RSA_PKCS1_SHA512,
            SignatureScheme::ECDSA_NISTP521_SHA512,
            SignatureScheme::RSA_PSS_SHA256,
            SignatureScheme::RSA_PSS_SHA384,
            SignatureScheme::RSA_PSS_SHA512,
            SignatureScheme::ED25519,
            SignatureScheme::ED448,
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame_of(width: u16, height: u16, pixel: [u8; 4]) -> Mutex<Frame> {
        let mut pixels = Vec::with_capacity(usize::from(width) * usize::from(height) * 4);
        for _ in 0..usize::from(width) * usize::from(height) {
            pixels.extend_from_slice(&pixel);
        }
        Mutex::new(Frame {
            width,
            height,
            pixels,
            seq: 1,
        })
    }

    fn stage() -> ActiveStage {
        ActiveStageBuilder {
            static_channels: Default::default(),
            user_channel_id: 0,
            io_channel_id: 0,
            message_channel_id: None,
            share_id: 0,
            compression_type: None,
            enable_server_pointer: false,
            pointer_software_rendering: false,
        }
        .build()
    }

    /// The tab's GFX checkbox is the only switch for EGFX negotiation: an
    /// opt-out must still speak plain bitmaps, and an opt-in must offer the
    /// graphics channel so the server can pick a GFX codec (RFX / ClearCodec).
    #[test]
    fn gfx_option_drives_egfx_negotiation() {
        let base = Config {
            host: "host".into(),
            port: 3389,
            share: None,
            clipboard: None,
            user: "user".into(),
            domain: String::new(),
            password: "password".into(),
            width: 800,
            height: 600,
            gfx: false,
            avc444: false,
            force_no_udp: false,
        };
        assert!(!connector_config(&base).support_dyn_vc_gfx_protocol);
        assert!(
            connector_config(&Config { gfx: true, ..base }).support_dyn_vc_gfx_protocol
        );
    }

    /// Without the multitransport GCC block a willing server never sends its
    /// Initiate Multitransport Request, and the session stays on the TCP-only
    /// path. Reliable UDP plus Soft-Sync is what a Windows server needs to see.
    #[test]
    fn multitransport_flags_advertise_reliable_udp_and_soft_sync() {
        let base = Config {
            host: "host".into(),
            port: 3389,
            share: None,
            clipboard: None,
            user: "user".into(),
            domain: String::new(),
            password: "password".into(),
            width: 800,
            height: 600,
            gfx: false,
            avc444: false,
            force_no_udp: false,
        };
        let flags = connector_config(&base).multitransport_flags;
        assert!(flags.is_some_and(|flags| {
            flags.contains(MultiTransportFlags::TRANSPORT_TYPE_UDP_FECR)
                && flags.contains(MultiTransportFlags::SOFT_SYNC_TCP_TO_UDP)
        }));
        // FECR only: the lossy variant has no implementation in the RDP-UDP
        // crates, so advertising it would invite requests we must decline.
        assert!(!flags.is_some_and(|flags| {
            flags.contains(MultiTransportFlags::TRANSPORT_TYPE_UDP_FECL)
        }));
    }

    /// Only a reliable-UDP request is taken up, and only when the sideband is
    /// not switched off. The lossy variant has no implementation, so it is
    /// declined even when the switch is on.
    #[test]
    fn udp_sideband_only_takes_up_reliable_requests() {
        use ironrdp_pdu::rdp::headers::{BasicSecurityHeader, BasicSecurityHeaderFlags};
        use ironrdp_pdu::rdp::multitransport::{MultitransportRequestPdu, RequestedProtocol};

        fn request(protocol: RequestedProtocol) -> MultitransportRequestPdu {
            MultitransportRequestPdu {
                security_header: BasicSecurityHeader {
                    flags: BasicSecurityHeaderFlags::TRANSPORT_REQ,
                },
                request_id: 1,
                requested_protocol: protocol,
                security_cookie: [0xAB; 16],
            }
        }

        let reliable = request(RequestedProtocol::UdpFecR);
        let lossy = request(RequestedProtocol::UdpFecL);

        assert!(udp::accept_reliable_udp(&reliable, true));
        assert!(!udp::accept_reliable_udp(&reliable, false), "the kill-switch must refuse reliable UDP");
        assert!(!udp::accept_reliable_udp(&lossy, true), "lossy UDP has no implementation");
        assert!(!udp::accept_reliable_udp(&lossy, false));
    }

    /// The default H.264 advertisement must match mstsc: AVC420 through `V8_1`
    /// only. A Windows server whose AVC444 policy is disabled ignores the
    /// version 10 sets rather than downgrading to 420, so advertising them by
    /// default is what leaves a session on RFX.
    #[test]
    fn default_capabilities_advertise_avc420_only() {
        use ironrdp_egfx::client::GraphicsPipelineHandler as _;
        use ironrdp_egfx::pdu::CapabilitySet;

        let caps = GfxHandler::new(false).capabilities();
        assert!(
            matches!(caps.first(), Some(CapabilitySet::V8_1 { .. })),
            "AVC420 must lead the advertisement"
        );
        let is_v10 = |cap: &CapabilitySet| {
            matches!(
                cap,
                CapabilitySet::V10 { .. }
                    | CapabilitySet::V10_1
                    | CapabilitySet::V10_2 { .. }
                    | CapabilitySet::V10_3 { .. }
                    | CapabilitySet::V10_4 { .. }
                    | CapabilitySet::V10_5 { .. }
                    | CapabilitySet::V10_6 { .. }
                    | CapabilitySet::V10_7 { .. }
                    | CapabilitySet::V10_6Err { .. }
            )
        };
        assert!(
            !caps.iter().any(is_v10),
            "no AVC444 set may be advertised by default"
        );
        assert!(
            caps.iter().any(|cap| matches!(cap, CapabilitySet::V8 { .. })),
            "a server without GFX codecs still needs the V8 fallback"
        );
    }

    /// Opting in must bring back the version 10 sets (AVC444) while keeping
    /// AVC420 and V8 reachable for servers that only do the older codecs.
    #[test]
    fn avc444_capabilities_lead_with_v10_and_keep_fallbacks() {
        use ironrdp_egfx::client::GraphicsPipelineHandler as _;
        use ironrdp_egfx::pdu::{CapabilitiesV81Flags, CapabilitySet};

        let caps = GfxHandler::new(true).capabilities();
        assert!(matches!(caps.first(), Some(CapabilitySet::V10_7 { .. })));
        assert!(
            caps.iter().any(|cap| matches!(
                cap,
                CapabilitySet::V8_1 { flags } if flags.contains(CapabilitiesV81Flags::AVC420_ENABLED)
            )),
            "AVC420 stays advertised as a fallback"
        );
        assert!(caps.iter().any(|cap| matches!(cap, CapabilitySet::V8 { .. })));
    }

    /// A GFX ResetGraphics resizes the image without a connection sequence.
    /// The shared frame has to follow, or every later damage region would be
    /// dropped for a size mismatch and the visible desktop would freeze.
    #[test]
    fn a_resized_image_brings_the_frame_along() {
        let frame = frame_of(4, 2, [0x11, 0x22, 0x33, 0xff]);
        let mut image = DecodedImage::new(
            ironrdp_graphics::image_processing::PixelFormat::RgbA32,
            8,
            3,
        );
        let (painted, resized) = copy_damage(&mut stage(), &mut image, &frame);
        assert_eq!(resized, Some((8, 3)));
        assert!(!painted, "there was no damage, only a geometry change");
        let frame = frame.lock().unwrap();
        assert_eq!((frame.width, frame.height), (8, 3));
        assert_eq!(frame.pixels.len(), 8 * 3 * 4);
    }

    /// A switched resolution must carry the picture across, not clear it: the
    /// server only repaints what it believes changed, so a blank buffer shows
    /// up as black bars around — or inside — the desktop.
    #[test]
    fn a_resize_carries_the_picture_instead_of_blanking_it() {
        let frame = frame_of(4, 2, [0x1d, 0x3a, 0x6b, 0xff]);
        let mut image = DecodedImage::new(
            ironrdp_graphics::image_processing::PixelFormat::RgbA32,
            4,
            2,
        );
        resize_image(&mut image, &frame, 9, 5);

        let frame = frame.lock().unwrap();
        assert_eq!((frame.width, frame.height), (9, 5));
        assert_eq!(frame.pixels.len(), 9 * 5 * 4);
        assert_eq!((image.width(), image.height()), (9, 5));
        assert!(
            frame.pixels.chunks_exact(4).all(|p| p == [0x1d, 0x3a, 0x6b, 0xff]),
            "the new frame was cleared to black instead of being stretched"
        );
    }

    /// The graphics pipeline answers a resolution request by resetting itself,
    /// which resizes the decoded image in place *and clears it* — there is no
    /// Deactivate All to hang the switch on, and no picture in the new image
    /// until the far side sends one. The shared frame has to follow the geometry
    /// (otherwise every later update is refused as out of bounds and the
    /// pointer aims at a desktop that is gone, #647), but it must not take the
    /// cleared pixels with it: that is the black screen seen while dragging a
    /// window edge.
    #[test]
    fn a_switched_graphics_pipeline_keeps_the_picture_instead_of_blacking_out() {
        let frame = frame_of(4, 2, [0x1d, 0x3a, 0x6b, 0xff]);
        // What `reset_preserving_pointer` leaves behind: the new size, no pixels.
        let image = DecodedImage::new(
            ironrdp_graphics::image_processing::PixelFormat::RgbA32,
            3,
            2,
        );
        let (width, height) = (image.width(), image.height());
        resize_frame(&frame, width, height);

        let frame = frame.lock().unwrap();
        assert_eq!((frame.width, frame.height), (3, 2));
        assert_eq!(frame.pixels.len(), 3 * 2 * 4);
        assert_ne!(frame.seq, 1, "the switch left the picture unpublishable");
        assert!(
            frame
                .pixels
                .chunks_exact(4)
                .all(|p| p == [0x1d, 0x3a, 0x6b, 0xff]),
            "the desktop went black while the far side repainted it"
        );
    }

    /// Both directions, and a shrink as well as a grow: the tab stretches the
    /// frame to whatever the pane is, so any size the server reports has to be
    /// usable the moment it is announced.
    #[test]
    fn a_resize_keeps_the_picture_when_the_desktop_gets_smaller() {
        let frame = frame_of(40, 30, [0x2b, 0x8c, 0x3e, 0xff]);
        let mut image = DecodedImage::new(
            ironrdp_graphics::image_processing::PixelFormat::RgbA32,
            40,
            30,
        );
        resize_image(&mut image, &frame, 7, 3);

        let frame = frame.lock().unwrap();
        assert_eq!((frame.width, frame.height), (7, 3));
        assert!(frame
            .pixels
            .chunks_exact(4)
            .all(|p| p == [0x2b, 0x8c, 0x3e, 0xff]));
    }

    /// The session widens the first update after a `ResetGraphics` to the whole
    /// image, but only part of that image holds pixels: the rest is the clears
    /// the reset left. Copying the region as a whole paints that nothing over
    /// the stretched picture — the black desktop that stayed black, because a
    /// server that then sends only what changed never covers the rest.
    #[test]
    fn a_repaint_covering_part_of_the_desktop_leaves_the_rest_alone() {
        let frame = frame_of(4, 2, [0x1d, 0x3a, 0x6b, 0xff]);
        // A cleared image — four zero bytes a pixel — whose top row, and one
        // pixel of the second, the far side has painted.
        let painted = [0xaa, 0xbb, 0xcc, 0xff];
        let mut source = vec![0u8; 4 * 2 * 4];
        for x in 0..4 {
            source[x * 4..x * 4 + 4].copy_from_slice(&painted);
        }
        source[4 * 4..4 * 4 + 4].copy_from_slice(&painted);
        let whole = InclusiveRectangle {
            left: 0,
            top: 0,
            right: 3,
            bottom: 1,
        };

        {
            let mut frame = frame.lock().unwrap();
            copy_painted(&source, 16, 4, &whole, &mut frame.pixels);
        }

        let frame = frame.lock().unwrap();
        let mut rows = frame.pixels.chunks_exact(16);
        let top = rows.next().expect("two rows");
        assert!(
            top.chunks_exact(4).all(|pixel| pixel == painted),
            "the repainted row never reached the frame"
        );
        let bottom = rows.next().expect("two rows");
        let mut bottom = bottom.chunks_exact(4);
        assert_eq!(bottom.next(), Some(&painted[..]), "the painted pixel was dropped");
        assert!(
            bottom.all(|pixel| pixel == [0x1d, 0x3a, 0x6b, 0xff]),
            "the cleared pixels blacked out the desktop the stretch had there"
        );
    }

    /// Nothing on screen yet (a resize before the first paint): there is no
    /// picture to carry, and the buffer still has to match the new geometry —
    /// otherwise `copy_damage` refuses every update that follows.
    #[test]
    fn a_resize_before_the_first_frame_still_fits_the_new_geometry() {
        let frame = Mutex::new(Frame::default());
        let mut image = DecodedImage::new(
            ironrdp_graphics::image_processing::PixelFormat::RgbA32,
            1,
            1,
        );
        resize_image(&mut image, &frame, 6, 4);

        let frame = frame.lock().unwrap();
        assert_eq!((frame.width, frame.height), (6, 4));
        assert_eq!(frame.pixels.len(), 6 * 4 * 4);
    }

    /// The session loop can stop for two very different reasons, and only one
    /// of them has a window left to tell. A server that closes the desktop must
    /// reach the tab — that is what stops the card from sitting on "running"
    /// over a connection that is gone — while a tab that closed its own session
    /// must stay silent, or a reconnect would be undone by the old worker's
    /// last words.
    #[test]
    fn a_server_close_is_reported_and_a_closed_tab_is_not() {
        use std::cell::RefCell;

        let seen = RefCell::new(Vec::new());
        let record = |event: Event| {
            seen.borrow_mut().push(match event {
                Event::Exited => "exited",
                Event::Failed(_) => "failed",
                _ => "other",
            });
        };

        report_end(Ok(End::ServerClosed), "10.0.0.2", &record);
        assert_eq!(seen.borrow().as_slice(), ["exited"]);

        seen.borrow_mut().clear();
        report_end(Ok(End::TabGone), "10.0.0.2", &record);
        assert!(
            seen.borrow().is_empty(),
            "a closed tab has nobody left to tell, got {:?}",
            seen.borrow()
        );

        report_end(Err("the connection was lost".to_string()), "10.0.0.2", &record);
        assert_eq!(seen.borrow().as_slice(), ["failed"]);
    }

    /// A repaint is a run of PDUs. Publishing in the middle of one put a
    /// half-painted desktop on screen — new content above, the old below — so
    /// only the tail is known to be whole.
    #[test]
    fn a_push_waits_for_the_end_of_the_burst() {
        use std::cell::Cell;
        use std::time::Instant;

        let pushes = Cell::new(0u32);
        let on_event = |_: Event| pushes.set(pushes.get() + 1);
        let meter = Meter::default();
        let mut pending = Some(Instant::now());
        let mut last_push = Instant::now() - FRAME_MIN_GAP;

        publish_if_due(&on_event, &mut pending, &mut last_push, &meter, false);
        assert_eq!(pushes.get(), 0, "a mid-burst update was painted");
        assert!(pending.is_some(), "the pending change was dropped");

        publish_if_due(&on_event, &mut pending, &mut last_push, &meter, true);
        assert_eq!(pushes.get(), 1, "the tail was not published");
        assert!(pending.is_none(), "the published change is still pending");
        assert_eq!(meter.frames(), 1, "the frame meter missed the push");
    }

    /// A stream that never pauses — video, a spinner — must not hold the picture
    /// forever. Once the oldest change is old enough it goes out without a tail.
    #[test]
    fn a_stream_that_never_pauses_still_makes_progress() {
        use std::cell::Cell;
        use std::time::{Duration, Instant};

        let pushes = Cell::new(0u32);
        let on_event = |_: Event| pushes.set(pushes.get() + 1);
        let meter = Meter::default();
        let mut pending = Some(Instant::now() - FRAME_MAX_HOLD - Duration::from_millis(1));
        let mut last_push = Instant::now() - FRAME_MIN_GAP;

        publish_if_due(&on_event, &mut pending, &mut last_push, &meter, false);
        assert_eq!(pushes.get(), 1, "an endless stream stalled the picture");
        assert!(pending.is_none());
    }

    /// Every pointer message the far side can send has to reach the tab, or the
    /// desktop ends up with no pointer at all — which is what a Windows server
    /// leaves behind, because it asks for the default pointer instead of
    /// sending a bitmap for the standard arrow (#625).
    #[test]
    fn a_pointer_message_travels_to_the_tab() {
        assert!(matches!(
            pointer_change(&ActiveStageOutput::PointerDefault),
            Some(Pointer::System)
        ));
        assert!(matches!(
            pointer_change(&ActiveStageOutput::PointerHidden),
            Some(Pointer::Hidden)
        ));

        // A bitmap keeps its hotspot and its pixels: the tab anchors the arrow
        // by the tip, and draws exactly what the far side sent.
        let bitmap = ironrdp_graphics::pointer::DecodedPointer {
            width: 2,
            height: 1,
            hotspot_x: 1,
            hotspot_y: 0,
            bitmap_data: vec![0x10, 0x20, 0x30, 0xff, 0x40, 0x50, 0x60, 0xff],
        };
        match pointer_change(&ActiveStageOutput::PointerBitmap(std::sync::Arc::new(bitmap))) {
            Some(Pointer::Bitmap(pointer)) => {
                assert_eq!((pointer.width, pointer.height), (2, 1));
                assert_eq!((pointer.hotspot_x, pointer.hotspot_y), (1, 0));
                assert_eq!(pointer.pixels.len(), 8);
            }
            _ => panic!("a pointer bitmap was dropped"),
        }

        // Everything else is a picture update, not a statement about the
        // pointer: it must not repaint the cursor on every frame.
        assert!(pointer_change(&ActiveStageOutput::ResponseFrame(Vec::new())).is_none());
    }

    fn move_to(x: u16, y: u16) -> Input {
        Input::Pointer {
            x,
            y,
            buttons: PointerFlags::MOVE,
        }
    }

    fn press_at(x: u16, y: u16) -> Input {
        Input::Pointer {
            x,
            y,
            buttons: PointerFlags::DOWN | PointerFlags::LEFT_BUTTON,
        }
    }

    /// The wire gets one move per interval, and the one it gets is the last
    /// position the mouse had: everything ahead of it in the batch was already
    /// stale when it queued.
    #[test]
    fn a_paced_turn_keeps_only_the_newest_move() {
        let mut batch = vec![move_to(10, 10), move_to(20, 20), move_to(30, 30)];
        let held = pace_moves(&mut batch, false);

        assert!(batch.is_empty(), "stale moves were left in the batch");
        assert!(matches!(
            held,
            Some(Input::Pointer { x: 30, y: 30, buttons }) if buttons == PointerFlags::MOVE
        ));
    }

    /// A click must never wait for the next slot, and it must not be left
    /// behind by the sampler either: a batch with a button in it goes now.
    #[test]
    fn a_click_is_never_held_back_by_the_pacer() {
        let mut batch = vec![move_to(10, 10), press_at(20, 20)];
        assert!(pace_moves(&mut batch, false).is_none());
        assert_eq!(batch.len(), 2, "the pacer ate a batch that carried a click");

        let mut wheel = vec![Input::Wheel { x: 1, y: 2, units: 1, up: true, horizontal: false }];
        assert!(pace_moves(&mut wheel, false).is_none());
        assert_eq!(wheel.len(), 1);
    }

    /// Once the interval is over the move goes out, so the pointer still ends
    /// up where the user left it.
    #[test]
    fn a_move_goes_out_once_the_interval_is_over() {
        let mut batch = vec![move_to(30, 30)];
        assert!(pace_moves(&mut batch, true).is_none());
        assert_eq!(batch.len(), 1);
    }

    fn config_for(user: &str) -> Config {
        Config {
            host: "10.0.0.2".to_owned(),
            port: 3389,
            // No drive is announced in these tests: they never reach a server.
            share: None,
            clipboard: None,
            user: user.to_owned(),
            domain: String::new(),
            password: String::new(),
            width: 1280,
            height: 720,
            gfx: false,
            avc444: false,
            force_no_udp: false,
        }
    }

    /// `[CredSSP] CredSSP` is what a failed logon used to say on the card: the
    /// stage named twice and the reason — a refused password, a certificate the
    /// server will not accept — left in the source chain, where `{error}` never
    /// reaches. A user cannot act on that, so the cause has to travel with it.
    #[test]
    fn a_failed_logon_carries_its_cause_into_the_card() {
        let error = ironrdp_connector::ConnectorError::new("test", ConnectorErrorKind::General);
        let message = logon_failure(&error, &config_for("alice"));

        assert!(
            message.contains("general error"),
            "the card lost the cause and named the stage instead: {message}"
        );
    }

    /// A logon that failed before CredSSP has nothing to do with an empty user
    /// name — a missing host, a refused certificate — and must not be blamed on
    /// the session settings.
    #[test]
    fn an_empty_user_name_is_only_blamed_when_credssp_is_what_failed() {
        let error = ironrdp_connector::ConnectorError::new("test", ConnectorErrorKind::General);
        let message = logon_failure(&error, &config_for(""));

        assert!(
            message.contains("general error"),
            "a failure that never reached the logon was reported as a missing user name: {message}"
        );
    }
}
