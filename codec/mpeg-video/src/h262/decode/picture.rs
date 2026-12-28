//! Sample framing and activation (H.262 §§6.2.2, 6.3.2, 6.3.10–11).
//! Consume the typed header list once. A sequence, its matrices and any
//! field-local overrides are staged until the entire sample is accepted.
use std::sync::Arc;

use super::{
    Quantisers,
    references::History,
    grid::{FrameLayout, Scan},
};
use crate::{
    VideoError, VideoResult,
    error::{invalid, unsupported},
    h262::{
        Extension, ExtensionData, ExtensionId, Header, Headers, PictureHeader, ProfileLevel,
        Sequence, SequenceDisplay, SequenceExtension, SequenceHeader, Unit,
        codes::{ChromaFormat, EscapeProfileLevel, PictureType, Profile},
        slice::NonScalable,
    },
};

pub(super) struct Parameters {
    header: SequenceHeader,
    extension: SequenceExtension,
    pub display: Option<SequenceDisplay>,
    pub layout: FrameLayout,
}

impl Parameters {
    // §6.1.1.6 permits new matrices at a repeated sequence header.
    // A changed format instead starts with an empty reference history.
    fn repeats(&self, old: &Self) -> bool {
        self.extension == old.extension
            && self.display == old.display
            && self.header.horizontal_size_value == old.header.horizontal_size_value
            && self.header.vertical_size_value == old.header.vertical_size_value
            && self.header.aspect_ratio_information == old.header.aspect_ratio_information
            && self.header.frame_rate_code == old.header.frame_rate_code
            && self.header.bit_rate_value == old.header.bit_rate_value
            && self.header.vbv_buffer_size_value == old.header.vbv_buffer_size_value
    }

    pub fn sequence(&self) -> Sequence<'_> {
        Sequence {
            header: &self.header,
            extension: &self.extension,
        }
    }
}

#[derive(Clone)]
pub(super) struct Active {
    pub params: Arc<Parameters>,
    tables: Quantisers,
    pub history: History,
}

impl Active {
    pub fn from_headers(headers: &Headers) -> VideoResult<Self> {
        let mut input = Input::new(headers);
        let active = input.sequence()?;
        input.finish()?;
        Ok(active)
    }
}

pub(super) struct Picture<'a> {
    pub header: &'a PictureHeader,
    pub context: NonScalable<'a>,
    pub scan: Scan,
    pub tables: Quantisers,
    pub slices: &'a [Unit],
    pub start: usize,
}

pub(super) struct Sample<'a> {
    pub active: Active,
    pub first: Picture<'a>,
    pub second: Option<Picture<'a>>,
    pub ended: bool,
}

impl<'a> Sample<'a> {
    pub fn plan(headers: &'a Headers, current: Option<&Active>) -> VideoResult<Self> {
        let mut input = Input::new(headers);
        let repeated_header = matches!(input.peek(), Some(Header::Sequence(_)));
        let mut active = if repeated_header {
            let mut next = input.sequence()?;
            if let Some(previous) = current
                && next.params.repeats(&previous.params)
            {
                next.history = previous.history.clone();
            }
            next
        } else {
            current.cloned().ok_or(VideoError::Missing {
                syntax: "active sequence",
            })?
        };
        let group = if let Some(Header::Group(group)) = input.peek() {
            input.next += 1;
            input.user_data();
            if group.closed_gop || group.broken_link {
                active.history = History::Empty;
            }
            Some(group)
        } else {
            None
        };
        let first = input.picture(&mut active)?;
        let kind = first.header.picture_coding_type;
        if group.is_some() && kind != PictureType::Intra
            || repeated_header && kind == PictureType::Bidirectional
        {
            return Err(invalid("first picture_coding_type", u8::from(kind)));
        }
        let second = match first.scan {
            Scan::Frame => None,
            Scan::Field(first_field) => {
                let next = input.picture(&mut active)?;
                if !matches!(next.scan, Scan::Field(second_field) if second_field != first_field) {
                    return Err(invalid(
                        "second_field.picture_structure",
                        u8::from(next.context.coding.picture_structure),
                    ));
                }
                // §6.3.9 Note 1 permits different references if the first
                // low-delay field is a big picture. VBV removal timing is
                // external to this decoder. Preserve both values in that case.
                if !active.params.extension.low_delay
                    && first.header.temporal_reference != next.header.temporal_reference
                {
                    return Err(invalid(
                        "second_field.temporal_reference",
                        next.header.temporal_reference,
                    ));
                }
                let following = next.header.picture_coding_type;
                if following != kind
                    && !(kind == PictureType::Intra && following == PictureType::Predictive)
                {
                    return Err(invalid(
                        "second_field.picture_coding_type",
                        u8::from(following),
                    ));
                }
                Some(next)
            }
        };
        let ended = matches!(input.peek(), Some(Header::SequenceEnd));
        if ended {
            input.next += 1;
        }
        input.finish()?;
        Ok(Self {
            active,
            first,
            second,
            ended,
        })
    }
}

struct Input<'a> {
    units: &'a [Unit],
    next: usize,
}

impl<'a> Input<'a> {
    fn new(headers: &'a Headers) -> Self {
        Self {
            units: headers.units(),
            next: 0,
        }
    }

