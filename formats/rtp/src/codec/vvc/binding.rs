//! Single-layer VVC binding. Packetization and reception follow the
//! negotiated decoding-order policy. RTP repair stays upstream.

use std::{fmt, sync::Arc};

use bytes::BytesMut;
use codec_common::video::VideoConfig;
use codec_vvc::{
    VvcAccessUnit, VvcAccessUnitAssembler, VvcConfig, VvcNalUnit, VvcNaluType, VvcSuffixHistory,
};
use utils::random::{random_u16, random_u32};
use wire_codec::{ByteWriter, WireEncode};

use super::{
    VvcDepacketizer, VvcInterleaving, VvcPacketizer, VvcSendMode,
    interleaving::{Interleaved, Reception},
    packet::{DONL_BYTES, FU_OVERHEAD},
    parameters::{parameter_sets, prefix_sets},
};
use crate::{
    errors::{ReassemblyError, RtpError, RtpResult},
    header::{PayloadType, RtpHeader, RtpHeaderBuilder},
    packet::{
        RtpTrivialPacket,
        packetizer::{
            FramePackets, RtpPacketizerItem, RtpPacketizerVideoItem, RtpTrivialPacketPacketizer,
            RtpTrivialPacketizerVvcItem,
        },
        sequencer::{RtpBufferItem, RtpBufferVideoItem, RtpBufferedSequencer},
    },
    payload_types::RtpVideoCodec,
};

fn signature(config: &VvcConfig) -> RtpResult<Vec<u8>> {
    let mut bytes = BytesMut::new();
    let mut w = ByteWriter::new(&mut bytes);
    for set in parameter_sets(config) {
        w.try_with_u32_be_len(|w| set.encode(w))?;
    }
    Ok(bytes.into())
}

#[derive(Debug)]
struct SentSets {
    config: VvcConfig,
    suffixes: VvcSuffixHistory,
}

pub struct RtpVvcPacketizer {
    header: RtpHeader,
    mtu: usize,
    packetizer: VvcPacketizer,
    packets: FramePackets,
    negotiated: Option<VvcConfig>,
    pending: Option<VvcConfig>,
    sent: Option<SentSets>,
}

impl fmt::Debug for RtpVvcPacketizer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RtpVvcPacketizer")
            .field("ssrc", &self.header.ssrc)
            .field("sequence", &self.header.sequence_number)
            .field("mtu", &self.mtu)
            .field("send_mode", &self.packetizer.mode())
            .field("negotiated", &self.negotiated)
            .field("pending", &self.pending)
            .field("sent", &self.sent)
            .finish_non_exhaustive()
    }
}

impl RtpVvcPacketizer {
    pub fn new(mtu: usize, ssrc: u32, payload_type: PayloadType) -> Self {
        Self {
            header: RtpHeaderBuilder::new(payload_type)
                .sequence_number(random_u16())
                .timestamp(random_u32())
                .ssrc(ssrc)
                .build(),
            mtu,
            packetizer: VvcPacketizer::default(),
            packets: FramePackets::default(),
            negotiated: None,
            pending: None,
            sent: None,
        }
    }

    /// Bind the SDP operating point separately from the mutable in-band sets.
    /// With no out-of-band SPS both directions enforce the RFC 9328 defaults.
    #[must_use]
    pub fn with_negotiated_config(mut self, config: Option<VvcConfig>) -> Self {
        self.negotiated = config;
        self
    }

    /// Select the same policy used to produce the local SDP declaration.
    pub fn with_send_mode(mut self, mode: VvcSendMode) -> RtpResult<Self> {
        if let Some(config) = &self.negotiated {
            mode.check_config(config)?;
        }
        if mode != VvcSendMode::IN_ORDER
            && self.mtu.saturating_sub(self.header.encoded_len()) <= FU_OVERHEAD + DONL_BYTES
        {
            // The initial parameter sets must fit either a single NAL or
            // at least one octet of a start FU, including its DONL.
            return Err(RtpError::MTUTooSmall(self.mtu));
        }
        self.packetizer = VvcPacketizer::new(mode, self.header.sequence_number);
        Ok(self)
    }

