//! Single-layer VVC binding. Packetization and reception follow the
//! negotiated decoding-order policy. RTP repair stays upstream.

use std::{fmt, num::NonZeroUsize, sync::Arc};

use bytes::BytesMut;
use codec_common::video::VideoConfig;
use codec_vvc::{
    VvcAccessUnit, VvcAccessUnitAssembler, VvcConfig, VvcNalUnit, VvcNaluType, VvcSuffixHistory,
};
use utils::random::{random_u16, random_u32};
use wire_codec::{ByteWriter, WireEncode};

use super::{
    RtpVvcApsSource, RtpVvcBinding, VvcDepacketizer, VvcInterleaving, VvcPacketizer,
    interleaving::{Interleaved, Reception},
    packet::{DONL_BYTES, FU_OVERHEAD},
    parameters::{parameter_sets, prefix_sets},
    transport::BuiltAu,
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
        sequencer::{PacketOrigins, RtpBufferItem, RtpBufferVideoItem, RtpBufferedSequencer},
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

struct SentSets {
    config: VvcConfig,
    suffixes: VvcSuffixHistory,
    // An in-band OPI can constrain subsequent pictures even in the
    // absence of an explicit sublayer or output layer set in SDP.
    assembler: Box<VvcAccessUnitAssembler>,
}

// The adapter may cancel a built batch before handing out a single
// packet. Save the state at its start, not the last AU in the batch.
struct BeforeHandoff {
    packetizer: VvcPacketizer,
    aus: Vec<BuiltAu>,
    sent: Option<SentSets>,
    pending: Option<VvcConfig>,
    sequence: u16,
    origin_ns: Option<u64>,
}

pub struct RtpVvcPacketizer {
    header: RtpHeader,
    mtu: usize,
    packetizer: VvcPacketizer,
    packets: FramePackets,
    negotiated: RtpVvcBinding,
    pending: Option<VvcConfig>,
    sent: Option<SentSets>,
    before_handoff: Option<BeforeHandoff>,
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
            .field("sent", &self.sent.as_ref().map(|state| &state.config))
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
            negotiated: RtpVvcBinding::default(),
            pending: None,
            sent: None,
            before_handoff: None,
        }
    }

    /// Use the same immutable declaration for selection and packet order.
    pub fn with_binding(mut self, binding: RtpVvcBinding) -> RtpResult<Self> {
        let mode = binding.send_mode()?;
        if let Some(config) = binding.config() {
            mode.check_config(config)?;
        }
        if mode.depack_buf_bytes().is_some()
            && self.mtu.saturating_sub(self.header.encoded_len()) <= FU_OVERHEAD + DONL_BYTES
        {
            // The initial parameter sets must fit either a single NAL or
            // at least one octet of a start FU, including its DONL.
            return Err(RtpError::MTUTooSmall(self.mtu));
        }
        self.negotiated = binding;
        self.packetizer = VvcPacketizer::new(mode, self.header.sequence_number);
        Ok(self)
    }

    fn validate_selection(
        &self,
        config: &VvcConfig,
        units: &[VvcNalUnit],
    ) -> RtpResult<Box<VvcAccessUnitAssembler>> {
        self.negotiated.check_units(units)?;
        let mut reader = match &self.sent {
            Some(prior) => (*prior.assembler).clone(),
            None => self.negotiated.assembler(self.negotiated.config())?,
        };
        for nal in units {
            if reader.push(nal.clone(), ())?.is_some() {
                return Err(RtpError::VvcConfiguration("multiple outgoing pictures"));
            }
        }
        let checked = reader
            .finish_access_unit()?
            .ok_or(RtpError::VvcConfiguration("empty outgoing picture"))?;
        if !checked.config().same_base_sets(config) {
            return Err(RtpError::VvcConfiguration(
                "outgoing VVC parameter sets changed",
            ));
        }
        Ok(Box::new(reader))
    }

    fn send(&mut self, unit: VvcAccessUnit<()>) -> RtpResult<()> {
        let config = unit.config().clone();
        self.negotiated.check_config(&config)?;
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
        let assembler = self.validate_selection(&config, &units)?;
        let mut h = self.header.clone();
        h.timestamp = self.packets.timestamp(&h, self.get_rtp_clockrate());
        let checkpoint = self.packets.is_empty().then(|| self.packetizer.clone());
        let mut aus = Vec::new();
        let handoff = if checkpoint.is_some() {
            Some(&mut aus)
        } else {
            self.before_handoff.as_mut().map(|before| &mut before.aus)
        };
        let packets = self
            .packetizer
            .packetize_with_handoff(&h, self.mtu, &units, handoff)?;
        if let Some(packetizer) = checkpoint {
            self.before_handoff = Some(BeforeHandoff {
                packetizer,
                aus,
                sent: self.sent.take(),
                pending: self.pending.take(),
                sequence: self.header.sequence_number,
                origin_ns: self.packets.origin_ns,
            });
        }
        self.packets.commit(&mut self.header, packets);
        self.sent = Some(SentSets {
            config: after_picture,
            suffixes,
            assembler,
        });
        self.pending = None;
        Ok(())
    }
}