    fn peek(&self) -> Option<&'a Header> {
        self.units.get(self.next).map(|unit| &unit.header)
    }

    fn finish(self) -> VideoResult<()> {
        if let Some(unit) = self.units.get(self.next) {
            return Err(invalid("trailing start_code", u8::from(unit.start_code)));
        }
        Ok(())
    }

    fn user_data(&mut self) {
        while matches!(self.peek(), Some(Header::UserData(_))) {
            self.next += 1;
        }
    }

    // §6.3.1 permits each extension once at this point, interleaved
    // with user data. Reserved identifiers are explicitly skippable.
    fn extensions(
        &mut self,
        mut visit: impl FnMut(&Extension) -> VideoResult<()>,
    ) -> VideoResult<()> {
        let mut seen = 0u16;
        loop {
            self.user_data();
            let Some(Header::Extension(ext)) = self.peek() else {
                return Ok(());
            };
            self.next += 1;
            let id = ext.extension_start_code_identifier;
            if matches!(id, ExtensionId::Reserved(_)) {
                continue;
            }
            let flag = 1u16 << u8::from(id);
            if seen & flag != 0 {
                return Err(invalid(
                    "duplicate extension_start_code_identifier",
                    u8::from(id),
                ));
            }
            seen |= flag;
            visit(ext)?;
        }
    }

    fn sequence(&mut self) -> VideoResult<Active> {
        let Some(Header::Sequence(header)) = self.peek() else {
            return Err(VideoError::Missing {
                syntax: "sequence_header",
            });
        };
        self.next += 1;
        let Some(Header::Extension(Extension {
            data: ExtensionData::Sequence(extension),
            ..
        })) = self.peek()
        else {
            return Err(VideoError::Missing {
                syntax: "sequence_extension",
            });
        };
        self.next += 1;
        match extension.profile_and_level_indication {
            ProfileLevel::Standard(level) => match level.profile_identification {
                Profile::Simple | Profile::Main | Profile::High => (),
                profile => return Err(unsupported("profile_identification", u8::from(profile))),
            },
            ProfileLevel::Escape(level) => match level.assignment {
                EscapeProfileLevel::Yuv422High | EscapeProfileLevel::Yuv422Main => (),
                other => return Err(unsupported("profile_and_level_indication", u8::from(other))),
            },
        }
        let mut display = None;
        self.extensions(|ext| {
            let ExtensionData::Display(d) = &ext.data else {
                let id = ext.extension_start_code_identifier;
                return Err(if id == ExtensionId::SequenceScalable {
                    unsupported("sequence extension", u8::from(id))
                } else {
                    invalid("extension_start_code_identifier", u8::from(id))
                });
            };
            display = Some(*d);
            Ok(())
        })?;
        let params = Arc::new(Parameters {
            layout: FrameLayout::try_new(Sequence { header, extension })?,
            header: header.clone(),
            extension: *extension,
            display,
        });
        let tables = Quantisers::try_new(params.sequence())?;
        Ok(Active {
            params,
            tables,
            history: History::Empty,
        })
    }

    fn picture(&mut self, active: &mut Active) -> VideoResult<Picture<'a>> {
        let Some(Header::Picture(header)) = self.peek() else {
            return Err(VideoError::Missing {
                syntax: "picture_header",
            });
        };
        self.next += 1;
        if header.picture_coding_type == PictureType::Bidirectional
            && active.params.extension.low_delay
        {
            return Err(invalid("low_delay", 1u8));
        }
        let Some(Header::Extension(Extension {
            data: ExtensionData::Coding(coding),
            ..
        })) = self.peek()
        else {
            return Err(VideoError::Missing {
                syntax: "picture_coding_extension",
            });
        };
        self.next += 1;
        let sequence = active.params.sequence();
        let context = NonScalable::try_new(sequence, header, coding)?;
        let scan = Scan::new(coding.picture_structure)?;
        let field = matches!(scan, Scan::Field(_));
        if coding.top_field_first
            && (field || sequence.extension().progressive_sequence && !coding.repeat_first_field)
        {
            return Err(invalid("top_field_first", 1u8));
        }
        if coding.repeat_first_field && !coding.progressive_frame {
            return Err(invalid("repeat_first_field", 1u8));
        }
        if coding.chroma_420_type
            != (sequence.extension().chroma_format == ChromaFormat::Yuv420
                && coding.progressive_frame)
        {
            return Err(invalid("chroma_420_type", u8::from(coding.chroma_420_type)));
        }
        self.extensions(|ext| {
            match &ext.data {
                ExtensionData::Matrices(update) => active.tables = active.tables.updated(update)?,
                ExtensionData::Unparsed(_)
                    if matches!(
                        ext.extension_start_code_identifier,
                        ExtensionId::Copyright
                            | ExtensionId::PictureDisplay
                            | ExtensionId::CameraParameters
                            | ExtensionId::ItuT
                    ) => {}
                _ => {
                    let id = ext.extension_start_code_identifier;
                    return Err(
                        if matches!(
                            id,
                            ExtensionId::PictureSpatialScalable
                                | ExtensionId::PictureTemporalScalable
                        ) {
                            unsupported("picture extension", u8::from(id))
                        } else {
                            invalid("extension_start_code_identifier", u8::from(id))
                        },
                    );
                }
            }
            Ok(())
        })?;
        let start = self.next;
        while matches!(self.peek(), Some(Header::Slice(_))) {
            self.next += 1;
        }
        if start == self.next {
            return Err(VideoError::Missing {
                syntax: "picture_data",
            });
        }
        Ok(Picture {
            header,
            context,
            scan,
            tables: active.tables.clone(),
            slices: &self.units[start..self.next],
            start,
        })
    }
}