    fn send(&mut self, unit: VvcAccessUnit<()>) -> RtpResult<()> {
        let config = unit.config().clone();
        super::parameters::check_inband_profile(self.negotiated.as_ref(), &config)?;
        if let Some(expected) = &self.pending
            && !expected.same_base_sets(&config)
        {
            return Err(RtpError::VvcConfiguration(
                "frame does not use the announced parameter sets",
            ));
        }
        let refresh = unit.can_start_stream();
        let tid = unit.temporal_id();
        let mut suffixes = self
            .sent
            .as_ref()
            .map(|state| state.suffixes.clone())
            .unwrap_or_default();
        if !suffixes.advance(&unit) {
            return Err(RtpError::VvcConfiguration(
                "referenced suffix APS was not sent before this picture",
            ));
        }
        let after_picture = unit.config_after_picture()?;
        let mut units = unit.into_nals();
        let previous = self.sent.as_ref().map(|sent| &sent.config);
        if refresh || previous != Some(&config) {
            // Keep delimiters and operating point declarations at the front,
            // and replay a missing PPS after its SPS even in a partial prefix.
            let mut at = units
                .iter()
                .take_while(|nal| {
                    matches!(
                        nal.header().nal_unit_type,
                        VvcNaluType::AudNut | VvcNaluType::OpiNut | VvcNaluType::DciNut
                    )
                })
                .count();
            for set in prefix_sets(&config) {
                let kind = set.header().nal_unit_type;
                if let Some(index) = units.iter().position(|nal| nal == set) {
                    if matches!(
                        kind,
                        VvcNaluType::VpsNut | VvcNaluType::SpsNut | VvcNaluType::PpsNut
                    ) {
                        at = at.max(index + 1);
                    }
                    continue;
                }
                if !refresh && previous.is_some_and(|cfg| prefix_sets(cfg).any(|sent| sent == set))
                {
                    continue;
                }
                if (matches!(kind, VvcNaluType::VpsNut | VvcNaluType::SpsNut) && tid != 0)
                    || (matches!(kind, VvcNaluType::PpsNut | VvcNaluType::PrefixApsNut)
                        && set.header().temporal_id() < tid)
                {
                    return Err(RtpError::VvcConfiguration(
                        "parameter set outside its temporal sublayer",
                    ));
                }
                units.insert(at, set.clone());
                at += 1;
            }
        }
        let mut h = self.header.clone();
        h.timestamp = self.packets.timestamp(&h, self.get_rtp_clockrate());
        let packets = self.packetizer.packetize(&h, self.mtu, &units)?;
        self.packets.commit(&mut self.header, packets);
        self.sent = Some(SentSets {
            config: after_picture,
            suffixes,
        });
        self.pending = None;
        Ok(())
    }
}

impl RtpTrivialPacketPacketizer for RtpVvcPacketizer {
    fn set_rtp_header(&mut self, header: RtpHeader) {
        if (self.header.ssrc, self.header.payload_type()) != (header.ssrc, header.payload_type()) {
            self.sent = None;
        }
        self.header = header;
    }

    fn set_frame_timestamp_ns(&mut self, timestamp: u64) {
        self.packets.timestamp_ns = timestamp;
    }

    fn get_rtp_clockrate(&self) -> u64 {
        u64::from(RtpVideoCodec::H266.clock_rate())
    }

    fn rtp_header(&self) -> &RtpHeader {
        &self.header
    }

    fn packetize(&mut self, item: RtpPacketizerItem) -> RtpResult<()> {
        match item {
            RtpPacketizerItem::Video(RtpPacketizerVideoItem::Vvc(item)) => match item {
                RtpTrivialPacketizerVvcItem::Config(config) => {
                    super::parameters::check_inband_profile(self.negotiated.as_ref(), &config)?;
                    self.packetizer.mode().check_config(&config)?;
                    self.pending = Some(*config);
                    Ok(())
                }
                RtpTrivialPacketizerVvcItem::AccessUnit(unit) => self.send(*unit),
            },
            _ => Err(RtpError::WrongPacketizer { expected: "vvc" }),
        }
    }

    fn build(&mut self) -> RtpResult<Vec<RtpTrivialPacket>> {
        Ok(self.packets.build())
    }

    fn discard_built(&mut self) {
        // A partial handoff cannot establish which parameter sets reached
        // the receiver. Re-establish them before sending another picture.
        self.sent = None;
        self.packetizer.discard_built();
    }
}

type Snapshot = Arc<(Vec<u8>, VideoConfig)>;

