//! Answers to the network auto-detect probes ([\[MS-RDPBCGR\] 2.2.14]).
//!
//! The server measures RTT and bandwidth with those probes and paces its
//! delivery around the results. Nobody in the IronRDP stack answers them:
//! over TCP the stage surfaces the request to the application as an output,
//! and over the reliable-UDP sideband the probes ride RDPEMT sub-headers that
//! the tunnel passes through as opaque bytes, expecting the application to
//! reply. A probe nobody answers leaves the server's estimate of this
//! transport stuck at a pessimistic default, which is exactly how a whole
//! desktop ends up trickling across the sideband instead of streaming.
//!
//! Each transport keeps its own responder, because a bandwidth window counts
//! only the data received on the transport it was opened on.

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use ironrdp_core::{decode, encode_vec};
use ironrdp_pdu::rdp::autodetect::{
    AutoDetectRequest, AutoDetectResponse, BW_RESULTS_CONTINUOUS, BW_START_RELIABLE_UDP,
    BW_STOP_RELIABLE_UDP, TYPE_ID_AUTODETECT_REQUEST,
};
use ironrdp_rdpemt::TunnelSubHeader;

use tracing::{debug, trace};

/// The `timeDelta` a bandwidth result reports when no timed window exists,
/// and the floor for one that does: the server divides `byteCount * 8` by it
/// ([\[MS-RDPBCGR\] 3.3.5.14]), so a zero window would read as infinite
/// bandwidth.
///
/// [\[MS-RDPBCGR\] 3.3.5.14]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/b716fd9a-5a0b-4970-b5d0-f1be451408b7
const UNMEASURABLE_INTERVAL_MS: u32 = 1;

/// How often the aggregated probe telemetry is flushed to the log.
const PROBE_LOG_WINDOW_MS: u128 = 3000;

/// Aggregated auto-detect telemetry, flushed every [`PROBE_LOG_WINDOW_MS`].
///
/// A busy tunnel answers dozens of probes per second; a line per probe would
/// bury the session's own logs. The counts and the most recent bandwidth
/// sample carry the same diagnostic value in one line every three seconds.
#[derive(Debug)]
struct ProbeTelemetry {
    answered: u64,
    unanswered: u64,
    stray_stops: u64,
    last_time_delta_ms: u32,
    last_byte_count: u32,
    last_unanswered: Option<String>,
    window_started_ms: u128,
}

static PROBE_TELEMETRY: Mutex<ProbeTelemetry> = Mutex::new(ProbeTelemetry {
    answered: 0,
    unanswered: 0,
    stray_stops: 0,
    last_time_delta_ms: 0,
    last_byte_count: 0,
    last_unanswered: None,
    window_started_ms: 0,
});

fn epoch_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis())
        .unwrap_or(0)
}

/// Folds one probe into the telemetry and flushes a summary when the window is up.
fn note_probe(response: Option<&AutoDetectResponse>, request: &AutoDetectRequest) {
    let now = epoch_ms();
    let Ok(mut telemetry) = PROBE_TELEMETRY.lock() else {
        return;
    };
    match response {
        Some(AutoDetectResponse::BandwidthMeasureResults {
            time_delta_ms,
            byte_count,
            ..
        }) => {
            telemetry.answered += 1;
            telemetry.last_time_delta_ms = *time_delta_ms;
            telemetry.last_byte_count = *byte_count;
        }
        Some(_) => telemetry.answered += 1,
        None => {
            telemetry.unanswered += 1;
            telemetry.last_unanswered = Some(format!("{request:?}"));
        }
    }
    flush_locked(now, &mut telemetry);
}

