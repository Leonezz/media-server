//! AV2-ISOBMFF §3.4.1. Reconstruct one length-delimited elementary
//! stream from consecutive physical samples of a single clear entry.

mod layers;

use std::fmt;

pub use layers::{Av2DirectBinding, Av2DirectLayer};

use bytes::{Bytes, BytesMut};
use codec_av2::{
    assembly::{
        Av2CodedFrame, Av2FrameConfig, Av2RandomAccess, Av2TemporalAssembler, Av2TemporalUnit,
    },
    content::Av2ContentInterpretation,
    metadata::{Av2HdrCll, Av2HdrMdcv, Av2MasteringPrimary, Av2MetadataPayload},
    obu::{Av2Obu, Av2ObuHeader, Av2ObuType as Kind},
};
use codec_common::video::VideoConfig;
use media_core::{MediaFrame, sample::SampleClock};
use mp4_formats::boxes::{
    Av2CodecConfiguration, Av2PixelInformationBox, Av2Sample, Av2SampleEntryKind, Av2SourceEntry,
    ColourType, SampleEntry,
};
use wire_codec::{ByteWriter, WireDecode, WireEncode};

use crate::{
    av2,
    errors::{Mp4AdapterError, Mp4AdapterResult},
    track::{DecodedTrackConfig, av2_entry_properties, validate_av2_sample_dimensions},
};

/// A single AV2 sample description and its two decoding histories. The
/// input can use external declarations, the emitted Annex B stream cannot.
/// Supply samples in decoding order without gaps. Start a new stream on
/// a description or timeline change. No timestamps are synthesized.
pub struct Av2AnnexBExtractor {
    binding: Av2CodecConfiguration,
    pixi: Option<Av2PixelInformationBox>,
    content: Option<Av2ContentInterpretation>,
    has_nclx: bool,
    clli: Option<Av2HdrCll>,
    mdcv: Option<Av2HdrMdcv>,
    dimensions: (u16, u16),
    direct: Av2DirectBinding,
    source: Av2TemporalAssembler,
    elementary: Av2TemporalAssembler,
    transport: Transport,
    written: usize,
}

// A sparse TU can look single-layer even though earlier grammar remains
// active. Once a declaration or sample exceeds the transport contract,
// keep the complete file path for the remainder of this extraction.
enum Transport {
    Unbound,
    Bound(u8),
    // Each reader shares its immutable bank. Compare a large external
    // declaration by value only across changes, by identity otherwise.
    Compared(Av2FrameConfig, Av2FrameConfig),
    FileOnly,
}

impl Transport {
    // A file-only TU or a switch between two individually valid streams
    // makes the entire prefix unsuitable for later single-stream calls.
    fn advance(&self, unit: &Av2TemporalUnit) -> Mp4AdapterResult<Option<Self>> {
        let prior = match self {
            Self::FileOnly => return Ok(None),
            Self::Unbound => None,
            Self::Bound(x) => Some(*x),
            Self::Compared(config, _) => Some(config.sequence().header().xlayer_id()),
        };
        let x = av2::av2_transport_config(unit)?
            .sequence()
            .header()
            .xlayer_id();
        match prior {
            None => Ok(Some(Self::Bound(x))),
            Some(previous) if previous == x => Ok(None),
            Some(_) => Err(Mp4AdapterError::VideoConfigurationChanged),
        }
    }
}

impl fmt::Debug for Av2AnnexBExtractor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Av2AnnexBExtractor")
            .field("kind", &self.binding.kind())
            .field("dimensions", &self.dimensions)
            .field("written", &self.written)
            .finish_non_exhaustive()
    }
}

