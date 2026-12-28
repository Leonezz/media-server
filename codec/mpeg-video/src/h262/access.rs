//! Non-scalable H.262 sample framing and activation (§§6.2.2, 6.3.2, 6.3.10–11).
//! Planning consumes typed headers only. Slice decoding, reference availability
//! and committing a successfully reconstructed frame belong to the consumer.
use std::{fmt, sync::Arc};

use super::{
    PictureCoding,
    layout::{FrameLayout, Scan},
    matrices::Downloads,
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

#[derive(PartialEq, Eq)]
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

/// The effective sequence and matrix downloads at one point in decoding
/// order. This snapshot owns no input bytes or reference pixels.
#[derive(Clone, PartialEq, Eq)]
pub struct Configuration {
    pub(super) params: Arc<Parameters>,
    pub(super) tables: Arc<Downloads>,
}

impl fmt::Debug for Configuration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Configuration")
            .field("dimensions", &self.sequence().dimensions())
            .finish_non_exhaustive()
    }
}

impl Configuration {
    pub fn sequence(&self) -> Sequence<'_> {
        self.params.sequence()
    }
    pub fn display(&self) -> Option<&SequenceDisplay> {
        self.params.display.as_ref()
    }

    /// Exact out-of-band sequence fragment, without a group or picture.
    pub fn from_headers(headers: &Headers) -> VideoResult<Self> {
        let mut input = Input::new(headers);
        let active = input.sequence()?;
        input.finish()?;
        Ok(active)
    }
}

/// One frame picture or one field, with its own effective matrices.
pub struct Picture<'a> {
    pub(super) header: &'a PictureHeader,
    pub(super) context: NonScalable<'a>,
    pub(super) scan: Scan,
    pub(super) config: Configuration,
    pub(super) slices: &'a [Unit],
    pub(super) start: usize,
}

impl<'a> Picture<'a> {
    pub fn header(&self) -> &'a PictureHeader {
        self.header
    }
    pub fn coding(&self) -> &'a PictureCoding {
        self.context.coding
    }
    pub fn configuration(&self) -> &Configuration {
        &self.config
    }
    pub fn context(&self) -> NonScalable<'a> {
        self.context
    }
    /// Index in the original header list, including any sequence prefix.
    pub fn first_slice_index(&self) -> usize {
        self.start
    }
    pub fn slices(&self) -> &'a [Unit] {
        self.slices
    }
}

/// A single framed sample with one picture or a complementary pair.
/// The presence of slice units alone does not validate their payloads.
pub struct AccessUnit<'a> {
    first: Picture<'a>,
    second: Option<Picture<'a>>,
    reset: bool,
    ended: bool,
}

impl<'a> AccessUnit<'a> {
    pub fn first_picture(&self) -> &Picture<'a> {
        &self.first
    }
    pub fn second_field(&self) -> Option<&Picture<'a>> {
        self.second.as_ref()
    }

    /// True on a cold start, a new format, or a closed or broken group.
    pub fn resets_references(&self) -> bool {
        self.reset
    }

    /// State for the next sample, if this access unit is committed.
    /// A sequence end retires even the last field's updates.
    pub fn next_configuration(&self) -> Option<&Configuration> {
        (!self.ended).then(|| self.second.as_ref().unwrap_or(&self.first).configuration())
    }

    pub fn plan(headers: &'a Headers, current: Option<&Configuration>) -> VideoResult<Self> {
        let mut input = Input::new(headers);
        let repeated_header = matches!(input.peek(), Some(Header::Sequence(_)));
        let mut reset = current.is_none();
        let mut active = if repeated_header {
            let next = input.sequence()?;
            reset = current.is_none_or(|previous| !next.params.repeats(&previous.params));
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
                reset = true;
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
            reset,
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

    fn sequence(&mut self) -> VideoResult<Configuration> {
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
        let tables = Arc::new(Downloads::from_sequence(params.sequence())?);
        Ok(Configuration { params, tables })
    }

    fn picture(&mut self, active: &mut Configuration) -> VideoResult<Picture<'a>> {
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
                ExtensionData::Matrices(update) => {
                    active.tables = Arc::new(active.tables.with_extension(update)?)
                }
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
            config: active.clone(),
            slices: &self.units[start..self.next],
            start,
        })
    }
}