/// Flushes the summary once the window is up and anything is pending.
///
/// The window check lives here so both callers behave the same: `note_probe`
/// only runs when a probe arrives, while a stalled server stops probing and
/// the session loop calls [`flush_probe_summary_if_due`] on idle — without the
/// gate here, that loop call would flush every pending probe into its own line.
/// A window with nothing pending stays open, so a probe arriving after a long
/// silence flushes right away.
fn flush_locked(now: u128, telemetry: &mut ProbeTelemetry) {
    if now.saturating_sub(telemetry.window_started_ms) < PROBE_LOG_WINDOW_MS {
        return;
    }
    let pending = telemetry.answered > 0
        || telemetry.unanswered > 0
        || telemetry.stray_stops > 0
        || telemetry.last_unanswered.is_some();
    if !pending {
        return;
    }
    telemetry.window_started_ms = now;
    let answered = std::mem::take(&mut telemetry.answered);
    let unanswered = std::mem::take(&mut telemetry.unanswered);
    let stray_stops = std::mem::take(&mut telemetry.stray_stops);
    let last_unanswered = telemetry.last_unanswered.take();
    debug!(
        answered,
        unanswered,
        stray_stops,
        last_time_delta_ms = telemetry.last_time_delta_ms,
        last_byte_count = telemetry.last_byte_count,
        last_unanswered = last_unanswered.as_deref().unwrap_or(""),
        "rdp-udp: auto-detect probe summary"
    );
}

/// Flushes the aggregated probe telemetry from the session loop when the window
/// is up, even though no new probe arrived to trigger it.
pub(crate) fn flush_probe_summary_if_due() {
    let now = epoch_ms();
    if let Ok(mut telemetry) = PROBE_TELEMETRY.lock() {
        flush_locked(now, &mut telemetry);
    }
}

/// Counts a stop that arrived without a matching open window.
fn note_stray_stop() {
    if let Ok(mut telemetry) = PROBE_TELEMETRY.lock() {
        telemetry.stray_stops += 1;
    }
}

/// Answers RTT probes and continuous reliable-UDP bandwidth measurements on
/// one transport.
///
/// Connect-time measurements belong to the connection sequence, and lossy-
/// transport measurements are not sent on a tunnel that is never opened, so
/// neither is answered here.
#[derive(Debug, Default)]
pub(crate) struct AutoDetectResponder {
    bandwidth: Option<BandwidthMeasurement>,
}

#[derive(Debug)]
struct BandwidthMeasurement {
    started_at: std::time::Instant,
    bytes: u32,
}

impl AutoDetectResponder {
    /// Counts received bytes while a bandwidth window is open.
    pub(crate) fn record_bytes(&mut self, bytes: usize) {
        if let Some(measurement) = self.bandwidth.as_mut() {
            measurement.bytes = measurement
                .bytes
                .saturating_add(u32::try_from(bytes).unwrap_or(u32::MAX));
        }
    }

    /// Returns the response `request` calls for, if any.
    ///
    /// Without an arrival time for both the start and the stop, a Bandwidth
    /// Measure Stop is answered with `timeDelta = 1` and `byteCount = 0`.
    pub(crate) fn respond(
        &mut self,
        request: AutoDetectRequest,
        received_at: Option<std::time::Instant>,
    ) -> Option<AutoDetectResponse> {
        match request {
            AutoDetectRequest::RttRequest { sequence_number, .. } => {
                Some(AutoDetectResponse::RttResponse { sequence_number })
            }
            AutoDetectRequest::BandwidthMeasureStart {
                request_type: BW_START_RELIABLE_UDP,
                ..
            } => {
                self.bandwidth = received_at.map(|started_at| BandwidthMeasurement { started_at, bytes: 0 });
                None
            }
            AutoDetectRequest::BandwidthMeasureStop {
                sequence_number,
                request_type: BW_STOP_RELIABLE_UDP,
                ..
            } => {
                let (time_delta_ms, byte_count) = match (self.bandwidth.take(), received_at) {
                    (Some(measurement), Some(stopped_at)) => (
                        u32::try_from(stopped_at.duration_since(measurement.started_at).as_millis())
                            .unwrap_or(u32::MAX)
                            .max(UNMEASURABLE_INTERVAL_MS),
                        measurement.bytes,
                    ),
                    (Some(measurement), None) => {
                        trace!(
                            dropped_bytes = measurement.bytes,
                            "bandwidth measure stop arrived with no arrival time although its \
                             window was open; dropping the accumulated count"
                        );
                        note_stray_stop();
                        (UNMEASURABLE_INTERVAL_MS, 0)
                    }
                    (None, _) => {
                        trace!("bandwidth measure stop arrived with no open window; reporting no measurement");
                        note_stray_stop();
                        (UNMEASURABLE_INTERVAL_MS, 0)
                    }
                };
                Some(AutoDetectResponse::BandwidthMeasureResults {
                    sequence_number,
                    response_type: BW_RESULTS_CONTINUOUS,
                    time_delta_ms,
                    byte_count,
                })
            }
            // Connect-time and lossy-transport measurements, and Network
            // Characteristics Results, need no answer. The aggregated summary
            // reports them instead of a line per probe.
            _ => None,
        }
    }
}

