use std::marker::PhantomData;

use bytes::{Buf, Bytes, BytesMut};
#[cfg(feature = "framed")]
use tokio_util::codec::{Decoder, Encoder};

use crate::{
    bit_reader::BitRead, bit_writer::BitWrite, byte_reader::ByteReader, byte_writer::ByteWriter,
    errors::WireCodecError,
};

/// Default maximum permitted frame size for [`FramedWireCodec`] (16 MiB).
pub const DEFAULT_MAX_WIRE_FRAME_LEN: usize = 16 * 1024 * 1024;

/// Decode a complete bounded binary structure from a [`ByteReader`].
pub trait WireDecode: Sized {
    type Error;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error>;

    /// Consume one value and return the unconsumed suffix.
    fn decode_prefix<B: Buf + Clone>(input: B) -> Result<(Self, B), Self::Error> {
        let mut reader = ByteReader::new(input);
        let value = Self::decode(&mut reader)?;
        Ok((value, reader.into_inner()))
    }

    /// Decode exactly one value within an established record boundary.
    fn decode_exact<B: Buf + Clone>(input: B) -> Result<Self, Self::Error>
    where
        Self::Error: From<WireCodecError>,
    {
        let (value, suffix) = Self::decode_prefix(input)?;
        if suffix.has_remaining() {
            return Err(WireCodecError::TrailingBytes(suffix.remaining()).into());
        }
        Ok(value)
    }
}

/// Decode a binary structure that depends on external read/state context `Ctx`.
pub trait WireDecodeWith<Ctx>: Sized {
    type Error;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        ctx: Ctx,
    ) -> Result<Self, Self::Error>;

    /// Consume one value and return the unconsumed suffix.
    fn decode_with_prefix<B: Buf + Clone>(input: B, ctx: Ctx) -> Result<(Self, B), Self::Error> {
        let mut reader = ByteReader::new(input);
        let value = Self::decode_with(&mut reader, ctx)?;
        Ok((value, reader.into_inner()))
    }

    /// Decode exactly one value within an established record boundary.
    fn decode_with_exact<B: Buf + Clone>(input: B, ctx: Ctx) -> Result<Self, Self::Error>
    where
        Self::Error: From<WireCodecError>,
    {
        let (value, suffix) = Self::decode_with_prefix(input, ctx)?;
        if suffix.has_remaining() {
            return Err(WireCodecError::TrailingBytes(suffix.remaining()).into());
        }
        Ok(value)
    }
}

/// Single-pass binary encoding into a [`ByteWriter`].
pub trait WireEncode {
    type Error;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error>;

    /// Optional capacity hint for `BytesMut::with_capacity` (never required for correctness).
    #[inline]
    fn encoded_size_hint(&self) -> usize {
        0
    }

    fn encode_to_bytes(&self) -> Result<Bytes, Self::Error> {
        let mut buf =
            BytesMut::with_capacity(self.encoded_size_hint().min(DEFAULT_MAX_WIRE_FRAME_LEN));
        self.encode(&mut ByteWriter::new(&mut buf))?;
        Ok(buf.freeze())
    }

    fn encode_to_vec(&self) -> Result<Vec<u8>, Self::Error> {
        Ok(self.encode_to_bytes()?.into())
    }
}

/// Single-pass contextual binary encoding into a [`ByteWriter`].
pub trait WireEncodeWith<Ctx> {
    type Error;

    fn encode_with(&self, writer: &mut ByteWriter<'_>, ctx: Ctx) -> Result<(), Self::Error>;

    #[inline]
    fn encoded_size_hint_with(&self, _ctx: &Ctx) -> usize {
        0
    }

    fn encode_with_to_bytes(&self, ctx: Ctx) -> Result<Bytes, Self::Error> {
        let mut buf = BytesMut::with_capacity(
            self.encoded_size_hint_with(&ctx)
                .min(DEFAULT_MAX_WIRE_FRAME_LEN),
        );
        self.encode_with(&mut ByteWriter::new(&mut buf), ctx)?;
        Ok(buf.freeze())
    }
}

/// Self-delimiting wire frame whose byte length can be non-destructively peeked on a stream
/// (enabling a single [`WireDecode`] + [`WireEncode`] implementation to serve both UDP datagrams
/// and TCP byte streams via [`FramedWireCodec`]).
pub trait WireFrame: WireDecode {
    /// Inspect `buf` without mutating any cursor:
    /// - Return `Ok(None)` if fewer bytes than the length header are buffered.
    /// - Return `Ok(Some(total_frame_len))` once the full frame byte length is known.
    fn peek_frame_len(buf: &[u8]) -> Result<Option<usize>, Self::Error>;
}

/// Bounded incremental framing. The optional framed feature adds Tokio adapters.
#[derive(Debug)]
pub struct FramedWireCodec<T> {
    max_frame_len: usize,
    _marker: PhantomData<fn() -> T>,
}

impl<T> Clone for FramedWireCodec<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for FramedWireCodec<T> {}

impl<T> Default for FramedWireCodec<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> FramedWireCodec<T> {
    #[inline]
    pub const fn new() -> Self {
        Self {
            max_frame_len: DEFAULT_MAX_WIRE_FRAME_LEN,
            _marker: PhantomData,
        }
    }

