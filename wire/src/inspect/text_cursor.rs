//! Zero-overhead UTF-8 text protocol cursor & syntax tree builder (`PlainTextReader` vs `InspectTextReader`).
//!
//! Designed for line- and delimiter-oriented signaling protocols (RTSP, SDP, ICE `a=candidate`,
//! codec `a=fmtp` parameters). Uses pointer-range arithmetic ([`subslice_byte_range`]) so any `&'a str`
//! slice cut from the original root buffer resolves to its exact physical `[byte_start..byte_end)`
//! [`BitSpan`] in `O(1)` without manual offset bookkeeping.

use std::{borrow::Cow, fmt};

use bytes::Bytes;

use crate::{
    errors::{TextFieldError, WireCodecError, WireCodecResult},
    inspect::tree::{
        BitCoding, BitOrder, BitPos, BitSpan, ComputedSpec, FieldSpec, InspectLabel, InspectReport,
        NodeStatus, ScopeSpec, ScopeTarget, SyntaxTree, SyntaxTreeBuilder, SyntaxValue,
        subslice_byte_range,
    },
};

/// Split a borrowed field list lazily, recording each intervening separator
/// in wire order. No collection proportional to the input is built. A final
/// separator produces an empty field, distinct from an absent optional one.
pub struct DelimitedFields<'a> {
    rest: &'a str,
    delimiter: char,
    separator: FieldSpec,
    count: u32,
}

impl<'a> DelimitedFields<'a> {
    pub fn new(input: &'a str, delimiter: char, separator: FieldSpec) -> Self {
        Self {
            rest: input,
            delimiter,
            separator,
            count: 0,
        }
    }