impl Av2AnnexBExtractor {
    /// Check a complete clear av02 or au02 entry, including its box header.
    /// Track selection, the file brand and data references belong to the
    /// MP4 reader. This API takes the actual selected entry and sample bytes.
    pub fn decode_exact(entry: Bytes) -> Mp4AdapterResult<Self> {
        let source = Av2SourceEntry::decode_exact(entry)?;
        let SampleEntry::Av2 {
            visual,
            visual_ext,
            additional_colr,
            ..
        } = source.entry()
        else {
            unreachable!("checked clear AV2 entry")
        };
        if visual.data_reference_index == 0 {
            return Err(Mp4AdapterError::InvalidSampleTable(
                "AV2 sample entry has a zero data reference index".into(),
            ));
        }
        // §3.3.3 provides a CI mapping for nclx only. A second ICC
        // description cannot be dropped just because nclx is also present.
        if !additional_colr.is_empty()
            || visual_ext
                .colr
                .as_ref()
                .is_some_and(|v| !matches!(v.colour_type, ColourType::Nclx { .. }))
        {
            return Err(Mp4AdapterError::UnsupportedCodec(
                "AV2 Annex B cannot preserve ICC or other non-nclx colour descriptions".into(),
            ));
        }
        if visual_ext.clap.is_some() || visual_ext.fiel.is_some() {
            return Err(Mp4AdapterError::UnsupportedCodec(
                "AV2 Annex B cannot preserve a clean aperture or field handling box".into(),
            ));
        }
        let DecodedTrackConfig::Av2 {
            config,
            pixi,
            content,
            has_nclx,
            width,
            height,
            ..
        } = av2_entry_properties(source.entry())?
        else {
            unreachable!("checked AV2 binding")
        };
        layers::check_entry(&config, pixi.as_ref())?;
        let transport = if av2::validate_transport_description(&config).is_ok() {
            Transport::Unbound
        } else {
            Transport::FileOnly
        };
        Ok(Self {
            transport,
            direct: Av2DirectBinding::default(),
            source: av2::bind(&config, 0)?,
            binding: config,
            pixi,
            content,
            has_nclx,
            clli: visual_ext.clli.map(|c| Av2HdrCll {
                max_cll: c.max_content_light_level,
                max_fall: c.max_pic_average_light_level,
            }),
            mdcv: visual_ext.mdcv.map(|c| Av2HdrMdcv {
                primaries: c.display_primaries.map(|(x, y)| Av2MasteringPrimary {
                    primary_chromaticity_x: x,
                    primary_chromaticity_y: y,
                }),
                white_point_chromaticity_x: c.white_point.0,
                white_point_chromaticity_y: c.white_point.1,
                luminance_max: c.max_display_mastering_luminance,
                luminance_min: c.min_display_mastering_luminance,
            }),
            dimensions: (width, height),
            elementary: Av2TemporalAssembler::default(),
            written: 0,
        })
    }

    /// Return exactly one Annex B temporal unit, starting with its delimiter.
    /// `config` is the reader's effective AV2 VideoConfig for this sample.
    /// `source_offset` identifies the first physical sample byte. Pass the
    /// original track `clock` before edits or time conversion. Any error
    /// leaves both histories and the output position unchanged for a retry.
    pub fn extract_sample(
        &mut self,
        config: &MediaFrame,
        source_offset: u64,
        clock: SampleClock,
        payload: Bytes,
    ) -> Mp4AdapterResult<Bytes> {
        let MediaFrame::VideoConfig { config, .. } = config else {
            return Err(Mp4AdapterError::Av2ConfigurationMismatch);
        };
        let VideoConfig::Av2(expected) = config.as_ref() else {
            return Err(Mp4AdapterError::Av2ConfigurationMismatch);
        };
        self.extract(Some(expected), source_offset, clock, payload)
    }

    /// Reconstruct a complete clear file sample even when its layers do not
    /// share one transport configuration. The caller must select one physical
    /// sample entry, resolve track associations, and preserve decoding order
    /// and continuity. Supply the original sample clock, before edits.
    /// This does not select an operating point or compose auxiliary tracks.
    /// After accepting a multilayer sample, keep using the file API even
    /// when a particular temporal unit has only one active layer.
    pub fn extract_file_sample(
        &mut self,
        source_offset: u64,
        clock: SampleClock,
        payload: Bytes,
    ) -> Mp4AdapterResult<Bytes> {
        self.extract(None, source_offset, clock, payload)
    }