impl RtpTrivialPacketPacketizer for RtpVvcPacketizer {
    fn set_rtp_header(&mut self, header: RtpHeader) {
        if (self.header.ssrc, self.header.payload_type()) != (header.ssrc, header.payload_type()) {
            self.sent = None;
            self.before_handoff = None;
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
                    self.negotiated.check_config(&config)?;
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

    fn discard_built(&mut self, handed_off: usize) {
        if let Some(before) = self.before_handoff.take() {
            let Some(count) = NonZeroUsize::new(handed_off) else {
                self.packetizer = before.packetizer;
                self.sent = before.sent;
                self.pending = before.pending;
                self.header.sequence_number = before.sequence;
                self.packets.origin_ns = before.origin_ns;
                return;
            };
            self.header.sequence_number = before.sequence.wrapping_add(handed_off as u16);
            self.packetizer.discard_built(before.aus, count);
        }
        // A partial handoff cannot establish which parameter sets reached
        // the receiver. Re-establish them before sending another picture.
        self.sent = None;
    }
}

type Snapshot = Arc<(Vec<u8>, VideoConfig)>;

#[derive(Clone)]
pub struct RtpVvcBufferItem {
    pub rtp_header: RtpHeader,
    pub unit: Box<VvcAccessUnit<()>>,
    /// Contributors in transmission order, when packet lineage was enabled.
    pub packet_sequences: Option<Arc<[u16]>>,
    /// Packet ranges carried by this picture for subsequent configurations.
    pub supplied_suffixes: Option<Arc<[RtpVvcApsSource]>>,
    /// Earlier packet ranges selected by this picture's active configuration.
    pub inherited_suffixes: Option<Arc<[RtpVvcApsSource]>>,
    /// Frozen before the supplying AU leaves the decoding-order window.
    pub inherited_origins: Option<PacketOrigins>,
    /// The assembler restarted with the trusted SDP sets. A downstream
    /// reader needs a fresh declaration even if the active bytes match.
    pub sdp_restart: bool,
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
    InOrder {
        depacketizer: VvcDepacketizer,
        capture: Option<Vec<u16>>,
    },
    Interleaved(Interleaved),
}

/// The enclosing adapter owns RTP ordering, gap deadlines and RTX recovery.
pub struct RtpVvcSequencer {
    receiver: Receiver,
    // AU reassembly ends at M, but a lost prefix of the next AU may have
    // replaced a parameter set. Track ordered continuity across markers.
    next_packet: Option<(u32, u16)>,
    gap: Option<ReassemblyError>,
    binding: RtpVvcBinding,
    assembler: VvcAccessUnitAssembler<()>,
    pending_opi: Option<RtpHeader>,
    snapshot: Option<Snapshot>,
    suffix_sources: Vec<(RtpVvcApsSource, PacketOrigins)>,
    ready: Vec<RtpBufferItem>,
    // Several packets can be enqueued before the adapter drains the batch.
    pending_rejections: Vec<(RtpHeader, RtpError)>,
    rejected: Vec<(RtpHeader, RtpError)>,
}

impl RtpVvcSequencer {
    // One forward DON jump or EOF may make a whole window decodable.
    const INTERLEAVED_BATCH: usize = 32;

    pub fn new_passthru(config: Option<VvcConfig>) -> Self {
        Self::new(config, None)
    }

    pub fn new(config: Option<VvcConfig>, interleaving: Option<VvcInterleaving>) -> Self {
        let assembler = config
            .clone()
            .map(VvcAccessUnitAssembler::with_config)
            .unwrap_or_default();
        Self::seeded(
            RtpVvcBinding {
                config,
                interleaving,
                ..Default::default()
            },
            assembler,
        )
    }

    pub fn from_binding(binding: RtpVvcBinding) -> RtpResult<Self> {
        let assembler = binding.assembler(binding.config())?;
        Ok(Self::seeded(binding, assembler))
    }

    fn seeded(binding: RtpVvcBinding, assembler: VvcAccessUnitAssembler) -> Self {
        Self {
            receiver: match binding.interleaving() {
                None => Receiver::InOrder {
                    depacketizer: VvcDepacketizer::default(),
                    capture: None,
                },
                Some(limits) => Receiver::Interleaved(Interleaved::new(limits)),
            },
            next_packet: None,
            gap: None,
            assembler,
            binding,
            pending_opi: None,
            snapshot: None,
            suffix_sources: Vec::new(),
            ready: Vec::new(),
            pending_rejections: Vec::new(),
            rejected: Vec::new(),
        }
    }

    fn check_boundary(&mut self, next: Option<&RtpHeader>) {
        let Some((old, expected)) = self.next_packet else {
            return;
        };
        let gap = next
            .filter(|h| h.ssrc == old && h.sequence_number != expected)
            .map(|h| ReassemblyError::SequenceGap {
                expected,
                received: h.sequence_number,
            });
        if let Some(reason) = gap {
            self.gap.get_or_insert(reason);
            if let Receiver::Interleaved(order) = &mut self.receiver {
                order.packet_gap(reason);
            }
        }
        if let Receiver::InOrder { depacketizer, .. } = &self.receiver
            && let Some((first, unmarked)) =
                depacketizer.interrupted(next, expected.wrapping_sub(1))
        {
            // A missing packet could itself have carried M. Prefer a
            // measured hole over inferring a missing marker in that case.
            let reason = gap.unwrap_or(unmarked);
            self.gap.get_or_insert(reason);
            self.pending_rejections.push((first, reason.into()));
        }
    }

    fn assemble(
        &mut self,
        rtp_header: RtpHeader,
        units: Vec<VvcNalUnit>,
    ) -> RtpResult<RtpVvcBufferItem> {
        // Only commit complete, profile-checked pictures. A picture's active
        // config omits inactive slots, suffix updates and sequence boundaries.
        self.binding.check_units(&units)?;
        let mut sdp_restart = false;
        let mut assembler = if let Some(gap) = self.gap {
            if !units.iter().any(|n| n.header().nal_unit_type.is_idr()) {
                return Err(gap.into());
            }
            // Keep the trusted SDP baseline unless it is known to have been
            // superseded. Never inherit an in-band APS across packet loss.
            let baseline = self.binding.config().filter(|initial| {
                self.snapshot.as_ref().is_none_or(|previous| {
                        matches!(&previous.1, VideoConfig::Vvc(v) if v.same_base_sets(initial))
                    })
            });
            sdp_restart = baseline.is_some();
            self.binding.assembler(baseline)?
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
        let mut previous_error = None;
        let unit = assembler
            .finish_access_unit_tracked(
                |_| {},
                |error| {
                    if self.pending_opi.is_none() {
                        return Err(error);
                    }
                    previous_error = Some(error);
                    Ok(())
                },
            )?
            .ok_or(RtpError::VvcConfiguration("empty access unit"))?;
        if let Some(gap) = self.gap
            && !unit.can_start_stream()
        {
            return Err(gap.into());
        }
        self.binding.check_config(unit.config())?;
        let config = self.snapshot(unit.config(), sdp_restart)?;
        if let Some(error) = previous_error
            && let Some(header) = self.pending_opi.take()
        {
            self.pending_rejections.push((header, error.into()));
        }
        if self.gap.is_some() {
            self.suffix_sources.clear();
            self.pending_opi = None;
        }
        if assembler.has_pending_opi_conflict() {
            self.pending_opi.get_or_insert_with(|| rtp_header.clone());
        } else {
            self.pending_opi = None;
        }
        self.assembler = assembler;
        self.gap = None;
        Ok(RtpVvcBufferItem {
            rtp_header,
            unit: Box::new(unit),
            packet_sequences: None,
            supplied_suffixes: None,
            inherited_suffixes: None,
            inherited_origins: None,
            sdp_restart,
            config,
        })
    }

    fn trace_suffixes(&mut self, item: &mut RtpVvcBufferItem, supplied: Vec<RtpVvcApsSource>) {
        // At most one origin per APS slot. A picture activates previous
        // suffixes before replacing them with its own, never the reverse.
        self.suffix_sources.retain(|(source, _)| {
            item.unit
                .config()
                .aps()
                .iter()
                .any(|set| source.selected_by(set))
        });
        if !self.suffix_sources.is_empty() {
            item.inherited_suffixes = Some(
                self.suffix_sources
                    .iter()
                    .map(|(source, _)| *source)
                    .collect(),
            );
            let mut origins = self.suffix_sources.iter().map(|(_, origins)| origins);
            let mut inherited = origins.next().expect("nonempty suffix table").clone();
            for later in origins {
                inherited.append(later);
            }
            item.inherited_origins = Some(inherited);
        }
        if !supplied.is_empty() {
            for source in &supplied {
                self.suffix_sources
                    .retain(|(old, _)| !old.same_slot(source));
                let origins = suffix_origins(item, source);
                self.suffix_sources.push((*source, origins));
            }
            item.supplied_suffixes = Some(Arc::from(supplied));
        }
    }

    fn snapshot(&mut self, config: &VvcConfig, sdp_restart: bool) -> RtpResult<Option<Snapshot>> {
        if let Some(previous) = &self.snapshot {
            if matches!(&previous.1, VideoConfig::Vvc(v) if v.as_ref() == config) {
                return Ok(Some(previous.clone()));
            }
        } else if !sdp_restart && self.binding.config() == Some(config) {
            // The adapter already emits the SDP configuration before the first AU.
            return Ok(None);
        }
        let snapshot = Arc::new((signature(config)?, VideoConfig::from(config.clone())));
        self.snapshot = Some(snapshot.clone());
        Ok(Some(snapshot))
    }
}

// The header's origins and the AU's media sequences have the same
// transmission order. Resolve only a complete one-to-one mapping, before
// either timestamp or sequence numbers can be reused by another AU.
fn suffix_origins(item: &RtpVvcBufferItem, source: &RtpVvcApsSource) -> PacketOrigins {
    let origins = &item.rtp_header.origins;
    if !origins.observed() {
        return PacketOrigins::default();
    }
    let sequences = item.packet_sequences.as_deref().unwrap_or_default();
    if sequences.len() != origins.units().len() {
        return PacketOrigins::unmapped();
    }
    let mut matched = sequences
        .iter()
        .zip(origins.units())
        .filter_map(|(&seq, &unit)| {
            (seq.wrapping_sub(source.first_sequence)
                <= source.last_sequence.wrapping_sub(source.first_sequence))
            .then_some(PacketOrigins::single(unit))
        });
    let Some(mut result) = matched.next() else {
        return PacketOrigins::unmapped();
    };
    for fragment in matched {
        result.append(&fragment);
    }
    result
}

impl RtpBufferedSequencer for RtpVvcSequencer {
    fn account_non_media(&mut self, ssrc: u32, sequence: u16) {
        // Follow padding both within an AU and across its marker. Never
        // mask an unaccounted prefix that could have changed the active APS.
        if self.next_packet == Some((ssrc, sequence)) {
            self.next_packet = Some((ssrc, sequence.wrapping_add(1)));
            if let Receiver::InOrder { depacketizer, .. } = &mut self.receiver {
                depacketizer.account_non_media(ssrc, sequence);
            }
        }
    }

    fn enqueue(&mut self, packet: RtpTrivialPacket) -> RtpResult<()> {
        self.check_boundary(Some(&packet.header));
        let ssrc = packet.header.ssrc;
        let received = packet.header.sequence_number;
        if self.next_packet.is_some_and(|(old, _)| old != ssrc) {
            self.assembler = self.binding.assembler(self.binding.config())?;
            self.pending_opi = None;
            self.snapshot = None;
            self.suffix_sources.clear();
            self.gap = None;
            match &mut self.receiver {
                Receiver::InOrder { depacketizer, .. } => {
                    *depacketizer = VvcDepacketizer::default()
                }
                Receiver::Interleaved(order) => order.reset(),
            }
        }
        self.next_packet = Some((ssrc, received.wrapping_add(1)));
        let (rtp_header, units, capture) = match &mut self.receiver {
            Receiver::InOrder {
                depacketizer,
                capture,
            } => {
                if let Some(sequences) = capture {
                    if depacketizer.pending_timestamp() != Some(packet.header.timestamp) {
                        sequences.clear();
                    }
                    // Only payload-bearing packets reach the reader. Padding
                    // occupies a transport slot but contributes no NAL bytes.
                    sequences.push(received);
                }
                let Some((first, units)) =
                    depacketizer.push_with_header(&packet).inspect_err(|_| {
                        self.gap
                            .get_or_insert(ReassemblyError::RejectedPrefix { sequence: received });
                    })?
                else {
                    return Ok(());
                };
                (first, units, capture.as_mut().map(std::mem::take))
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
        let mut item = self.assemble(rtp_header, units).inspect_err(|_| {
            self.gap
                .get_or_insert(ReassemblyError::RejectedPrefix { sequence: received });
        })?;
        item.packet_sequences = capture.map(Arc::from);
        self.ready
            .push(RtpBufferItem::Video(RtpBufferVideoItem::Vvc(item)));
        Ok(())
    }

    fn try_dump(&mut self) -> Vec<RtpBufferItem> {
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
                    if item.packet_sequences.is_some() {
                        self.trace_suffixes(&mut item, group.suffixes);
                    }
                    self.ready
                        .push(RtpBufferItem::Video(RtpBufferVideoItem::Vvc(item)));
                }
                Err(error) => {
                    self.gap.get_or_insert(ReassemblyError::RejectedPrefix {
                        sequence: header.sequence_number,
                    });
                    self.pending_rejections.push((header, error));
                }
            }
        }
        self.rejected = std::mem::take(&mut self.pending_rejections);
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
        // Even without DON the adapter can hold ordered packets and
        // presentation-clock preroll before this receiver sees another AU.
        true
    }

    fn enable_packet_lineage(&mut self) {
        match &mut self.receiver {
            Receiver::InOrder { capture, .. } => {
                capture.get_or_insert_with(Vec::new);
            }
            Receiver::Interleaved(order) => order.enable_lineage(),
        }
    }

    fn visit_pending_packet_timestamps(&self, visit: &mut dyn FnMut(u32)) {
        match &self.receiver {
            Receiver::InOrder { depacketizer, .. } => {
                if let Some(timestamp) = depacketizer.pending_timestamp() {
                    visit(timestamp);
                }
            }
            Receiver::Interleaved(order) => order.visit_pending(visit),
        }
    }

    fn finish(&mut self) -> Vec<RtpBufferItem> {
        self.check_boundary(None);
        match &mut self.receiver {
            Receiver::InOrder { depacketizer, .. } => *depacketizer = VvcDepacketizer::default(),
            Receiver::Interleaved(order) => order.finish(),
        }
        let units = self.try_dump();
        if !self.has_pending_output()
            && let Some(header) = self.pending_opi.take()
            && let Err(error) = self.assembler.finish()
        {
            self.rejected.push((header, error.into()));
        }
        if let Receiver::Interleaved(order) = &mut self.receiver
            && !order.ready()
        {
            order.reset();
        }
        units
    }
}
