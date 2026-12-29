//! MOQT §8.9. The containing option or parameter bounds the token value.
use bytes::{Buf, Bytes};
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode, WireInspect,
    WireSchema,
};

use crate::errors::{MoqFormatError, MoqFormatResult};
use crate::transport::kvp::GREASE_START;

wire_codec::value_table! {
    AliasOperation, "moqt.23.token_alias", media_standards::MOQT_23, "16.5",
    [
        (Exact(AuthToken::DELETE), Assigned, "DELETE", "Removes a cached token alias."),
        (Exact(AuthToken::REGISTER), Assigned, "REGISTER", "Binds a token value to a session alias."),
        (Exact(AuthToken::USE_ALIAS), Assigned, "USE_ALIAS", "References a cached token by alias."),
        (Exact(AuthToken::USE_VALUE), Assigned, "USE_VALUE", "Supplies a token without caching it."),
    ]
}

wire_codec::value_table! {
    TokenType, "moqt.23.token_type", media_standards::MOQT_23, "16.6",
    [
        (Exact(0), Reserved, "Reserved", "The client and receiver negotiate this unregistered token type out of band."),
        (Exact(GREASE_START), Reserved, "Reserved", "First reserved grease identifier."),
    ]
}

#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "auth_token", spec = media_standards::MOQT_23, syntax = "8.9")]
#[wire_transient(alias_type, values = AliasOperation, doc = "Token cache operation discriminator.")]
pub enum AuthToken {
    Delete {
        alias: u64,
    },
    Register {
        alias: u64,
        token_type: u64,
        token_value: Bytes,
    },
    UseAlias {
        alias: u64,
    },
    UseValue {
        token_type: u64,
        token_value: Bytes,
    },
}

impl std::fmt::Debug for AuthToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AuthToken([redacted])")
    }
}

// A reference and a token can be carried independently or together (REGISTER).
#[derive(WireSchema)]
#[wire(name = "token_reference", spec = media_standards::MOQT_23, syntax = "8.9")]
struct TokenReference {
    /// Session-scoped index used to register, reference or delete a token.
    #[wire(domain = Identifier)]
    alias: u64,
}

#[derive(WireSchema)]
#[wire(name = "token_value", spec = media_standards::MOQT_23, syntax = "8.9")]
struct TokenValue {
    /// Zero indicates an unregistered type negotiated out of band. The sequence 0x9d + 0x7f × N is reserved for greasing.
    #[wire(values = TokenType)]
    token_type: u64,
    /// Credential octets compared as a whole with the token type for uniqueness after alias resolution.
    #[wire(domain = Bytes)]
    token_value: Bytes,
}

impl AuthToken {
    const DELETE: u64 = 0x0;
    const REGISTER: u64 = 0x1;
    const USE_ALIAS: u64 = 0x2;
    const USE_VALUE: u64 = 0x3;

    const fn operation(&self) -> u64 {
        match self {
            Self::Delete { .. } => Self::DELETE,
            Self::Register { .. } => Self::REGISTER,
            Self::UseAlias { .. } => Self::USE_ALIAS,
            Self::UseValue { .. } => Self::USE_VALUE,
        }
    }
}

impl WireInspect for AuthToken {
    type Error = MoqFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> MoqFormatResult<Self> {
        let op = c
            .try_map_vi64(Self::F.alias_type, |op| match op {
                Self::DELETE | Self::REGISTER | Self::USE_ALIAS | Self::USE_VALUE => Ok(op),
                _ => Err(MoqFormatError::MalformedAuthToken(
                    "unknown alias type".into(),
                )),
            })
            .map_err(|error| match error {
                MoqFormatError::Wire(_) => {
                    MoqFormatError::MalformedAuthToken("missing alias type".into())
                }
                other => other,
            })?;
        let reference = |c: &mut C| -> MoqFormatResult<TokenReference> {
            let alias = c
                .vi64(TokenReference::F.alias)
                .map_err(|_| MoqFormatError::MalformedAuthToken("missing alias".into()))?;
            Ok(TokenReference { alias })
        };
        let value = |c: &mut C| -> MoqFormatResult<TokenValue> {
            let token_type = c
                .vi64(TokenValue::F.token_type)
                .map_err(|_| MoqFormatError::MalformedAuthToken("missing token type".into()))?;
            let token_value = c.remaining_bytes(TokenValue::F.token_value);
            Ok(TokenValue {
                token_type,
                token_value,
            })
        };
        let token = match op {
            Self::DELETE => Self::Delete {
                alias: reference(c)?.alias,
            },
            Self::USE_ALIAS => Self::UseAlias {
                alias: reference(c)?.alias,
            },
            Self::REGISTER => {
                let TokenReference { alias } = reference(c)?;
                let TokenValue {
                    token_type,
                    token_value,
                } = value(c)?;
                Self::Register {
                    alias,
                    token_type,
                    token_value,
                }
            }
            Self::USE_VALUE => {
                let TokenValue {
                    token_type,
                    token_value,
                } = value(c)?;
                Self::UseValue {
                    token_type,
                    token_value,
                }
            }
            _ => unreachable!("operation checked at its wire field"),
        };
        if c.has_remaining() {
            return Err(MoqFormatError::MalformedAuthToken(
                "unexpected alias payload".into(),
            ));
        }
        Ok(token)
    }
}

impl WireDecode for AuthToken {
    type Error = MoqFormatError;
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> MoqFormatResult<Self> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for AuthToken {
    type Error = MoqFormatError;
    fn encode(&self, writer: &mut ByteWriter<'_>) -> MoqFormatResult<()> {
        writer.write_vi64(self.operation());
        if let Self::Delete { alias } | Self::UseAlias { alias } | Self::Register { alias, .. } =
            self
        {
            writer.write_vi64(*alias);
        }
        if let Self::Register {
            token_type,
            token_value,
            ..
        }
        | Self::UseValue {
            token_type,
            token_value,
        } = self
        {
            writer.write_vi64(*token_type);
            writer.write_slice(token_value);
        }
        Ok(())
    }
}