    fn extract(
        &mut self,
        expected: Option<&Av2FrameConfig>,
        source_offset: u64,
        clock: SampleClock,
        payload: Bytes,
    ) -> Mp4AdapterResult<Bytes> {
        if expected.is_some() && matches!(self.transport, Transport::FileOnly) {
            return Err(Mp4AdapterError::UnsupportedCodec(
                "AV2 file history cannot be represented by a single transport configuration".into(),
            ));
        }
        let mut source = self.source.clone();
        let input = av2::decode_all_layers(&mut source, &self.binding, source_offset, payload)?;
        av2::validate_av2_sample_clock(&input, clock)?;
        validate_av2_sample_dimensions(&input, self.dimensions.0, self.dimensions.1)?;
        if self.written == 0 && !input.is_closed_random_access() {
            return Err(Mp4AdapterError::UnsupportedCodec(
                "AV2 extraction must begin at a closed random access point".into(),
            ));
        }
        if input
            .frames()
            .iter()
            .any(|f| f.info().missing_reference_history())
        {
            return Err(Mp4AdapterError::UnsupportedCodec(
                "AV2 extraction requires the reference history of every layer".into(),
            ));
        }

        let mut binding = self.direct;
        let direct = binding.for_file(&input, self.has_direct_properties())?;
        let mut transport = match self.transport.advance(&input) {
            Ok(next) => next,
            Err(_) if expected.is_none() => Some(Transport::FileOnly),
            Err(error) => return Err(error),
        };
        let input = if let Some(expected) = expected {
            let input = av2::apply_content(input, self.content, self.has_nclx)?;
            let selected = av2::active(&input)?;
            let unchanged = matches!(&self.transport, Transport::Compared(prior, declared)
                if prior.same_decoder_config(selected) && declared.same_decoder_config(expected));
            if (!unchanged && !selected.same_decoder_config(expected))
                || expected.multi_frame_is_external()
                || expected.content_obu().is_some()
                || (self.binding.kind() == Av2SampleEntryKind::Au02
                    && (expected.sequence_is_external()
                        || expected.external_parameters().len() != 0))
            {
                return Err(Mp4AdapterError::Av2ConfigurationMismatch);
            }
            if !unchanged && self.binding.obus().len() > 1 {
                transport = Some(Transport::Compared(selected.clone(), expected.clone()));
            }
            input
        } else {
            input
        };

        let mut elementary = self.elementary.clone();
        let output = self.reconstruct(&input, &mut elementary, direct)?;
        av2::verify_projection(&input, &output)?;
        self.verify_properties(&input, &output, direct, expected.is_some())?;
        if !source.same_metadata_state(&elementary)
            || input.ends_previous_multistream() != output.ends_previous_multistream()
        {
            return Err(Mp4AdapterError::Av2ConfigurationMismatch);
        }
        if input.random_access() != output.random_access() {
            self.verify_cold_metadata(&input, &output, &elementary)?;
        }
        let mut bytes = BytesMut::with_capacity(output.encoded_len());
        ByteWriter::new(&mut bytes).transaction(|writer| {
            for record in output.obus() {
                record.obu.encode(writer)?;
            }
            Ok::<_, Mp4AdapterError>(())
        })?;
        self.written += bytes.len(); // checked per OBU during reconstruction
        self.direct = binding;
        if let Some(transport) = transport {
            self.transport = transport;
        }
        self.source = source;
        self.elementary = elementary;
        Ok(bytes.freeze())
    }

    // A sequential OLK/RAS keeps metadata history. A fresh MP4 reader,
    // however, would install av2C and can revive a cancelled value. Only
    // accept a classification change if two independent cold assemblies
    // differing solely in external metadata demonstrate that exact effect.
    // The two actual histories and selected frames were compared above.
    fn verify_cold_metadata(
        &self,
        input: &Av2TemporalUnit,
        output: &Av2TemporalUnit,
        elementary: &Av2TemporalAssembler,
    ) -> Mp4AdapterResult<()> {
        if !continues_metadata(input)
            || output.random_access() != Av2RandomAccess::OpenOrSwitch
            || !self
                .binding
                .obus()
                .iter()
                .any(|obu| obu.metadata().is_some())
        {
            return Err(Mp4AdapterError::Av2ConfigurationMismatch);
        }
        let sample = || {
            input
                .obus()
                .iter()
                .map(|r| &r.obu)
                .filter(|obu| Av2Sample::configuration_order(obu).is_none())
                .cloned()
                .collect()
        };
        let headers: Vec<_> = self
            .binding
            .obus()
            .iter()
            .filter(|obu| obu.metadata().is_none())
            .cloned()
            .collect();
        let mut stripped = Av2TemporalAssembler::default();
        stripped
            .install_external_parameters(0, &headers)
            .map_err(|_| Mp4AdapterError::Av2ConfigurationMismatch)?;
        drop(headers);
        let offset = input.obus()[0].offset;
        let fresh = stripped
            .assemble_external_unit(offset, sample())
            .map_err(|_| Mp4AdapterError::Av2ConfigurationMismatch)?;
        if fresh.random_access() != output.random_access()
            || fresh
                .frames()
                .iter()
                .any(|frame| frame.info().missing_reference_history())
            || !stripped.same_metadata_state(elementary)
        {
            return Err(Mp4AdapterError::Av2ConfigurationMismatch);
        }
        av2::verify_projection(&fresh, output)?;
        let mut complete = av2::bind(&self.binding, 0)?;
        let original = complete
            .assemble_external_unit(offset, sample())
            .map_err(|_| Mp4AdapterError::Av2ConfigurationMismatch)?;
        if original.random_access() != fresh.random_access()
            || original.frames().len() != fresh.frames().len()
            || (original
                .frames()
                .iter()
                .zip(fresh.frames())
                .all(|(a, b)| a.same_metadata(b))
                && complete.same_metadata_state(&stripped))
        {
            return Err(Mp4AdapterError::Av2ConfigurationMismatch);
        }
        Ok(())
    }