    pub fn next(&mut self, c: &mut impl TextCursor<'a>) -> Option<&'a str> {
        if self.count != 0 {
            if self.rest.is_empty() {
                return None;
            }
            let (delimiter, rest) = self.rest.split_at(self.delimiter.len_utf8());
            c.record_str_indexed(self.separator, self.count - 1, delimiter);
            self.rest = rest;
        }
        self.count = self.count.saturating_add(1);
        let end = self.rest.find(self.delimiter).unwrap_or(self.rest.len());
        let (token, rest) = self.rest.split_at(end);
        self.rest = rest;
        Some(token)
    }

    /// Required tokens are validated by the caller. An absent token is an
    /// empty slice at the end of the actual input, including for inspection.
    pub fn required(&mut self, c: &mut impl TextCursor<'a>) -> &'a str {
        self.next(c).unwrap_or(self.rest)
    }

    pub fn finish(
        &mut self,
        c: &mut impl TextCursor<'a>,
        extra: FieldSpec,
    ) -> Result<(), TextFieldError> {
        if let Some(token) = self.next(c) {
            let root = c.root_str();
            return c.try_map_str(extra, token, |s| {
                Err(TextFieldError::invalid(extra, root, s))
            });
        }
        Ok(())
    }
}

/// Monomorphized UTF-8 text cursor unifying zero-allocation `FromStr` / hot-path parsing
/// ([`PlainTextReader`], `TRACING = false`) with byte-accurate [`SyntaxTree`] introspection
/// ([`InspectTextReader`], `TRACING = true`).
pub trait TextCursor<'a>: Sized {
    const TRACING: bool;

    /// Full root UTF-8 input slice that all sub-slices borrow from.
    fn root_str(&self) -> &'a str;

    /// Unconsumed suffix of the current cursor scope.
    fn remaining_str(&self) -> &'a str;

    /// Current byte offset relative to `root_str()`.
    fn current_offset(&self) -> usize;

    #[inline]
    fn is_empty(&self) -> bool {
        self.remaining_str().is_empty()
    }

    /// Read shared members once when their discriminator may arrive last.
    /// On success, select the declaring fields from the parsed variant. Pairs
    /// identify the original and selected handles of the same wire member.
    /// Only this read's nodes are eligible, with their values (including
    /// redaction), spans, and children intact. Plain cursors skip selection.
    #[inline]
    fn select_fields<T, E>(
        &mut self,
        read: impl FnOnce(&mut Self) -> Result<T, E>,
        _select: impl FnOnce(&T) -> &'static [(FieldSpec, FieldSpec)],
    ) -> Result<T, E> {
        read(self)
    }

    /// Compute the 0-based byte offset of `sub` inside `root_str()` in `O(1)` via pointer bounds.
    #[inline]
    fn byte_offset_of(&self, sub: &str) -> Option<usize> {
        subslice_byte_range(self.root_str().as_bytes(), sub.as_bytes()).map(|r| r.start)
    }

    /// Non-destructively peek the next `\n`-terminated line, returning `(line_without_crlf, consumed_bytes)`.
    /// Returns `None` if `\n` has not arrived yet (useful for streaming TCP framing).
    fn peek_line_crlf(&self) -> Option<(&'a str, usize)> {
        let rem = self.remaining_str();
        let nl_idx = rem.find('\n')?;
        let raw_line = &rem[..nl_idx];
        let stripped = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        Some((stripped, nl_idx + 1))
    }

    /// Consume the next line (terminated by `\r\n`, `\n`, or EOF when non-empty), returning the line
    /// stripped of trailing `\r`/`\n`.
    fn next_line(&mut self) -> Option<&'a str>;

    /// Consume and return the next non-empty line trimmed of leading/trailing ASCII whitespace.
    fn next_non_empty_trimmed_line(&mut self) -> Option<&'a str> {
        while let Some(line) = self.next_line() {
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                return Some(trimmed);
            }
        }
        None
    }

    /// Non-destructively peek the next non-empty trimmed line without advancing the cursor.
    fn peek_non_empty_trimmed_line(&self) -> Option<&'a str> {
        let mut scan = self.remaining_str();
        while !scan.is_empty() {
            let (line, rest) = match scan.find('\n') {
                Some(idx) => (&scan[..idx], &scan[idx + 1..]),
                None => (scan, ""),
            };
            scan = rest;
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                return Some(trimmed);
            }
        }
        None
    }

    /// Skip leading `\r` and `\n` bytes.
    fn skip_crlf(&mut self);

    /// Consume exactly `byte_len` UTF-8 bytes from `remaining_str()`.
    fn take_bytes(&mut self, byte_len: usize) -> WireCodecResult<&'a str>;

    /// Open a child scope whose span covers `sub` and whose `remaining_str()` is initialized to `sub`.
    fn scope_str<Sc, T, E, F>(&mut self, scope: Sc, sub: &'a str, f: F) -> Result<T, E>
    where
        Sc: ScopeTarget,
        E: fmt::Display,
        F: FnOnce(&mut Self) -> Result<T, E>;

    /// Indexed variant of [`Self::scope_str`] (e.g. `media[0]`, `header[2]`, `attribute[4]`).
    fn scope_str_indexed<Sc, T, E, F>(
        &mut self,
        scope: Sc,
        index: u32,
        sub: &'a str,
        f: F,
    ) -> Result<T, E>
    where
        Sc: ScopeTarget,
        E: fmt::Display,
        F: FnOnce(&mut Self) -> Result<T, E>;

    /// Open a child on a suffix whose exact extent will only be known after parsing.
    /// The span covers the bytes consumed by the child. The parent remains at its original position.
    fn scope_prefix<Sc, T, E, F>(
        &mut self,
        scope: Sc,
        index: Option<u32>,
        suffix: &'a str,
        f: F,
    ) -> Result<T, E>
    where
        Sc: ScopeTarget,
        E: fmt::Display,
        F: FnOnce(&mut Self) -> Result<T, E>;

    /// Record an already-sliced text token `sub` as a `SyntaxValue::Text` leaf node.
    fn record_str(&mut self, field: FieldSpec, sub: &'a str) -> &'a str;

    /// Indexed variant of [`Self::record_str`].
    fn record_str_indexed(&mut self, field: FieldSpec, index: u32, sub: &'a str) -> &'a str;

    /// Validate/convert text token `sub`, recording `T::inspect_label()` on `Ok` or pinning
    /// `NodeStatus::Invalid` + diagnostic to `sub`'s exact byte range on `Err`.
    #[inline]
    fn try_map_str<T, E, F>(&mut self, field: FieldSpec, sub: &'a str, f: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: fmt::Display,
        F: FnOnce(&'a str) -> Result<T, E>,
    {
        self.try_map_token(field, sub, sub, f)
    }

    /// Parse a grammar-normalized token (e.g. an XML attribute after entity
    /// expansion). Only `source` identifies bytes in the input. On success
    /// the text value used for table lookup is the token passed to `parse`,
    /// even if the result has a different display label or an alias. On
    /// failure the invalid node retains the original spelling and range.
    fn try_map_token<'t, T, E, F>(
        &mut self,
        field: FieldSpec,
        source: &'a str,
        token: &'t str,
        parse: F,
    ) -> Result<T, E>
    where
        T: InspectLabel,
        E: fmt::Display,
        F: FnOnce(&'t str) -> Result<T, E>;

    /// Indexed variant of [`Self::try_map_str`].
    fn try_map_str_indexed<T, E, F>(
        &mut self,
        field: FieldSpec,
        index: u32,
        sub: &'a str,
        f: F,
    ) -> Result<T, E>
    where
        T: InspectLabel,
        E: fmt::Display,
        F: FnOnce(&'a str) -> Result<T, E>;

    /// Validate a sensitive token and retain only its physical range. Neither
    /// the substring, its label, nor conversion error text enters the tree.
    fn try_map_redacted_str<T, E>(
        &mut self,
        field: FieldSpec,
        sub: &'a str,
        parse: impl FnOnce(&'a str) -> Result<T, E>,
    ) -> Result<T, E> {
        map_redacted_str(self, field, None, sub, parse)
    }

    /// Indexed variant of [`Self::try_map_redacted_str`] for repeated sensitive fields.
    fn try_map_redacted_str_indexed<T, E>(
        &mut self,
        field: FieldSpec,
        index: u32,
        sub: &'a str,
        parse: impl FnOnce(&'a str) -> Result<T, E>,
    ) -> Result<T, E> {
        map_redacted_str(self, field, Some(index), sub, parse)
    }

    /// Parse an indivisible token whose numeric representation exists only on success.
    /// For a number followed by a fallible domain check use [`Self::try_map_checked_uint_str`].
    fn try_map_uint_str<T, E, F>(&mut self, field: FieldSpec, sub: &'a str, f: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: fmt::Display,
        F: FnOnce(&'a str) -> Result<(u64, T), E>;

    /// Parse a complete unsigned token once, then apply its domain conversion.
    /// Keep spelling, width and overflow checks in `parse`. Only a complete number
    /// can be looked up in a value table, even if `convert` subsequently rejects it.
    /// Both outcomes refer to the original `token`, including any XML escapes.
    fn try_map_checked_uint_str<N, T, E>(
        &mut self,
        field: FieldSpec,
        token: &'a str,
        parse: impl FnOnce(&'a str) -> Result<N, E>,
        convert: impl FnOnce(N) -> Result<T, E>,
    ) -> Result<T, E>
    where
        N: Copy + Into<u64>,
        T: InspectLabel,
        E: fmt::Display,
    {
        let (raw, result) = match parse(token) {
            Ok(n) => (Some(n), convert(n)),
            Err(err) => (None, Err(err)),
        };
        self.inspect_with_tracer(|reader| {
            reader.record_typed(
                field,
                None,
                token,
                raw.map(|n| SyntaxValue::UInt(n.into())),
                &result,
            );
        });
        result
    }

    /// Indexed variant of [`Self::try_map_uint_str`].
    fn try_map_uint_str_indexed<T, E, F>(
        &mut self,
        field: FieldSpec,
        index: u32,
        sub: &'a str,
        f: F,
    ) -> Result<T, E>
    where
        T: InspectLabel,
        E: fmt::Display,
        F: FnOnce(&'a str) -> Result<(u64, T), E>;

    /// Parse/validate a signed integer text token `sub`, storing `SyntaxValue::Int(raw)` on `Ok`.
    fn try_map_int_str<T, E, F>(&mut self, field: FieldSpec, sub: &'a str, f: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: fmt::Display,
        F: FnOnce(&'a str) -> Result<(i64, T), E>;

    /// Parse/validate a floating-point text token `sub`, storing `SyntaxValue::Float(raw)` on `Ok`.
    fn try_map_float_str<T, E, F>(&mut self, field: FieldSpec, sub: &'a str, f: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: fmt::Display,
        F: FnOnce(&'a str) -> Result<(f64, T), E>;

    /// Parse an unsigned integer `N` (`u8`, `u16`, `u32`, `u64`, `NonZero*`) directly via [`std::str::FromStr`],
    /// recording `SyntaxValue::UInt` on `Ok` or `NodeStatus::Invalid` on `Err`.
    #[inline]
    fn parse_uint_str<N, E, F>(
        &mut self,
        field: FieldSpec,
        sub: &'a str,
        map_err: F,
    ) -> Result<N, E>
    where
        N: std::str::FromStr + Copy + Into<u64> + InspectLabel,
        E: fmt::Display,
        F: FnOnce(N::Err) -> E,
    {
        self.try_map_checked_uint_str(field, sub, |s| s.parse::<N>().map_err(map_err), Ok)
    }

    /// Record optional surrounding whitespace while keeping token offsets
    /// relative to the original input. A failed parse retains only its prefix.
    fn with_trimmed_str<T, E>(
        &mut self,
        padding: FieldSpec,
        parse: impl FnOnce(&mut Self, &'a str) -> Result<T, E>,
    ) -> Result<T, E> {
        let raw = self.remaining_str();
        let body = raw.trim_start();
        if body.len() != raw.len() {
            self.record_str_indexed(padding, 0, &raw[..raw.len() - body.len()]);
        }
        let input = body.trim_end();
        let result = parse(self, input)?;
        if input.len() != body.len() {
            self.record_str_indexed(padding, 1, &body[input.len()..]);
        }
        Ok(result)
    }

    /// Parse a decimal byte and validate its domain in the same field.
    /// A complete number survives a domain error. Its text span always
    /// identifies the original spelling, including leading zeros.
    #[track_caller]
    fn map_decimal_byte<T, E>(
        &mut self,
        field: FieldSpec,
        token: &'a str,
        convert: impl FnOnce(u8) -> Result<T, E>,
    ) -> Result<T, E>
    where
        T: InspectLabel,
        E: fmt::Display + From<TextFieldError>,
    {
        self.map_decimal_byte_with_width(field, token, None, convert)
    }

    /// As [`Self::map_decimal_byte`], optionally requiring an exact number
    /// of digits. A partial or overlong token has no numeric wire value.
    #[track_caller]
    fn map_decimal_byte_with_width<T, E>(
        &mut self,
        field: FieldSpec,
        token: &'a str,
        digits: Option<usize>,
        convert: impl FnOnce(u8) -> Result<T, E>,
    ) -> Result<T, E>
    where
        T: InspectLabel,
        E: fmt::Display + From<TextFieldError>,
    {
        let root = self.root_str();
        let origin = yams_diagnostics::SourceLocation::caller();
        self.try_map_checked_uint_str(
            field,
            token,
            |s| {
                let invalid = || TextFieldError::invalid_at(field, root, s, origin);
                let raw = s.parse::<u8>().map_err(|e| invalid().with_integer(e))?;
                if s.starts_with('+') || digits.is_some_and(|n| n != s.len()) {
                    return Err(invalid().into());
                }
                Ok(raw)
            },
            convert,
        )
    }

    /// Convert a decimal byte with the field type's checked constructor.
    #[track_caller]
    fn decimal_byte<T, E>(&mut self, field: FieldSpec, token: &'a str) -> Result<T, E>
    where
        T: TryFrom<u8> + InspectLabel,
        E: fmt::Display + From<TextFieldError> + From<T::Error>,
    {
        self.map_decimal_byte(field, token, |v| Ok(T::try_from(v)?))
    }

    /// Parse a signed integer `N` (`i8`, `i16`, `i32`, `i64`) directly via [`std::str::FromStr`],
    /// recording `SyntaxValue::Int` on `Ok` or `NodeStatus::Invalid` on `Err`.
    #[inline]
    fn parse_int_str<N, E, F>(&mut self, field: FieldSpec, sub: &'a str, map_err: F) -> Result<N, E>
    where
        N: std::str::FromStr + Copy + Into<i64> + InspectLabel,
        E: fmt::Display,
        F: FnOnce(N::Err) -> E,
    {
        self.try_map_int_str(field, sub, |s| {
            let v = s.parse::<N>().map_err(map_err)?;
            Ok((v.into(), v))
        })
    }

    /// Parse a floating-point `N` (`f32`, `f64`) directly via [`std::str::FromStr`],
    /// recording `SyntaxValue::Float` on `Ok` or `NodeStatus::Invalid` on `Err`.
    #[inline]
    fn parse_float_str<N, E, F>(
        &mut self,
        field: FieldSpec,
        sub: &'a str,
        map_err: F,
    ) -> Result<N, E>
    where
        N: std::str::FromStr + Copy + Into<f64> + InspectLabel,
        E: fmt::Display,
        F: FnOnce(N::Err) -> E,
    {
        self.try_map_float_str(field, sub, |s| {
            let v = s.parse::<N>().map_err(map_err)?;
            Ok((v.into(), v))
        })
    }

    /// Parse `T` via [`std::str::FromStr`], recording `T::inspect_label()` on `Ok` or `NodeStatus::Invalid` on `Err`.
    #[inline]
    fn parse_from_str<T, E, F>(
        &mut self,
        field: FieldSpec,
        sub: &'a str,
        map_err: F,
    ) -> Result<T, E>
    where
        T: std::str::FromStr + InspectLabel,
        E: fmt::Display,
        F: FnOnce(T::Err) -> E,
    {
        self.try_map_str(field, sub, |s| s.parse::<T>().map_err(map_err))
    }

    #[inline(always)]
    fn computed<F>(&mut self, _spec: ComputedSpec, _f: F)
    where
        F: FnOnce() -> (SyntaxValue, Option<Cow<'static, str>>),
    {
    }

    /// Mount a child [`SyntaxTree`] parsed from a 1:1 subslice of `root_str()` under the current scope.
    #[inline(always)]
    fn mount_subtree_here(&mut self, _base_byte_offset: u32, _subtree: SyntaxTree) {}

    /// Attach a decoded binary/text [`SyntaxTree`] in a transformed coordinate space (e.g. Base64 NALU)
    /// to the most recently pushed syntax node.
    #[inline(always)]
    fn attach_decoded_to_last(&mut self, _label: &'static str, _bytes: Bytes, _tree: SyntaxTree) {}

    /// Invoke `f` with the underlying [`InspectTextReader`] when `TRACING == true` (completely elided on hot path).
    /// Enables dyn-compatible extension inspector hooks without coupling lower-layer crates.
    #[inline(always)]
    fn inspect_with_tracer<F>(&mut self, _f: F)
    where
        F: FnOnce(&mut InspectTextReader<'a>),
    {
    }
}

fn map_redacted_str<'a, T, E>(
    cursor: &mut impl TextCursor<'a>,
    field: FieldSpec,
    index: Option<u32>,
    sub: &'a str,
    parse: impl FnOnce(&'a str) -> Result<T, E>,
) -> Result<T, E> {
    let result = parse(sub);
    cursor.inspect_with_tracer(|reader| {
        let span = reader.span_of(sub);
        let status = if result.is_ok() {
            NodeStatus::Ok
        } else {
            NodeStatus::Invalid
        };
        let id = reader.builder.push_node(
            field.descriptor(),
            index,
            span,
            BitCoding::Text,
            SyntaxValue::Text(Cow::Borrowed("[redacted]")),
            None,
            status,
        );
        if result.is_err() {
            reader
                .builder
                .push_diagnostic(id, span, "invalid redacted field".to_owned());
        }
    });
    result
}

/// Zero-allocation production text reader (`TRACING = false`).
#[derive(Debug, Clone, Copy)]
pub struct PlainTextReader<'a> {
    root: &'a str,
    rem: &'a str,
}

impl<'a> PlainTextReader<'a> {
    #[inline]
    pub const fn new(text: &'a str) -> Self {
        Self {
            root: text,
            rem: text,
        }
    }

    #[inline]
    const fn with_sub(root: &'a str, sub: &'a str) -> Self {
        Self { root, rem: sub }
    }
}

impl<'a> TextCursor<'a> for PlainTextReader<'a> {
    const TRACING: bool = false;

    #[inline(always)]
    fn root_str(&self) -> &'a str {
        self.root
    }

    #[inline(always)]
    fn remaining_str(&self) -> &'a str {
        self.rem
    }

    #[inline(always)]
    fn current_offset(&self) -> usize {
        self.byte_offset_of(self.rem).unwrap_or(self.root.len())
    }

    #[inline]
    fn next_line(&mut self) -> Option<&'a str> {
        if self.rem.is_empty() {
            return None;
        }
        match self.rem.find('\n') {
            Some(idx) => {
                let raw = &self.rem[..idx];
                self.rem = &self.rem[idx + 1..];
                Some(raw.strip_suffix('\r').unwrap_or(raw))
            }
            None => {
                let raw = self.rem;
                self.rem = &self.rem[self.rem.len()..];
                Some(raw.strip_suffix('\r').unwrap_or(raw))
            }
        }
    }

    #[inline]
    fn skip_crlf(&mut self) {
        let trimmed = self.rem.trim_start_matches(['\r', '\n']);
        self.rem = trimmed;
    }

    #[inline]
    fn take_bytes(&mut self, byte_len: usize) -> WireCodecResult<&'a str> {
        if self.rem.len() < byte_len {
            return Err(WireCodecError::eof_bytes(byte_len, self.rem.len()));
        }
        if !self.rem.is_char_boundary(byte_len) {
            return Err(WireCodecError::InvalidData(
                "UTF-8 slice boundary falls mid-codepoint",
            ));
        }
        let (head, tail) = self.rem.split_at(byte_len);
        self.rem = tail;
        Ok(head)
    }

    #[inline(always)]
    fn scope_str<Sc, T, E, F>(&mut self, _scope: Sc, sub: &'a str, f: F) -> Result<T, E>
    where
        Sc: ScopeTarget,
        E: fmt::Display,
        F: FnOnce(&mut Self) -> Result<T, E>,
    {
        let mut child = Self::with_sub(self.root, sub);
        f(&mut child)
    }

    #[inline(always)]
    fn scope_str_indexed<Sc, T, E, F>(
        &mut self,
        _scope: Sc,
        _index: u32,
        sub: &'a str,
        f: F,
    ) -> Result<T, E>
    where
        Sc: ScopeTarget,
        E: fmt::Display,
        F: FnOnce(&mut Self) -> Result<T, E>,
    {
        let mut child = Self::with_sub(self.root, sub);
        f(&mut child)
    }

    #[inline(always)]
    fn scope_prefix<Sc, T, E, F>(
        &mut self,
        _scope: Sc,
        _index: Option<u32>,
        suffix: &'a str,
        f: F,
    ) -> Result<T, E>
    where
        Sc: ScopeTarget,
        E: fmt::Display,
        F: FnOnce(&mut Self) -> Result<T, E>,
    {
        f(&mut Self::with_sub(self.root, suffix))
    }

    #[inline(always)]
    fn record_str(&mut self, _field: FieldSpec, sub: &'a str) -> &'a str {
        sub
    }

    #[inline(always)]
    fn record_str_indexed(&mut self, _field: FieldSpec, _index: u32, sub: &'a str) -> &'a str {
        sub
    }

    #[inline(always)]
    fn try_map_token<'t, T, E, F>(
        &mut self,
        _field: FieldSpec,
        _source: &'a str,
        token: &'t str,
        parse: F,
    ) -> Result<T, E>
    where
        T: InspectLabel,
        E: fmt::Display,
        F: FnOnce(&'t str) -> Result<T, E>,
    {
        parse(token)
    }

    #[inline(always)]
    fn try_map_str_indexed<T, E, F>(
        &mut self,
        _field: FieldSpec,
        _index: u32,
        sub: &'a str,
        f: F,
    ) -> Result<T, E>
    where
        T: InspectLabel,
        E: fmt::Display,
        F: FnOnce(&'a str) -> Result<T, E>,
    {
        f(sub)
    }

    #[inline(always)]
    fn try_map_uint_str<T, E, F>(&mut self, _field: FieldSpec, sub: &'a str, f: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: fmt::Display,
        F: FnOnce(&'a str) -> Result<(u64, T), E>,
    {
        f(sub).map(|(_, v)| v)
    }

    #[inline(always)]
    fn try_map_uint_str_indexed<T, E, F>(
        &mut self,
        _field: FieldSpec,
        _index: u32,
        sub: &'a str,
        f: F,
    ) -> Result<T, E>
    where
        T: InspectLabel,
        E: fmt::Display,
        F: FnOnce(&'a str) -> Result<(u64, T), E>,
    {
        f(sub).map(|(_, v)| v)
    }

    #[inline(always)]
    fn try_map_int_str<T, E, F>(&mut self, _field: FieldSpec, sub: &'a str, f: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: fmt::Display,
        F: FnOnce(&'a str) -> Result<(i64, T), E>,
    {
        f(sub).map(|(_, v)| v)
    }

    #[inline(always)]
    fn try_map_float_str<T, E, F>(&mut self, _field: FieldSpec, sub: &'a str, f: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: fmt::Display,
        F: FnOnce(&'a str) -> Result<(f64, T), E>,
    {
        f(sub).map(|(_, v)| v)
    }
}

/// Traced UTF-8 text cursor (`TRACING = true`) building a byte-accurate [`SyntaxTree`].
#[derive(Debug)]
pub struct InspectTextReader<'a> {
    root: &'a str,
    rem: &'a str,
    builder: SyntaxTreeBuilder,
}

impl<'a> InspectTextReader<'a> {
    pub fn new_root(root_scope: ScopeSpec, text: &'a str) -> Self {
        Self {
            root: text,
            rem: text,
            builder: SyntaxTreeBuilder::with_root(root_scope, BitOrder::Msb0),
        }
    }

    #[inline]
    pub fn span_of(&self, sub: &str) -> BitSpan {
        match subslice_byte_range(self.root.as_bytes(), sub.as_bytes()) {
            Some(r) => BitSpan::from_byte_range(r.start, r.end),
            None => BitSpan::empty(BitPos::from_byte(self.current_offset()), BitOrder::Msb0),
        }
    }

    /// Pin a deferred validation failure to an already recorded descendant
    /// at its root-relative byte offset. The caller still returns the error
    /// on both cursor paths, including when the field was omitted by budget.
    pub fn invalidate_field_at(
        &mut self,
        field: FieldSpec,
        byte_offset: usize,
        error: &impl fmt::Display,
    ) {
        if let Ok(byte) = u32::try_from(byte_offset) {
            self.builder
                .invalidate_text_at(field, BitPos::new(byte, 0), error);
        }
    }

    pub fn finish<T, E: fmt::Display>(self, parsed: Result<T, E>) -> InspectReport<T, E> {
        let cur = self.current_offset();
        let max_child = self.builder.max_child_end_byte();
        let end_byte = if parsed.is_ok() {
            if cur == 0 {
                self.root.len()
            } else {
                cur.max(max_child)
            }
        } else {
            cur.max(max_child)
        };
        let eff_bits = end_byte.saturating_mul(8).min(u32::MAX as usize) as u32;
        self.builder
            .finish(BitPos::from_byte(end_byte), eff_bits, parsed)
    }

    fn run_scope<Sc, T, E, F>(
        &mut self,
        scope: Sc,
        index: Option<u32>,
        sub: &'a str,
        consumed_only: bool,
        f: F,
    ) -> Result<T, E>
    where
        Sc: ScopeTarget,
        E: fmt::Display,
        F: FnOnce(&mut Self) -> Result<T, E>,
    {
        let span = self.span_of(sub);
        let scope_id =
            self.builder
                .enter_scope(scope.scope_descriptor(), index, span.start, BitOrder::Msb0);
        let diags_before = self.builder.diagnostics_len();
        let saved_rem = self.rem;
        self.rem = sub;
        let res = f(self);
        let span = if consumed_only {
            self.span_of(&sub[..sub.len() - self.rem.len()])
        } else {
            span
        };
        self.rem = saved_rem;
        let failed = if let Err(ref err) = res {
            if self.builder.diagnostics_len() == diags_before {
                self.builder
                    .push_diagnostic(scope_id, span, err.to_string());
            }
            Some(self.builder.latest_child_failure_since(scope_id))
        } else {
            None
        };
        self.builder
            .exit_scope(scope_id, span.end, span.effective_bits, failed);
        res
    }

    fn map_typed_str<R, T, E, F, V>(
        &mut self,
        field: FieldSpec,
        index: Option<u32>,
        sub: &'a str,
        f: F,
        to_val: V,
    ) -> Result<T, E>
    where
        T: InspectLabel,
        E: fmt::Display,
        F: FnOnce(&'a str) -> Result<(R, T), E>,
        V: FnOnce(R) -> SyntaxValue,
    {
        let (raw, result) = match f(sub) {
            Ok((raw, value)) => (Some(to_val(raw)), Ok(value)),
            Err(err) => (None, Err(err)),
        };
        self.record_typed(field, index, sub, raw, &result);
        result
    }

    fn record_typed<T: InspectLabel, E: fmt::Display>(
        &mut self,
        field: FieldSpec,
        index: Option<u32>,
        sub: &str,
        raw: Option<SyntaxValue>,
        result: &Result<T, E>,
    ) {
        self.builder.record_mapped(
            field,
            index,
            self.span_of(sub),
            BitCoding::Text,
            raw.unwrap_or_else(|| SyntaxValue::Text(Cow::Owned(sub.to_owned()))),
            result,
        );
    }
}

impl<'a> TextCursor<'a> for InspectTextReader<'a> {
    const TRACING: bool = true;

    fn select_fields<T, E>(
        &mut self,
        read: impl FnOnce(&mut Self) -> Result<T, E>,
        select: impl FnOnce(&T) -> &'static [(FieldSpec, FieldSpec)],
    ) -> Result<T, E> {
        let first = self.builder.next_node_id();
        let parsed = read(self)?;
        if first != self.builder.next_node_id() {
            self.builder.select_fields_since(first, select(&parsed));
        }
        Ok(parsed)
    }

    #[inline]
    fn root_str(&self) -> &'a str {
        self.root
    }

    #[inline]
    fn remaining_str(&self) -> &'a str {
        self.rem
    }

    #[inline]
    fn current_offset(&self) -> usize {
        self.byte_offset_of(self.rem).unwrap_or(self.root.len())
    }

    fn next_line(&mut self) -> Option<&'a str> {
        if self.rem.is_empty() {
            return None;
        }
        match self.rem.find('\n') {
            Some(idx) => {
                let raw = &self.rem[..idx];
                self.rem = &self.rem[idx + 1..];
                Some(raw.strip_suffix('\r').unwrap_or(raw))
            }
            None => {
                let raw = self.rem;
                self.rem = &self.rem[self.rem.len()..];
                Some(raw.strip_suffix('\r').unwrap_or(raw))
            }
        }
    }

    fn skip_crlf(&mut self) {
        self.rem = self.rem.trim_start_matches(['\r', '\n']);
    }

    fn take_bytes(&mut self, byte_len: usize) -> WireCodecResult<&'a str> {
        if self.rem.len() < byte_len {
            return Err(WireCodecError::eof_bytes(byte_len, self.rem.len()));
        }
        if !self.rem.is_char_boundary(byte_len) {
            return Err(WireCodecError::InvalidData(
                "UTF-8 slice boundary falls mid-codepoint",
            ));
        }
        let (head, tail) = self.rem.split_at(byte_len);
        self.rem = tail;
        Ok(head)
    }

    fn scope_str<Sc, T, E, F>(&mut self, scope: Sc, sub: &'a str, f: F) -> Result<T, E>
    where
        Sc: ScopeTarget,
        E: fmt::Display,
        F: FnOnce(&mut Self) -> Result<T, E>,
    {
        self.run_scope(scope, None, sub, false, f)
    }

    fn scope_str_indexed<Sc, T, E, F>(
        &mut self,
        scope: Sc,
        index: u32,
        sub: &'a str,
        f: F,
    ) -> Result<T, E>
    where
        Sc: ScopeTarget,
        E: fmt::Display,
        F: FnOnce(&mut Self) -> Result<T, E>,
    {
        self.run_scope(scope, Some(index), sub, false, f)
    }

    fn scope_prefix<Sc, T, E, F>(
        &mut self,
        scope: Sc,
        index: Option<u32>,
        suffix: &'a str,
        f: F,
    ) -> Result<T, E>
    where
        Sc: ScopeTarget,
        E: fmt::Display,
        F: FnOnce(&mut Self) -> Result<T, E>,
    {
        self.run_scope(scope, index, suffix, true, f)
    }

    fn record_str(&mut self, field: FieldSpec, sub: &'a str) -> &'a str {
        let span = self.span_of(sub);
        self.builder.push_node(
            field.descriptor(),
            None,
            span,
            BitCoding::Text,
            SyntaxValue::Text(Cow::Owned(sub.to_owned())),
            None,
            NodeStatus::Ok,
        );
        sub
    }

    fn record_str_indexed(&mut self, field: FieldSpec, index: u32, sub: &'a str) -> &'a str {
        let span = self.span_of(sub);
        self.builder.push_node(
            field.descriptor(),
            Some(index),
            span,
            BitCoding::Text,
            SyntaxValue::Text(Cow::Owned(sub.to_owned())),
            None,
            NodeStatus::Ok,
        );
        sub
    }

    fn try_map_token<'t, T, E, F>(
        &mut self,
        field: FieldSpec,
        source: &'a str,
        token: &'t str,
        parse: F,
    ) -> Result<T, E>
    where
        T: InspectLabel,
        E: fmt::Display,
        F: FnOnce(&'t str) -> Result<T, E>,
    {
        self.map_typed_str(
            field,
            None,
            source,
            |_| parse(token).map(|v| (token, v)),
            |s| SyntaxValue::Text(Cow::Owned(s.to_owned())),
        )
    }

    fn try_map_str_indexed<T, E, F>(
        &mut self,
        field: FieldSpec,
        index: u32,
        sub: &'a str,
        f: F,
    ) -> Result<T, E>
    where
        T: InspectLabel,
        E: fmt::Display,
        F: FnOnce(&'a str) -> Result<T, E>,
    {
        self.map_typed_str(
            field,
            Some(index),
            sub,
            |s| f(s).map(|v| (s, v)),
            |s| SyntaxValue::Text(Cow::Owned(s.to_owned())),
        )
    }

    fn try_map_uint_str<T, E, F>(&mut self, field: FieldSpec, sub: &'a str, f: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: fmt::Display,
        F: FnOnce(&'a str) -> Result<(u64, T), E>,
    {
        self.map_typed_str(field, None, sub, f, SyntaxValue::UInt)
    }

    fn try_map_uint_str_indexed<T, E, F>(
        &mut self,
        field: FieldSpec,
        index: u32,
        sub: &'a str,
        f: F,
    ) -> Result<T, E>
    where
        T: InspectLabel,
        E: fmt::Display,
        F: FnOnce(&'a str) -> Result<(u64, T), E>,
    {
        self.map_typed_str(field, Some(index), sub, f, SyntaxValue::UInt)
    }

    fn try_map_int_str<T, E, F>(&mut self, field: FieldSpec, sub: &'a str, f: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: fmt::Display,
        F: FnOnce(&'a str) -> Result<(i64, T), E>,
    {
        self.map_typed_str(field, None, sub, f, SyntaxValue::Int)
    }

    fn try_map_float_str<T, E, F>(&mut self, field: FieldSpec, sub: &'a str, f: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: fmt::Display,
        F: FnOnce(&'a str) -> Result<(f64, T), E>,
    {
        self.map_typed_str(field, None, sub, f, SyntaxValue::Float)
    }

    fn computed<F>(&mut self, spec: ComputedSpec, f: F)
    where
        F: FnOnce() -> (SyntaxValue, Option<Cow<'static, str>>),
    {
        let pos = BitPos::from_byte(self.current_offset());
        let (value, meaning) = f();
        self.builder.push_node(
            spec.descriptor(),
            None,
            BitSpan::empty(pos, BitOrder::Msb0),
            BitCoding::Computed,
            value,
            meaning,
            NodeStatus::Ok,
        );
    }

    fn mount_subtree_here(&mut self, base_byte_offset: u32, subtree: SyntaxTree) {
        self.builder
            .mount_at_current_scope(base_byte_offset, 0, subtree);
    }

    fn attach_decoded_to_last(&mut self, label: &'static str, bytes: Bytes, tree: SyntaxTree) {
        self.builder.attach_to_last_node(label, bytes, tree);
    }

    #[inline]
    fn inspect_with_tracer<F>(&mut self, f: F)
    where
        F: FnOnce(&mut InspectTextReader<'a>),
    {
        f(self);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::WireSchema;

    #[derive(WireSchema)]
    #[wire(local, doc = "Timing entries in the test input.")]
    #[wire_scope(entry, local, doc = "One timing entry.")]
    #[wire_transient(duration, local, doc = "Duration of this entry.")]
    #[wire_transient(other, local, doc = "Unrelated timing field.")]
    struct Timing {}

    #[derive(WireSchema)]
    #[wire(local, doc = "An alternative declaration for a timing entry.")]
    #[wire_transient(duration, local, doc = "Duration under the selected variant.")]
    struct SelectedTiming {}

    #[test]
    fn field_selection_is_local_to_the_successful_read_even_if_output_is_clipped() {
        const FIELDS: &[(FieldSpec, FieldSpec)] =
            &[(Timing::F.duration, SelectedTiming::F.duration)];
        let input = "777";
        let mut plain = PlainTextReader::new(input);
        let first = plain.select_fields(
            |c| c.take_bytes(1),
            |_| panic!("the plain cursor must not run inspection logic"),
        );
        assert_eq!(first.unwrap(), "7");
        assert_eq!(plain.remaining_str(), "77");

        for (accepted, clipped) in [(false, false), (true, false), (true, true)] {
            let mut cursor = InspectTextReader::new_root(Timing::SCHEMA.root, input);
            let duration = Timing::F.duration;
            cursor.record_str_indexed(duration, 0, &input[..1]);
            let result = cursor.select_fields(
                |c| {
                    c.record_str_indexed(duration, 1, &input[1..2]);
                    if clipped {
                        c.builder.omit_output();
                    }
                    c.record_str_indexed(duration, 2, &input[2..]);
                    accepted.then_some(()).ok_or("invalid discriminator")
                },
                |_| {
                    assert!(accepted);
                    FIELDS
                },
            );
            assert_eq!(result.is_ok(), accepted);
            let report = cursor.finish(result);
            let tree = &report.tree;
            assert_eq!(tree.output_budget_exhausted, clipped);
            for (index, node) in tree.nodes[1..].iter().enumerate() {
                let expected = if accepted && index > 0 {
                    SelectedTiming::F.duration
                } else {
                    duration
                };
                assert_eq!(node.desc.key, expected.descriptor().key);
                assert_eq!(node.span.byte_range(), index..index + 1);
                assert_eq!(node.index, Some(index as u32));
            }
            assert_eq!(tree.nodes.len(), if clipped { 3 } else { 4 });
        }
    }

    #[test]
    fn decimal_conversion_runs_once_for_a_complete_token_even_when_clipped() {
        fn read<'a>(cursor: &mut impl TextCursor<'a>, expected: Option<u8>) -> TextFieldError {
            let root = cursor.root_str();
            let field = Timing::F.duration;
            cursor.take_bytes("·".len()).unwrap();
            let token = cursor.remaining_str();
            let mut seen = None;
            let result = cursor.map_decimal_byte_with_width(field, token, Some(2), |n| {
                assert_eq!(seen.replace(n), None);
                Err::<(), _>(TextFieldError::invalid(field, root, token))
            });
            assert_eq!(seen, expected);
            result.unwrap_err()
        }
        for (token, expected) in [
            ("03", Some(3)),
            ("3", None),
            ("256", None),
            ("PRIVATE", None),
        ] {
            let input = format!("·{token}");
            let mut plain = PlainTextReader::new(&input);
            let error = read(&mut plain, expected);
            assert_eq!(error.byte_offset, Some("·".len()));
            for clipped in [false, true] {
                let mut traced = InspectTextReader::new_root(Timing::SCHEMA.root, &input);
                if clipped {
                    traced.builder.omit_output();
                }
                let traced_error = read(&mut traced, expected);
                assert_eq!(traced_error.byte_offset, error.byte_offset);
                assert_eq!(traced_error.source, error.source);
                assert_eq!(plain.current_offset(), traced.current_offset());
                assert_eq!(plain.remaining_str(), traced.remaining_str());
                let report = traced.finish(Err::<(), _>(traced_error));
                assert_eq!(report.tree.output_budget_exhausted, clipped);
                assert_eq!(report.tree.diagnostics.len(), 1);
                assert!(!report.tree.diagnostics[0].message.contains("PRIVATE"));
            }
        }
    }

    #[test]
    fn indexed_redacted_tokens_preserve_positions_without_exposing_values_or_errors() {
        fn read<'a>(c: &mut impl TextCursor<'a>) -> Result<(), &'a str> {
            let (left, right) = c.remaining_str().split_once('·').unwrap();
            c.try_map_redacted_str(Timing::F.other, left, |_| Ok(()))?;
            c.try_map_redacted_str_indexed(Timing::F.duration, 0, right, Err)
        }
        let input = "PRIVATE·PRIVATE";
        let mut plain = PlainTextReader::new(input);
        let mut traced = InspectTextReader::new_root(Timing::SCHEMA.root, input);
        let result = read(&mut traced);
        assert_eq!(read(&mut plain), result);
        assert_eq!(plain.current_offset(), traced.current_offset());
        let report = traced.finish(result);
        assert_eq!(report.parsed, Err("PRIVATE"));
        let first = report.tree.find_by_path("other").unwrap();
        assert_eq!(first.span.byte_range(), 0.."PRIVATE".len());
        let second = report.tree.find_by_path("duration[0]").unwrap();
        assert_eq!(second.span.byte_range(), "PRIVATE·".len()..input.len());
        assert_eq!(second.status, NodeStatus::Invalid);
        assert_eq!(report.tree.diagnostics[0].node_id, second.id);
        assert!(!format!("{:?}", report.tree).contains("PRIVATE"));
    }

    #[test]
    fn deferred_error_reaches_only_the_matching_descendant_and_survives_clipping() {
        let input = "2·2";
        let f = Timing::F;
        for clipped in [false, true] {
            let mut cursor = InspectTextReader::new_root(Timing::SCHEMA.root, input);
            for (i, token) in input.split('·').enumerate() {
                if clipped && i == 1 {
                    cursor.builder.omit_output();
                }
                cursor
                    .scope_str_indexed(f.entry, i as u32, token, |c| {
                        c.record_str(f.duration, token);
                        Ok::<_, &'static str>(())
                    })
                    .unwrap();
            }
            let offset = "2·".len();
            cursor.invalidate_field_at(f.other, offset, &"wrong field");
            cursor.invalidate_field_at(f.duration, offset, &"timing conflict");
            cursor.invalidate_field_at(f.duration, offset, &"duplicate");
            let report = cursor.finish(Err::<(), _>("timing conflict"));
            assert_eq!(report.parsed, Err("timing conflict"));
            assert_eq!(report.tree.output_budget_exhausted, clipped);
            assert_eq!(
                report
                    .tree
                    .find_by_path("entry[0].duration")
                    .unwrap()
                    .status,
                NodeStatus::Ok
            );
            assert_eq!(report.tree.diagnostics.len(), 1);
            if clipped {
                assert!(report.tree.find_by_path("entry[1]").is_none());
                assert!(report.tree.diagnostics[0].message.contains("budget"));
            } else {
                let field = report.tree.find_by_path("entry[1].duration").unwrap();
                assert_eq!(field.status, NodeStatus::Invalid);
                assert_eq!(
                    report.tree.find_by_path("entry[1]").unwrap().status,
                    NodeStatus::Invalid
                );
                assert_eq!(report.tree.diagnostics[0].node_id, field.id);
                assert_eq!(
                    report.tree.diagnostics[0].span.byte_range(),
                    offset..input.len()
                );
                assert_eq!(report.tree.diagnostics[0].message, "timing conflict");
            }
        }
    }
}
