//! Frame-dependent Wire Inspect for a complete coded slice NAL.
//!
//! The slice header is read once with the normal grammar. The arithmetic
//! page resumes on its exact final bit and records normalized CABAC positions,
//! not the decoder's nine-bit lookahead. CAVLC and PCM keep their direct
//! field encodings. Macroblock addresses are the stable page keys.

use std::{borrow::Cow, fmt};

use bytes::Bytes;
use wire_codec::{
    ArithmeticTrace, BitCoding, BitCursor, BitRead, ByteCursor, ComputedSpec, FieldSpec,
    InspectLabel, InspectOptions, InspectReport, RbspBitCursor, ScopeSpec, ScopeTarget,
    StructSchema, SyntaxValue, WireCodecError, WireCodecResult, WireInspect, WireInspectWith,
    inspect::{OwnedRbspBitReader, TracedBitSource},
    inspect_rbsp_prefix,
};

use super::{
    Capture, DecodeError, DecodedPicture, Decoder, Header, Result, Slice, SliceHeader, Syntax,
    resolve,
};
use crate::{nalu::NalUnit, nalu_header::NaluHeader};

pub(super) struct Selection<'a, 'r, 'b> {
    pub index: usize,
    pub header: Option<Result<Header<'a>>>,
    pub cursor: &'r mut Paged<'b>,
}

struct Request<'a, 'r> {
    decoder: &'r mut Decoder,
    id: u32,
    slices: &'r [Slice<'a>],
    index: usize,
    capture: Capture,
    cancel: &'r mut dyn FnMut() -> bool,
}

impl Decoder {
    /// As decode(), tracing one selected NAL. Bit zero is the NAL header's
    /// forbidden_zero_bit, including the original EBSP escapes in all offsets.
    pub fn inspect(
        &mut self,
        id: u32,
        slices: &[Slice<'_>],
        index: usize,
        capture: Capture,
        cancel: impl FnMut() -> bool,
    ) -> InspectReport<DecodedPicture, DecodeError> {
        self.inspect_with_options(
            id,
            slices,
            index,
            capture,
            InspectOptions::default(),
            cancel,
        )
    }

    /// A byte or macroblock focus changes only the retained page. The full
    /// picture still has to succeed before any reference can be installed.
    pub fn inspect_with_options(
        &mut self,
        id: u32,
        slices: &[Slice<'_>],
        index: usize,
        capture: Capture,
        options: InspectOptions,
        mut cancel: impl FnMut() -> bool,
    ) -> InspectReport<DecodedPicture, DecodeError> {
        let nal = slices.get(index).map_or(&[][..], |s| s.nal);
        // Oversized input is rejected by the same transaction before reading
        // that slice. Avoid allocating an unbounded copy for diagnostics.
        let bytes = if nal.len() > super::MAX_ACCESS_UNIT_BYTES {
            Bytes::new()
        } else {
            Bytes::copy_from_slice(nal)
        };
        let request = Request {
            decoder: self,
            id,
            slices,
            index,
            capture,
            cancel: &mut cancel,
        };
        DecodedPicture::inspect_bytes_with_options(bytes, request, options)
    }
}

impl WireInspectWith<Request<'_, '_>> for DecodedPicture {
    type Error = DecodeError;
    const SCHEMA: &'static StructSchema = &NalUnit::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(cursor: &mut C, request: Request<'_, '_>) -> Result<Self> {
        let Request {
            decoder,
            id,
            slices,
            index,
            capture,
            cancel,
        } = request;
        let input = *slices
            .get(index)
            .ok_or(DecodeError::Invalid("inspection slice index"))?;
        let header = cursor.scope(NalUnit::F.header, NaluHeader::decode_wire);
        let offset = cursor.current_byte_offset() as u32;
        let (body, mut trace) = cursor.take_partition(NalUnit::F.body, None, cursor.remaining())?;
        let (parsed, source, prefix_escapes) = match header {
            Ok(nal) => {
                let (report, source) = inspect_rbsp_prefix(SliceHeader::SCHEMA.root, &body, |c| {
                    SliceHeader::read(c, nal, Some(input.parameters))
                });
                let prefix_escapes = report.tree.ebsp_escapes.len();
                for &byte in &report.tree.ebsp_escapes {
                    trace.rbsp_escape(byte);
                }
                trace.start_after_prefix(source.wire_pos(0).to_wire_bits() as usize);
                cursor.mount_subtree_here(offset, report.tree);
                let resolved = match report.parsed {
                    Ok((syntax, sps)) => resolve(input, syntax, sps),
                    Err(error) => Err(error.into()),
                };
                (resolved, source, prefix_escapes)
            }
            Err(e) => {
                let error = if input.nal.is_empty() {
                    DecodeError::Invalid("empty slice NAL")
                } else {
                    e.into()
                };
                (Err(error), OwnedRbspBitReader::new(body.as_ref()), 0)
            }
        };
        let mut page = Paged {
            source,
            trace,
            pending: Vec::new(),
            escaped: prefix_escapes,
            lookahead: 0,
        };
        // Header errors are consumed in slice order. An earlier failing
        // prerequisite, input limit or cancellation still takes precedence.
        let selected = Selection {
            index,
            header: Some(parsed),
            cursor: &mut page,
        };
        let decoded = decoder.transaction(id, slices, capture, cancel, Some(selected));
        // The final 0x03 following cabac_zero_word has no subsequent
        // logical bit to trigger the RBSP reader's next-byte transition.
        // Only the validated CABAC suffix may end this way.
        if decoded.is_ok() && body.ends_with(&[0, 0, 3]) {
            page.trace.rbsp_escape((body.len() - 1) as u32);
        }
        cursor.finish_partition(page.trace);
        decoded
    }
}

pub(super) struct Paged<'a> {
    source: OwnedRbspBitReader<&'a [u8]>,
    trace: ArithmeticTrace,
    // Only escapes that are still within the lookahead are kept here.
    pending: Vec<u32>,
    escaped: usize,
    lookahead: usize,
}

