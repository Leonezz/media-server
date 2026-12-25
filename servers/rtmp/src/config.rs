pub use rtmp_formats::protocol_control::ChunkSize;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct RtmpSessionConfig {
    #[serde(with = "chunk_size")]
    pub chunk_size: ChunkSize,
    pub write_timeout_ms: u64,
    pub read_timeout_ms: u64,
}

// Keep the configuration scalar on the wire without adding a serde
// dependency to the format crate.
mod chunk_size {
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    use super::ChunkSize;

    pub fn serialize<S: Serializer>(value: &ChunkSize, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u32(value.get())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<ChunkSize, D::Error> {
        ChunkSize::try_from(u32::deserialize(deserializer)?).map_err(D::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::{
        Deserialize,
        de::value::{Error, MapDeserializer},
    };

    fn decode(size: u32) -> Result<RtmpSessionConfig, Error> {
        let fields = [
            ("chunk_size", size),
            ("write_timeout_ms", 5_000),
            ("read_timeout_ms", 10_000),
        ];
        RtmpSessionConfig::deserialize(MapDeserializer::new(fields.into_iter()))
    }

    #[test]
    fn chunk_size_is_checked_before_a_session_can_be_created() {
        for value in [1, 0xff_ffff, 0x100_0000, 0x7fff_ffff] {
            assert_eq!(decode(value).unwrap().chunk_size.get(), value);
        }
        for value in [0, 0x8000_0000, u32::MAX] {
            assert!(decode(value).is_err(), "raw configuration accepted {value}");
        }
    }
}