    #[inline]
    pub const fn with_max_frame_len(max_frame_len: usize) -> Self {
        Self {
            max_frame_len,
            _marker: PhantomData,
        }
    }

    #[inline]
    pub const fn max_frame_len(&self) -> usize {
        self.max_frame_len
    }
}

impl<T: WireFrame> FramedWireCodec<T>
where
    T::Error: From<WireCodecError>,
{
    /// Wait for a complete record, rejecting over-limit lengths before reserving.
    pub fn decode_frame(&self, src: &mut BytesMut) -> Result<Option<T>, T::Error> {
        if src.is_empty() {
            return Ok(None);
        }
        let Some(frame_len) = T::peek_frame_len(&src[..])? else {
            if src.len() >= self.max_frame_len {
                return Err(WireCodecError::LengthOverflow {
                    value: src.len(),
                    max: self.max_frame_len,
                }
                .into());
            }
            return Ok(None);
        };
        if frame_len == 0 || frame_len > self.max_frame_len {
            return Err(WireCodecError::LengthOverflow {
                value: frame_len,
                max: self.max_frame_len,
            }
            .into());
        }
        if src.len() < frame_len {
            src.reserve(frame_len - src.len());
            return Ok(None);
        }
        let frame_bytes = src.split_to(frame_len).freeze();
        T::decode_exact(frame_bytes).map(Some)
    }
}

impl<T: WireEncode> FramedWireCodec<T>
where
    T::Error: From<WireCodecError>,
{
    /// Append one complete frame or restore the existing prefix on failure.
    pub fn encode_frame(&self, item: &T, dst: &mut BytesMut) -> Result<(), T::Error> {
        dst.reserve(item.encoded_size_hint().min(self.max_frame_len));
        ByteWriter::new(dst).transaction(|writer| {
            let start = writer.len();
            item.encode(writer)?;
            let value = writer.len() - start;
            if value == 0 || value > self.max_frame_len {
                return Err(WireCodecError::LengthOverflow {
                    value,
                    max: self.max_frame_len,
                }
                .into());
            }
            Ok(())
        })
    }
}

#[cfg(feature = "framed")]
impl<T> Decoder for FramedWireCodec<T>
where
    T: WireFrame,
    <T as WireDecode>::Error: From<std::io::Error> + From<WireCodecError>,
{
    type Item = T;
    type Error = <T as WireDecode>::Error;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        self.decode_frame(src)
    }
}

#[cfg(feature = "framed")]
impl<T> Encoder<T> for FramedWireCodec<T>
where
    T: WireEncode,
    T::Error: From<std::io::Error> + From<WireCodecError>,
{
    type Error = T::Error;

    fn encode(&mut self, item: T, dst: &mut BytesMut) -> Result<(), Self::Error> {
        self.encode(&item, dst)
    }
}

#[cfg(feature = "framed")]
impl<'a, T> Encoder<&'a T> for FramedWireCodec<T>
where
    T: WireEncode,
    T::Error: From<std::io::Error> + From<WireCodecError>,
{
    type Error = T::Error;

    fn encode(&mut self, item: &'a T, dst: &mut BytesMut) -> Result<(), Self::Error> {
        self.encode_frame(item, dst)
    }
}

// --- Bit-Level Codec Contracts ---

pub trait BitDecode: Sized {
    type Error;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error>;
}

pub trait BitDecodeWith<Ctx>: Sized {
    type Error;

    fn decode_bits_with<R: BitRead + ?Sized>(reader: &mut R, ctx: Ctx)
    -> Result<Self, Self::Error>;
}

pub trait BitEncode {
    type Error;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error>;
}

pub trait BitEncodeWith<Ctx> {
    type Error;

    fn encode_bits_with<W: BitWrite + ?Sized>(
        &self,
        writer: &mut W,
        ctx: Ctx,
    ) -> Result<(), Self::Error>;
}