/// Decode one RDPEMT sub-header and build the bytes that answer it, ready to
/// ride back as an `AutoDetectResponse` sub-header.
///
/// The sub-header's own `SubHeaderLength`/`SubHeaderType` bytes double as the
/// auto-detect structure's `headerLength`/`headerTypeId` ([\[MS-RDPEMT\]
/// 2.2.1.1.1]), so `SubHeaderData` starts at `sequenceNumber`: the two-byte
/// header has to be put back before decoding and taken off before replying.
/// RTT probes use the main channel, not the tunnel, and are ignored here.
///
/// [\[MS-RDPEMT\] 2.2.1.1.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpemt/e28c9590-4f8e-4a39-84f6-a2b2a15f45c4
pub(crate) fn sub_header_reply(
    responder: &mut AutoDetectResponder,
    sub_header: &TunnelSubHeader,
) -> Option<Vec<u8>> {
    static LOGGED_SUB_HEADERS: AtomicU8 = AtomicU8::new(0);
    let header_length = u8::try_from(sub_header.wire_size()).ok()?;
    if LOGGED_SUB_HEADERS
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |seen| (seen < 4).then_some(seen + 1))
        .is_ok()
    {
        debug!(
            header_length,
            data = format!("{:02x?}", sub_header.data),
            "rdp-udp: auto-detect sub-header wire bytes"
        );
    }

    let mut request_bytes = Vec::with_capacity(sub_header.data.len() + 2);
    request_bytes.push(header_length);
    request_bytes.push(TYPE_ID_AUTODETECT_REQUEST);
    request_bytes.extend_from_slice(&sub_header.data);

    let request = match decode::<AutoDetectRequest>(&request_bytes) {
        Ok(request) => request,
        Err(error) => {
            debug!(?error, "rdp-udp: auto-detect sub-header is not a decodable request; ignoring it");
            return None;
        }
    };
    if matches!(request, AutoDetectRequest::RttRequest { .. }) {
        debug!("rdp-udp: ignoring RTT probe on the tunnel sub-header");
        return None;
    }
    let response = responder.respond(request.clone(), Some(std::time::Instant::now()));
    note_probe(response.as_ref(), &request);
    let mut encoded = encode_vec(&response?).ok()?;
    let data = encoded.split_off(2);
    Some(data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ironrdp_pdu::rdp::autodetect::TYPE_ID_AUTODETECT_RESPONSE;
    use ironrdp_rdpemt::SubHeaderType;

    fn now() -> std::time::Instant {
        std::time::Instant::now()
    }

    #[test]
    fn rtt_probe_gets_an_immediate_response() {
        let mut responder = AutoDetectResponder::default();
        let response = responder
            .respond(AutoDetectRequest::rtt_continuous(7), Some(now()))
            .expect("an RTT probe is always answered");
        assert!(matches!(
            response,
            AutoDetectResponse::RttResponse { sequence_number: 7 }
        ));
    }

    #[test]
    fn a_bandwidth_window_reports_the_bytes_received_in_it() {
        let mut responder = AutoDetectResponder::default();
        assert!(
            responder
                .respond(AutoDetectRequest::bw_start_continuous(8), Some(now()))
                .is_none(),
            "the start of the window answers nothing, it only opens the count"
        );
        responder.record_bytes(4096);
        responder.record_bytes(4096);
        let response = responder
            .respond(AutoDetectRequest::bw_stop_continuous(8), Some(now()))
            .expect("a stop with an open window is answered");
        match response {
            AutoDetectResponse::BandwidthMeasureResults {
                sequence_number,
                byte_count,
                time_delta_ms,
                ..
            } => {
                assert_eq!(sequence_number, 8);
                assert_eq!(byte_count, 8192);
                assert!(time_delta_ms >= UNMEASURABLE_INTERVAL_MS);
            }
            other => panic!("expected bandwidth results, got {other:?}"),
        }
    }

    #[test]
    fn a_stop_without_an_open_window_reports_no_measurement() {
        let mut responder = AutoDetectResponder::default();
        let response = responder
            .respond(AutoDetectRequest::bw_stop_continuous(9), Some(now()))
            .expect("even a stranded stop gets a response, so the server moves on");
        assert!(matches!(
            response,
            AutoDetectResponse::BandwidthMeasureResults { byte_count: 0, .. }
        ));
    }

    #[test]
    fn connect_time_and_lossy_probes_are_not_answered() {
        let mut responder = AutoDetectResponder::default();
        // Connect-time belongs to the connection sequence on the other transport.
        assert!(responder.respond(AutoDetectRequest::bw_start_connect_time(1), Some(now())).is_none());
        // Lossy bandwidth uses a request type this sideband never carries.
        assert!(
            responder
                .respond(
                    AutoDetectRequest::BandwidthMeasureStop {
                        sequence_number: 2,
                        request_type: 0x0629,
                        payload: None,
                    },
                    Some(now())
                )
                .is_none()
        );
        // A Network Characteristics Result informs the client; it needs no answer.
        assert!(responder.respond(AutoDetectRequest::netchar_result(3, 1, 1, 1), Some(now())).is_none());
    }

    #[test]
    fn a_bandwidth_stop_round_trips_through_wire_bytes() {
        // SubHeaderData starts at sequenceNumber: the sub-header length/type
        // bytes stand in for the auto-detect structure's two-byte header.
        let request = AutoDetectRequest::bw_stop_continuous(5);
        let data = encode_vec(&request).expect("encode the request").split_off(2);
        let header = TunnelSubHeader {
            sub_header_type: SubHeaderType::AutoDetectRequest,
            data,
        };

        let mut responder = AutoDetectResponder::default();
        let reply = sub_header_reply(&mut responder, &header).expect("the stop is answered");

        let mut response_bytes = vec![0x0E, TYPE_ID_AUTODETECT_RESPONSE];
        response_bytes.extend_from_slice(&reply);
        let decoded =
            decode::<AutoDetectResponse>(&response_bytes).expect("the reply is a bare response");
        assert!(matches!(
            decoded,
            AutoDetectResponse::BandwidthMeasureResults {
                sequence_number: 5,
                response_type: BW_RESULTS_CONTINUOUS,
                ..
            }
        ));
    }

    #[test]
    fn a_bandwidth_answer_is_bare_sub_header_data() {
        let request = AutoDetectRequest::bw_stop_continuous(6);
        let data = encode_vec(&request).expect("encode the request").split_off(2);
        let header = TunnelSubHeader {
            sub_header_type: SubHeaderType::AutoDetectRequest,
            data,
        };

        let mut responder = AutoDetectResponder::default();
        let reply = sub_header_reply(&mut responder, &header).expect("the stop is answered");
        assert_eq!(reply.len(), 12);
        assert_eq!(&reply[0..2], &6u16.to_le_bytes());
        assert_eq!(&reply[2..4], &BW_RESULTS_CONTINUOUS.to_le_bytes());
        assert_eq!(&reply[4..8], &UNMEASURABLE_INTERVAL_MS.to_le_bytes());
        assert_eq!(&reply[8..12], &0u32.to_le_bytes());
    }

    #[test]
    fn an_rtt_probe_on_the_tunnel_is_ignored() {
        let request = AutoDetectRequest::rtt_continuous(7);
        let data = encode_vec(&request).expect("encode the request").split_off(2);
        let header = TunnelSubHeader {
            sub_header_type: SubHeaderType::AutoDetectRequest,
            data,
        };

        let mut responder = AutoDetectResponder::default();
        assert!(sub_header_reply(&mut responder, &header).is_none());
    }

    #[test]
    fn a_malformed_sub_header_is_ignored() {
        // Shorter than the sequenceNumber + requestType every request starts with.
        let header = TunnelSubHeader {
            sub_header_type: SubHeaderType::AutoDetectRequest,
            data: vec![0, 0, 0],
        };
        let mut responder = AutoDetectResponder::default();
        assert!(sub_header_reply(&mut responder, &header).is_none());
    }
}
