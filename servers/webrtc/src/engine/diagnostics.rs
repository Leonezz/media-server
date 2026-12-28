//! Typed, sampled facts for the session driver. These never compete with media events.
use yams_diagnostics::DiagnosticReport;

#[derive(Debug)]
pub(crate) enum PeerDiagnostic {
    SctpTimeout {
        report: DiagnosticReport,
        count: u64,
    },
    SctpReceive {
        report: DiagnosticReport,
        count: u64,
    },
    Reorder {
        report: DiagnosticReport,
        local_ssrc: u32,
        sequence: u16,
        count: u64,
    },
    AudioRed {
        report: DiagnosticReport,
        count: u64,
    },
    VideoFecSend {
        report: DiagnosticReport,
        count: u64,
    },
    VideoFecGenerate {
        report: DiagnosticReport,
        count: u64,
    },
    Depacketize {
        report: DiagnosticReport,
        ssrc: u32,
        pt: u8,
        trigger_sequence: u16,
        trigger_timestamp: u32,
        video_layer: Option<usize>,
        count: u64,
    },
    DtmfSsrc {
        ssrc: u32,
        expected_ssrc: u32,
        count: u64,
    },
    AudioSamples(yams_diagnostics::DiagnosticSamples),
    MediaTimeRange {
        ssrc: u32,
        count: u64,
    },
    AudioInput {
        ssrc: u32,
        report: DiagnosticReport,
        count: u64,
    },
    FlexFec {
        report: DiagnosticReport,
        ssrc: u32,
        pt: u8,
        sequence: u16,
        count: u64,
    },
    UnknownMediaSsrc {
        protected_ssrc: u32,
        pt: u8,
        sequence: u16,
        count: u64,
    },
    RejectedFlexFec {
        report: DiagnosticReport,
        ssrc: u32,
        protected_ssrc: u32,
        pt: u8,
        sequence: u16,
        count: u64,
    },
    VideoRed {
        report: DiagnosticReport,
        ssrc: u32,
        pt: u8,
        sequence: u16,
        count: u64,
    },
    Ulpfec {
        report: DiagnosticReport,
        ssrc: u32,
        pt: u8,
        sequence: u16,
        count: u64,
    },
    AudioRedPacket {
        report: DiagnosticReport,
        ssrc: u32,
        pt: u8,
        sequence: u16,
        count: u64,
    },
    Configuration {
        report: DiagnosticReport,
        video_layer: usize,
        rtp_timestamp: u32,
        count: u64,
    },
}

// Keep the first samples if an embedding delays polling the driver. A full
// diagnostic queue cannot stall media delivery or grow with the packet count.
const MAX_SAMPLES: usize = 32;

#[derive(Default)]
pub(crate) struct PeerDiagnostics {
    pending: Vec<PeerDiagnostic>,
    omitted: u64,
}

impl PeerDiagnostics {
    pub(super) fn push(&mut self, sample: PeerDiagnostic) {
        if self.pending.len() < MAX_SAMPLES {
            self.pending.push(sample);
        } else {
            self.omitted = self.omitted.saturating_add(1);
        }
    }

    pub(crate) fn drain(&mut self) -> (u64, impl Iterator<Item = PeerDiagnostic> + '_) {
        (std::mem::take(&mut self.omitted), self.pending.drain(..))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sampling_is_bounded_and_reports_lost_samples_once() {
        let mut queue = PeerDiagnostics::default();
        for count in 1..=MAX_SAMPLES as u64 + 3 {
            queue.push(PeerDiagnostic::DtmfSsrc {
                ssrc: 1,
                expected_ssrc: 2,
                count,
            });
        }
        let (lost, mut samples) = queue.drain();
        assert_eq!(lost, 3);
        assert!(matches!(
            samples.next(),
            Some(PeerDiagnostic::DtmfSsrc { count: 1, .. })
        ));
        assert_eq!(samples.count(), MAX_SAMPLES - 1);
        let (lost, samples) = queue.drain();
        assert_eq!(lost, 0);
        assert_eq!(samples.count(), 0);
    }
}
