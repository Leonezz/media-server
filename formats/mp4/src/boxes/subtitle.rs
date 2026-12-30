//! ISO/IEC 14496-30 WebVTT sample payload boxes (`vttc`, `vtte`, `iden`, `sttg`, `payl`).

use std::borrow::Cow;

use bytes::{Buf, Bytes, BytesMut};
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, SyntaxValue, WireDecode, WireEncode,
    WireInspect, WireSchema,
};

use crate::{
    errors::{Mp4FormatError, Mp4FormatResult},
    fourcc::FourCC,
    header::{decode_child_boxes, encode_box, encode_raw_box, finish_exact_sub},
};

/// Single ISO/IEC 14496-30 `VTTCueBox` (`vttc`).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "vttc", spec = media_standards::ISO_14496_30_2018, syntax = "6.5")]
#[wire_scope(
    child_box,
    doc = "Indexed child box contained within a WebVTT cue box."
)]
#[wire_scope(
    box_header,
    doc = "Standard box header delimiting a child box within vttc."
)]
#[wire_scope(box_payload, doc = "Bounded payload bytes of a child box within vttc.")]
#[wire_transient(
    unknown_box,
    domain = Opaque,
    doc = "Unrecognized or duplicate child box payload inside vttc."
)]
pub struct WebVttCueBox {
    /// Optional WebVTT cue identifier string carried in the `iden` child box.
    #[wire(domain = Identifier)]
    pub id: Option<String>,
    /// Optional WebVTT cue settings string carried in the `sttg` child box.
    #[wire(domain = Text)]
    pub settings: Option<String>,
    /// UTF-8 WebVTT cue text payload carried in the `payl` child box.
    #[wire(domain = Text)]
    pub payload: String,
    /// Optional original WebVTT cue start timestamp carried in the `ctim` child box.
    #[wire(domain = Text)]
    pub cue_time: Option<String>,
}

fn read_utf8_field<C: ByteCursor>(
    c: &mut C,
    field: wire_codec::FieldSpec,
    box_type: FourCC,
    field_name: &'static str,
) -> Mp4FormatResult<String> {
    let raw = c.remaining_bytes(field);
    let s = std::str::from_utf8(&raw)
        .map_err(|source| Mp4FormatError::InvalidUtf8 {
            box_type,
            field: field_name,
            source,
        })?
        .to_owned();
    c.annotate_field(field, || (SyntaxValue::Text(Cow::Owned(s.clone())), None));
    Ok(s)
}

impl WireInspect for WebVttCueBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let mut id = None;
        let mut settings = None;
        let mut payload = None;
        let mut cue_time = None;
        decode_child_boxes(c, f.child_box, f.box_header, f.box_payload, |hdr, sub| {
            match hdr.box_type {
                FourCC::IDEN if id.is_none() => {
                    id = Some(read_utf8_field(sub, f.id, FourCC::IDEN, "id")?);
                }
                FourCC::STTG if settings.is_none() => {
                    settings = Some(read_utf8_field(sub, f.settings, FourCC::STTG, "settings")?);
                }
                FourCC::PAYL if payload.is_none() => {
                    payload = Some(read_utf8_field(sub, f.payload, FourCC::PAYL, "payload")?);
                }
                FourCC::CTIM if cue_time.is_none() => {
                    cue_time = Some(read_utf8_field(sub, f.cue_time, FourCC::CTIM, "cue_time")?);
                }
                _ => {
                    sub.advance(f.unknown_box, sub.remaining())?;
                }
            }
            finish_exact_sub(sub)?;
            Ok(())
        })?;
        Ok(Self {
            id,
            settings,
            payload: payload.unwrap_or_default(),
            cue_time,
        })
    }
}

impl WireDecode for WebVttCueBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for WebVttCueBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        if let Some(id) = &self.id {
            writer.write_slice(&encode_raw_box(FourCC::IDEN, id.as_bytes())?);
        }
        if let Some(settings) = &self.settings {
            writer.write_slice(&encode_raw_box(FourCC::STTG, settings.as_bytes())?);
        }
        if let Some(ctim) = &self.cue_time {
            writer.write_slice(&encode_raw_box(FourCC::CTIM, ctim.as_bytes())?);
        }
        writer.write_slice(&encode_raw_box(FourCC::PAYL, self.payload.as_bytes())?);
        Ok(())
    }
}

/// Top-level sample payload inside a `wvtt` track `mdat`.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "wvtt_sample", spec = media_standards::ISO_14496_30_2018, syntax = "6.5")]
#[wire_scope(
    child_box,
    doc = "Indexed child box contained within a WebVTT media sample."
)]
#[wire_scope(
    box_header,
    doc = "Standard box header delimiting a child box within a WebVTT sample."
)]
#[wire_scope(
    box_payload,
    doc = "Bounded payload bytes of a child box within a WebVTT sample."
)]
#[wire_transient(
    vtte,
    domain = Fixed,
    doc = "Empty payload of the `vtte` marker signalling no active WebVTT cue."
)]
#[wire_transient(
    unknown_box,
    domain = Opaque,
    doc = "Unrecognized child box payload inside a WebVTT sample."
)]
pub struct WebVttSample {
    /// WebVTT cue boxes (`vttc`) active during this media sample.
    #[wire(domain = Structure)]
    pub cues: Vec<WebVttCueBox>,
    /// Indicates whether an empty cue marker box (`vtte`) appeared in this sample.
    #[wire(domain = Flag)]
    pub empty: bool,
}

impl WebVttSample {
    pub fn cue(id: Option<String>, settings: Option<String>, payload: impl Into<String>) -> Self {
        Self {
            cues: vec![WebVttCueBox {
                id,
                settings,
                payload: payload.into(),
                cue_time: None,
            }],
            empty: false,
        }
    }

    pub fn empty_cue() -> Self {
        Self {
            cues: Vec::new(),
            empty: true,
        }
    }

    pub fn encode_to_bytes(&self) -> Mp4FormatResult<Bytes> {
        let mut buf = BytesMut::new();
        self.encode(&mut ByteWriter::new(&mut buf))?;
        Ok(buf.freeze())
    }
}

impl WireInspect for WebVttSample {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let mut cues = Vec::new();
        let mut empty = false;
        decode_child_boxes(c, f.child_box, f.box_header, f.box_payload, |hdr, sub| {
            if hdr.box_type == FourCC::VTTC {
                let idx = cues.len() as u32;
                let cue = sub.scope_indexed(f.cues, idx, WebVttCueBox::decode_wire)?;
                finish_exact_sub(sub)?;
                cues.push(cue);
            } else if hdr.box_type == FourCC::VTTE {
                sub.advance(f.vtte, sub.remaining())?;
                empty = true;
            } else {
                sub.advance(f.unknown_box, sub.remaining())?;
            }
            Ok(())
        })?;
        Ok(Self { cues, empty })
    }
}

impl WireDecode for WebVttSample {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for WebVttSample {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        if self.cues.is_empty() && self.empty {
            writer.write_slice(&encode_raw_box(FourCC::VTTE, &[])?);
            return Ok(());
        }
        for cue in &self.cues {
            writer.write_slice(&encode_box(FourCC::VTTC, cue)?);
        }
        Ok(())
    }
}