#[derive(Clone)]
pub struct RtpVvcBufferItem {
    pub rtp_header: RtpHeader,
    pub unit: Box<VvcAccessUnit<()>>,
    /// Contributors in transmission order, when interleaved lineage was enabled.
    pub packet_sequences: Option<Arc<[u16]>>,
    config: Option<Snapshot>,
}

impl fmt::Debug for RtpVvcBufferItem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RtpVvcBufferItem")
            .field("ssrc", &self.rtp_header.ssrc)
            .field("timestamp", &self.rtp_header.timestamp)
            .field("units", &self.unit.units().len())
            .field("config", self.unit.config())
            .finish_non_exhaustive()
    }
}

impl RtpVvcBufferItem {
    pub fn inband_config(&self) -> Option<&(Vec<u8>, VideoConfig)> {
        self.config.as_deref()
    }
}

enum Receiver {
    InOrder(VvcDepacketizer),
    Interleaved(Box<Interleaved>),
}

/// The enclosing adapter owns RTP ordering, gap deadlines and RTX recovery.
pub struct RtpVvcSequencer {
    receiver: Receiver,
    // AU reassembly ends at M, but a lost prefix of the next AU may have
    // replaced a parameter set. Track ordered continuity across markers.
    next_packet: Option<(u32, u16)>,
    gap: Option<ReassemblyError>,
    initial: Option<VvcConfig>,
    assembler: VvcAccessUnitAssembler<()>,
    snapshot: Option<Snapshot>,
    ready: Vec<RtpBufferItem>,
    rejected: Vec<(RtpHeader, RtpError)>,
}

impl RtpVvcSequencer {
    // One forward DON jump or EOF may make a whole window decodable.
    const INTERLEAVED_BATCH: usize = 32;

    pub fn new_passthru(config: Option<VvcConfig>) -> Self {
        Self::new(config, None)
    }

    pub fn new(config: Option<VvcConfig>, interleaving: Option<VvcInterleaving>) -> Self {
        Self {
            receiver: match interleaving {
                None => Receiver::InOrder(VvcDepacketizer::default()),
                Some(limits) => Receiver::Interleaved(Box::new(Interleaved::new(limits))),
            },
            next_packet: None,
            gap: None,
            assembler: config
                .clone()
                .map(VvcAccessUnitAssembler::with_config)
                .unwrap_or_default(),
            initial: config,
            snapshot: None,
            ready: Vec::new(),
            rejected: Vec::new(),
        }
    }

    fn assemble(
        &mut self,
        rtp_header: RtpHeader,
        units: Vec<VvcNalUnit>,
    ) -> RtpResult<RtpVvcBufferItem> {
        // Only commit complete, profile-checked pictures. A picture's active
        // config omits inactive slots, suffix updates and sequence boundaries.
        let mut assembler = if let Some(gap) = self.gap {
            if !units.iter().any(|n| n.header().nal_unit_type.is_idr()) {
                return Err(gap.into());
            }
            // Keep the trusted SDP baseline unless it is known to have been
            // superseded. Never inherit an in-band APS across packet loss.
            self.initial
                .as_ref()
                .filter(|initial| {
                    self.snapshot.as_ref().is_none_or(|previous| {
                        matches!(&previous.1, VideoConfig::Vvc(v) if v.same_base_sets(initial))
                    })
                })
                .cloned()
                .map(VvcAccessUnitAssembler::with_config)
                .unwrap_or_default()
        } else {
            self.assembler.clone()
        };
        for unit in units {
            if assembler.push(unit, ())?.is_some() {
                return Err(RtpError::VvcConfiguration(
                    "multiple pictures in one marked access unit",
                ));
            }
        }
        let unit = assembler
            .finish()?
            .ok_or(RtpError::VvcConfiguration("empty access unit"))?;
        if let Some(gap) = self.gap
            && !unit.can_start_stream()
        {
            return Err(gap.into());
        }
        super::parameters::check_inband_profile(self.initial.as_ref(), unit.config())?;
        let config = self.snapshot(unit.config())?;
        self.assembler = assembler;
        self.gap = None;
        Ok(RtpVvcBufferItem {
            rtp_header,
            unit: Box::new(unit),
            packet_sequences: None,
            config,
        })
    }