impl Paged<'_> {
    fn end(&mut self) -> usize {
        let known = self.pending.len();
        self.source.flush_escapes(0, &mut self.pending);
        for &byte in &self.pending[known..] {
            self.trace.rbsp_escape(byte);
        }
        let retired = self.source.logical_bits_read() as usize - self.lookahead;
        let mut end = retired + 8 * self.escaped;
        let mut passed = 0;
        for &byte in &self.pending {
            if byte as usize * 8 >= end {
                break;
            }
            end += 8;
            passed += 1;
        }
        if passed != 0 {
            self.pending.drain(..passed);
            self.escaped += passed;
        }
        end
    }

    fn field<T>(
        &mut self,
        field: FieldSpec,
        coding: BitCoding,
        result: WireCodecResult<T>,
        value: impl FnOnce(&T) -> SyntaxValue,
    ) -> WireCodecResult<T> {
        let f = Syntax::F;
        let end = self.end();
        match &result {
            Ok(_) if field == f.renormalization_bits || field == f.bypass_bit => {
                // The bin emitted immediately after this read owns its bits.
            }
            Ok(v) => self.trace.field(field, value(v), coding, end, false),
            Err(error) => {
                let eof = matches!(error, WireCodecError::UnexpectedEof { .. });
                self.trace
                    .field(field, SyntaxValue::Incomplete, coding, end, eof);
                if !eof {
                    self.trace.invalid(field, "invalid AVC syntax element");
                }
            }
        }
        result
    }

    fn validate<T, E>(
        &mut self,
        field: FieldSpec,
        result: std::result::Result<T, E>,
    ) -> std::result::Result<T, E> {
        if result.is_err() {
            self.trace.invalid(field, "AVC syntax constraint failed");
        }
        result
    }

    fn group<S, T, E, F>(
        &mut self,
        scope: S,
        index: Option<u32>,
        parse: F,
    ) -> std::result::Result<T, E>
    where
        S: ScopeTarget,
        F: FnOnce(&mut Self) -> std::result::Result<T, E>,
    {
        let scope = ScopeSpec::from_static(scope.scope_descriptor());
        if scope == Syntax::F.slice_data {
            // The enclosing paged field already represents slice_data().
            return parse(self);
        }
        let token = self.trace.enter(scope, index);
        let result = parse(self);
        self.trace.exit(token);
        result
    }
}

impl BitRead for Paged<'_> {
    fn read_bit(&mut self) -> WireCodecResult<bool> {
        self.source.read_bit()
    }
    fn read_bits(&mut self, count: u32) -> WireCodecResult<u64> {
        self.source.read_bits(count)
    }
    fn is_byte_aligned(&self) -> bool {
        self.source.is_byte_aligned()
    }
    fn byte_align(&mut self) {
        self.source.byte_align()
    }
    fn has_bits(&self, count: usize) -> bool {
        self.source.has_bits(count)
    }
}

impl super::slice_data::NalCursor for Paged<'_> {
    fn nal_position(&self) -> usize {
        self.source.wire_pos(1).to_wire_bits() as usize
    }
}

impl RbspBitCursor for Paged<'_> {
    fn has_rbsp_stop_bit(&self) -> bool {
        self.source.has_rbsp_stop_bit()
    }

    fn remaining_rbsp_bits(&self) -> WireCodecResult<u32> {
        self.source.remaining_rbsp_bits()
    }

    fn more_rbsp_data(&self) -> bool {
        self.source.more_rbsp_data()
    }
}

