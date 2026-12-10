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

use ironrdp_core::{decode, encode_vec};
use ironrdp_pdu::rdp::autodetect::{
    AutoDetectRequest, AutoDetectResponse, BW_RESULTS_CONTINUOUS, BW_START_RELIABLE_UDP,
    BW_STOP_RELIABLE_UDP,
};
use ironrdp_rdpemt::TunnelSubHeader;

use tracing::debug;

/// The `timeDelta` a bandwidth result reports when no timed window exists,
/// and the floor for one that does: the server divides `byteCount * 8` by it
/// ([\[MS-RDPBCGR\] 3.3.5.14]), so a zero window would read as infinite
/// bandwidth.
///
/// [\[MS-RDPBCGR\] 3.3.5.14]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/b716fd9a-5a0b-4970-b5d0-f1be451408b7
const UNMEASURABLE_INTERVAL_MS: u32 = 1;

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
                        debug!(
                            dropped_bytes = measurement.bytes,
                            "bandwidth measure stop arrived with no arrival time although its \
                             window was open; dropping the accumulated count"
                        );
                        (UNMEASURABLE_INTERVAL_MS, 0)
                    }
                    (None, _) => {
                        debug!("bandwidth measure stop arrived with no open window; reporting no measurement");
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
            request => {
                // Connect-time and lossy-transport measurements, and Network
                // Characteristics Results, which need no answer.
                debug!(?request, "not answering auto-detect request");
                None
            }
        }
    }
}

/// Decode one RDPEMT sub-header and build the bytes that answer it, ready to
/// ride back as an `AutoDetectResponse` sub-header.
///
/// The sub-header's payload is the bare auto-detect structure: the same
/// fields that sit under the security header over TCP, without the header
/// itself, per [\[MS-RDPEMT\] 2.2.1.1.1].
///
/// [\[MS-RDPEMT\] 2.2.1.1.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpemt/e28c9590-4f8e-4a39-84f6-a2b2a15f45c4
pub(crate) fn sub_header_reply(
    responder: &mut AutoDetectResponder,
    sub_header: &TunnelSubHeader,
) -> Option<Vec<u8>> {
    let request = match decode::<AutoDetectRequest>(&sub_header.data) {
        Ok(request) => request,
        Err(error) => {
            debug!(?error, "rdp-udp: auto-detect sub-header is not a decodable request; ignoring it");
            return None;
        }
    };
    let response = responder.respond(request, Some(std::time::Instant::now()))?;
    let bytes = encode_vec(&response).ok()?;
    debug!("rdp-udp: auto-detect probe answered");
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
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
    fn a_sub_header_round_trips_through_wire_bytes() {
        // The sub-header carries the bare request, exactly the bytes the
        // server puts in the SubHeaderData field, not the TCP-wrapped PDU.
        let request = AutoDetectRequest::rtt_continuous(5);
        let data = encode_vec(&request).expect("encode the request");
        let header = TunnelSubHeader {
            sub_header_type: SubHeaderType::AutoDetectRequest,
            data,
        };

        let mut responder = AutoDetectResponder::default();
        let reply = sub_header_reply(&mut responder, &header).expect("the probe is answered");

        let decoded = decode::<AutoDetectResponse>(&reply).expect("the reply is a bare response");
        assert!(matches!(
            decoded,
            AutoDetectResponse::RttResponse { sequence_number: 5 }
        ));
    }

    #[test]
    fn a_malformed_sub_header_is_ignored() {
        // Shorter than the 4-byte header every request starts with.
        let header = TunnelSubHeader {
            sub_header_type: SubHeaderType::AutoDetectRequest,
            data: vec![0, 0, 0],
        };
        let mut responder = AutoDetectResponder::default();
        assert!(sub_header_reply(&mut responder, &header).is_none());
    }
}