    fn snapshot(&mut self, config: &VvcConfig) -> RtpResult<Option<Snapshot>> {
        if let Some(previous) = &self.snapshot {
            if matches!(&previous.1, VideoConfig::Vvc(v) if v.as_ref() == config) {
                return Ok(Some(previous.clone()));
            }
        } else if self.initial.as_ref() == Some(config) {
            // The adapter already emits the SDP configuration before the first AU.
            return Ok(None);
        }
        let snapshot = Arc::new((signature(config)?, VideoConfig::from(config.clone())));
        self.snapshot = Some(snapshot.clone());
        Ok(Some(snapshot))
    }
}

impl RtpBufferedSequencer for RtpVvcSequencer {
    fn enqueue(&mut self, packet: RtpTrivialPacket) -> RtpResult<()> {
        let ssrc = packet.header.ssrc;
        let received = packet.header.sequence_number;
        match self.next_packet.replace((ssrc, received.wrapping_add(1))) {
            Some((old, _)) if old != ssrc => {
                self.assembler = self
                    .initial
                    .clone()
                    .map(VvcAccessUnitAssembler::with_config)
                    .unwrap_or_default();
                self.snapshot = None;
                self.gap = None;
                if let Receiver::Interleaved(order) = &mut self.receiver {
                    order.reset();
                }
            }
            Some((_, expected)) if expected != received => {
                let gap = ReassemblyError::SequenceGap { expected, received };
                self.gap.get_or_insert(gap);
                if let Receiver::Interleaved(order) = &mut self.receiver {
                    order.packet_gap(gap);
                }
            }
            _ => {}
        }
        let (rtp_header, units) = match &mut self.receiver {
            Receiver::InOrder(receiver) => {
                let Some(complete) = receiver.push_with_header(&packet)? else {
                    return Ok(());
                };
                complete
            }
            Receiver::Interleaved(order) => {
                let reception = order.receive(&packet).inspect_err(|_| {
                    self.gap
                        .get_or_insert(ReassemblyError::RejectedPrefix { sequence: received });
                })?;
                return match reception {
                    Reception::Accepted => Ok(()),
                    Reception::DiscardedSuffix(reason) => Err(reason.into()),
                };
            }
        };
        let item = self.assemble(rtp_header, units)?;
        self.ready
            .push(RtpBufferItem::Video(RtpBufferVideoItem::Vvc(item)));
        Ok(())
    }

    fn try_dump(&mut self) -> Vec<RtpBufferItem> {
        self.rejected.clear();
        for _ in 0..Self::INTERLEAVED_BATCH {
            let Receiver::Interleaved(order) = &mut self.receiver else {
                break;
            };
            let Some(group) = order.pop() else { break };
            let header = group.first;
            match group
                .units
                .and_then(|units| self.assemble(header.clone(), units))
            {
                Ok(mut item) => {
                    item.packet_sequences = group.sources.map(Arc::from);
                    self.ready
                        .push(RtpBufferItem::Video(RtpBufferVideoItem::Vvc(item)));
                }
                Err(error) => {
                    self.gap.get_or_insert(ReassemblyError::RejectedPrefix {
                        sequence: header.sequence_number,
                    });
                    self.rejected.push((header, error));
                }
            }
        }
        std::mem::take(&mut self.ready)
    }

    fn take_rejections(&mut self) -> Vec<(RtpHeader, RtpError)> {
        std::mem::take(&mut self.rejected)
    }

    fn output_batch_limit(&self) -> Option<usize> {
        matches!(self.receiver, Receiver::Interleaved(_)).then_some(Self::INTERLEAVED_BATCH)
    }

    fn has_pending_output(&self) -> bool {
        matches!(&self.receiver, Receiver::Interleaved(order) if order.ready())
    }

    fn drain_on_bye(&self) -> bool {
        matches!(self.receiver, Receiver::Interleaved(_))
    }

    fn enable_packet_lineage(&mut self) {
        if let Receiver::Interleaved(order) = &mut self.receiver {
            order.enable_lineage();
        }
    }

    fn visit_pending_packet_timestamps(&self, visit: &mut dyn FnMut(u32)) {
        if let Receiver::Interleaved(order) = &self.receiver {
            order.visit_pending(visit);
        }
    }

    fn finish(&mut self) -> Vec<RtpBufferItem> {
        match &mut self.receiver {
            Receiver::InOrder(receiver) => *receiver = VvcDepacketizer::default(),
            Receiver::Interleaved(order) => order.finish(),
        }
        let units = self.try_dump();
        if let Receiver::Interleaved(order) = &mut self.receiver
            && !order.ready()
        {
            order.reset();
        }
        units
    }
}