impl BitCursor for Paged<'_> {
    const TRACING: bool = true;

    fn bit(&mut self, field: FieldSpec) -> WireCodecResult<bool> {
        let v = self.source.read_bit();
        self.field(field, BitCoding::Flag, v, |&v| SyntaxValue::Bool(v))
    }

    fn bits(&mut self, field: FieldSpec, count: u32) -> WireCodecResult<u64> {
        let v = self.source.read_bits(count);
        self.field(field, BitCoding::Bits(count as u8), v, |&v| {
            SyntaxValue::UInt(v)
        })
    }

    fn u8_bits(&mut self, field: FieldSpec, count: u32) -> WireCodecResult<u8> {
        let v = self.source.read_u8(count);
        self.field(field, BitCoding::Bits(count as u8), v, |&v| {
            SyntaxValue::UInt(v.into())
        })
    }

    fn u16_bits(&mut self, field: FieldSpec, count: u32) -> WireCodecResult<u16> {
        let v = self.source.read_u16(count);
        self.field(field, BitCoding::Bits(count as u8), v, |&v| {
            SyntaxValue::UInt(v.into())
        })
    }

    fn u32_bits(&mut self, field: FieldSpec, count: u32) -> WireCodecResult<u32> {
        let v = self.source.read_u32(count);
        self.field(field, BitCoding::Bits(count as u8), v, |&v| {
            SyntaxValue::UInt(v.into())
        })
    }

    fn vlc<T: Copy + InspectLabel, const N: usize>(
        &mut self,
        field: FieldSpec,
        table: &wire_codec::VlcTable<T, N>,
    ) -> WireCodecResult<T> {
        let result = table.read(&mut self.source);
        self.field(field, BitCoding::Vlc, result, |word| {
            SyntaxValue::UInt(word.bits)
        })
        .map(|word| word.symbol)
    }

    fn unary_ones(&mut self, field: FieldSpec, max: u32) -> WireCodecResult<u32> {
        let v = self.source.read_unary_ones(max);
        self.field(field, BitCoding::UnaryOnes, v, |&v| {
            SyntaxValue::UInt(v.into())
        })
    }

    fn ue(&mut self, field: FieldSpec) -> WireCodecResult<u64> {
        let v = self.source.read_ue();
        self.field(field, BitCoding::Ue, v, |&v| SyntaxValue::UInt(v))
    }

    fn se(&mut self, field: FieldSpec) -> WireCodecResult<i64> {
        let v = self.source.read_se();
        self.field(field, BitCoding::Se, v, |&v| SyntaxValue::Int(v))
    }

    fn te(&mut self, field: FieldSpec, max: u64) -> WireCodecResult<u64> {
        let v = self.source.read_te(max);
        self.field(field, BitCoding::Te(max), v, |&v| SyntaxValue::UInt(v))
    }

    fn try_map_bits<T, E, F>(
        &mut self,
        field: FieldSpec,
        count: u32,
        map: F,
    ) -> std::result::Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(u64) -> std::result::Result<T, E>,
    {
        if field == Syntax::F.cod_i_offset {
            let v = match self.source.read_bits(count) {
                Ok(v) => v,
                Err(e) => self.field::<u64>(field, BitCoding::Bits(count as u8), Err(e), |&v| {
                    SyntaxValue::UInt(v)
                })?,
            };
            let parsed = map(v);
            if parsed.is_ok() {
                self.lookahead = count as usize;
                self.trace
                    .computed(Syntax::F.initial_offset, SyntaxValue::UInt(v));
            } else {
                let end = self.end();
                self.trace.field(
                    field,
                    SyntaxValue::UInt(v),
                    BitCoding::Bits(count as u8),
                    end,
                    false,
                );
            }
            return self.validate(field, parsed);
        }
        let raw = self.bits(field, count)?;
        self.validate(field, map(raw))
    }

    fn try_map_ue<T, E, F>(&mut self, field: FieldSpec, map: F) -> std::result::Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(u64) -> std::result::Result<T, E>,
    {
        let raw = self.ue(field)?;
        self.validate(field, map(raw))
    }

    fn try_map_se<T, E, F>(&mut self, field: FieldSpec, map: F) -> std::result::Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(i64) -> std::result::Result<T, E>,
    {
        let raw = self.se(field)?;
        self.validate(field, map(raw))
    }

    fn field_error<E: fmt::Display>(&mut self, field: FieldSpec, error: E) -> E {
        self.trace.invalid(field, "AVC syntax constraint failed");
        error
    }

    fn scope<S, T, E, F>(&mut self, scope: S, parse: F) -> std::result::Result<T, E>
    where
        S: ScopeTarget,
        E: fmt::Display,
        F: FnOnce(&mut Self) -> std::result::Result<T, E>,
    {
        self.group(scope, None, parse)
    }

    fn scope_indexed<S, T, E, F>(
        &mut self,
        scope: S,
        index: u32,
        parse: F,
    ) -> std::result::Result<T, E>
    where
        S: ScopeTarget,
        E: fmt::Display,
        F: FnOnce(&mut Self) -> std::result::Result<T, E>,
    {
        self.group(scope, Some(index), parse)
    }

    fn computed<F>(&mut self, spec: ComputedSpec, produce: F)
    where
        F: FnOnce() -> (SyntaxValue, Option<Cow<'static, str>>),
    {
        let f = Syntax::F;
        let (value, _) = produce();
        let field = if spec == f.bin_val {
            f.cabac_bin
        } else if spec == f.bypass_val {
            f.cabac_bypass
        } else if spec == f.termination {
            if value == SyntaxValue::Bool(true) {
                self.lookahead = 0;
            }
            f.cabac_terminate
        } else {
            self.trace.computed(spec, value);
            return;
        };
        let end = self.end();
        self.trace.symbol(field, value, end, false);
    }
}