    // §3.2.3 permits clli and mdcv, but §3.3.3 supplies no CI mapping.
    // Accept redundant boxes only if each picture already carries the same
    // values under AV2 §§6.16.5–6, including persistence and cancellation.
    fn verify_hdr(&self, frame: &Av2CodedFrame) -> Mp4AdapterResult<()> {
        let mut metadata = frame.metadata().iter().filter_map(|s| s.unit().syntax());
        if self.clli.is_some_and(|expected| {
            !metadata
                .clone()
                .any(|v| matches!(v, Av2MetadataPayload::HdrCll(m) if *m == expected))
        }) {
            return Err(Mp4AdapterError::UnsupportedCodec(
                "AV2 extraction requires active HDR CLL metadata matching clli".into(),
            ));
        }
        if self.mdcv.is_some_and(|expected| {
            !metadata.any(|v| matches!(v, Av2MetadataPayload::HdrMdcv(m) if *m == expected))
        }) {
            return Err(Mp4AdapterError::UnsupportedCodec(
                "AV2 extraction requires active HDR MDCV metadata matching mdcv".into(),
            ));
        }
        Ok(())
    }

    fn reconstruct(
        &self,
        input: &Av2TemporalUnit,
        elementary: &mut Av2TemporalAssembler,
        direct: Option<Av2DirectLayer>,
    ) -> Mp4AdapterResult<Av2TemporalUnit> {
        let delimiter = Av2Obu::try_new(Av2ObuHeader::new(Kind::TemporalDelimiter), Bytes::new())?;
        let external = self.binding.kind() == Av2SampleEntryKind::Av02;
        // §3.4.1 step 2 and its note. Restore HLS at every access point
        // (§7.3.8). During sequential decoding an OLK does not start a
        // new coded sequence (§7.4.4). Replaying metadata from av2C on
        // a context-dependent access could undo a prior cancellation.
        let access = input.random_access() != Av2RandomAccess::NotSignalled;
        let continue_metadata = continues_metadata(input);
        let declarations = if access { self.binding.obus() } else { &[] }
            .iter()
            .filter(|obu| !continue_metadata || obu.metadata().is_none());
        // Step 5. Only a random access of the described X requires the
        // direct CI. A sparse TU may carry other layers alone.
        let ci = direct
            .filter(|_| access)
            .zip(self.content)
            .and_then(|(layer, content)| layer.access_header(input).map(|h| (h, content)))
            .map(|(h, content)| {
                let extension = h.has_extension().then_some((h.mlayer_id(), h.xlayer_id()));
                content.to_obu(h.tlayer_id(), extension)
            })
            .transpose()?;
        let records = input.obus();
        let prefix = match &ci {
            None => 0,
            Some(ci) => records
                .iter()
                .position(|record| {
                    let h = record.obu.header();
                    h.xlayer_id() == ci.header().xlayer_id()
                        && h.mlayer_id() == ci.header().mlayer_id()
                        && !matches!(h.obu_type, Kind::Reserved(_))
                        && Av2Sample::configuration_order(&record.obu).is_none()
                })
                .ok_or(Mp4AdapterError::Av2ConfigurationMismatch)?,
        };
        // Steps 3–4. Filter the entire physical sample, not just the first
        // prefix. In au02, local headers may occur between two X layers.
        let retain = |obu: &&Av2Obu| !external || Av2Sample::configuration_order(obu).is_none();
        let projected = std::iter::once(&delimiter)
            .chain(declarations)
            .chain(records[..prefix].iter().map(|r| &r.obu).filter(retain))
            .chain(ci.as_ref())
            .chain(records[prefix..].iter().map(|r| &r.obu).filter(retain));
        Av2TemporalAssembler::validate_unit_size(projected.clone())?;
        let mut offset = self.written;
        for obu in projected {
            if elementary.push(offset, obu.clone())?.is_some() {
                return Err(Mp4AdapterError::Av2ConfigurationMismatch);
            }
            offset += obu.encoded_len(); // checked by push()
        }
        elementary
            .finish()?
            .ok_or(Mp4AdapterError::Av2ConfigurationMismatch)
    }
}

fn continues_metadata(unit: &Av2TemporalUnit) -> bool {
    unit.random_access() == Av2RandomAccess::RequiresContext
        && unit
            .frames()
            .iter()
            .any(|f| matches!(f.header().obu_type, Kind::OpenLoopKey | Kind::RasFrame))
}
