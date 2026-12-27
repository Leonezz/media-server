//! HTTP/3 critical streams and per-connection WebTransport negotiation.

use moq_quinn_proto::{Side, StreamId};
use tokio_util::bytes::BytesMut;

use moq_formats::webtransport::{
    H3_FRAME_WEBTRANSPORT_BI_STREAM, H3_SETTING_ENABLE_CONNECT_PROTOCOL,
    H3_SETTING_ENABLE_WEBTRANSPORT_DRAFT02, H3_SETTING_H3_DATAGRAM,
    H3_SETTING_MAX_FIELD_SECTION_SIZE, H3_SETTING_WT_ENABLED, H3_SETTING_WT_MAX_SESSIONS_DRAFT07,
    H3Frame, H3UniStreamType, MAX_FIELD_SECTION_SIZE, WebTransportVersion,
    error_code::{
        H3_CLOSED_CRITICAL_STREAM, H3_EXCESSIVE_LOAD, H3_FRAME_ERROR, H3_FRAME_UNEXPECTED,
        H3_ID_ERROR, H3_MISSING_SETTINGS, H3_REQUEST_REJECTED, H3_SETTINGS_ERROR,
        H3_STREAM_CREATION_ERROR, WT_REQUIREMENTS_NOT_MET,
    },
};
use wire_codec::ByteReader;

use super::{FramingResult, MAX_H3_BUFFER, MoqFormatError, UnderlayPoll, WebTransport, invalid};

#[derive(Default)]
pub(super) struct PeerControl {
    control: Option<StreamId>,
    encoder: Option<StreamId>,
    decoder: Option<StreamId>,
    rx: BytesMut,
    pub(super) settings: Option<PeerSettings>,
    goaway: Option<u64>,
}

pub(super) struct PeerSettings {
    pub(super) version: WebTransportVersion,
    pub(super) max_field_section_size: u64,
}

impl PeerSettings {
    fn validate(local: Side, pairs: &[(u64, u64)]) -> FramingResult<Self> {
        // The wire decoder rejects duplicate IDs, HTTP/2 reservations and
        // illegal values before we evaluate extension-specific requirements.
        let setting = |id| pairs.iter().find_map(|&(k, v)| (k == id).then_some(v));
        let require = |id| match setting(id) {
            Some(1) => Ok(()),
            value => Err((
                WT_REQUIREMENTS_NOT_MET,
                MoqFormatError::RequiredWebTransportSetting {
                    id,
                    advertised: value.is_some(),
                },
            )),
        };
        require(H3_SETTING_H3_DATAGRAM)?;
        // §7.1 selects the highest common version. The Rust client only
        // speaks -17. An explicit -17 offer commits the peer to its rules,
        // even when it also advertises a browser profile.
        let version = if local == Side::Client || setting(H3_SETTING_WT_ENABLED) == Some(1) {
            require(H3_SETTING_WT_ENABLED)?;
            if local == Side::Client {
                require(H3_SETTING_ENABLE_CONNECT_PROTOCOL)?;
            }
            WebTransportVersion::Draft17
        } else if setting(H3_SETTING_WT_MAX_SESSIONS_DRAFT07).is_some_and(|n| n > 0) {
            WebTransportVersion::Draft07
        } else if setting(H3_SETTING_ENABLE_WEBTRANSPORT_DRAFT02) == Some(1) {
            WebTransportVersion::Draft02
        } else {
            return Err((
                WT_REQUIREMENTS_NOT_MET,
                MoqFormatError::RequiredWebTransportSetting {
                    id: H3_SETTING_WT_ENABLED,
                    advertised: setting(H3_SETTING_WT_ENABLED).is_some(),
                },
            ));
        };
        Ok(Self {
            version,
            max_field_section_size: setting(H3_SETTING_MAX_FIELD_SECTION_SIZE)
                .unwrap_or(MAX_FIELD_SECTION_SIZE),
        })
    }
}

impl PeerControl {
    pub(super) fn critical(&self, id: StreamId) -> bool {
        [self.control, self.encoder, self.decoder].contains(&Some(id))
    }

    pub(super) fn register(&mut self, id: StreamId, kind: H3UniStreamType) -> FramingResult<()> {
        let slot = match kind {
            H3UniStreamType::Control => &mut self.control,
            H3UniStreamType::QpackEncoder => &mut self.encoder,
            H3UniStreamType::QpackDecoder => &mut self.decoder,
            _ => {
                return Err(invalid(
                    H3_STREAM_CREATION_ERROR,
                    "invalid critical stream type",
                ));
            }
        };
        if slot.is_some() {
            return Err(invalid(
                H3_STREAM_CREATION_ERROR,
                "duplicate HTTP/3 critical stream",
            ));
        }
        *slot = Some(id);
        Ok(())
    }

    fn drain(&mut self, local: Side) -> FramingResult<()> {
        while let Some(ty) = ByteReader::from_slice(&self.rx).try_read_quic_varint() {
            if ty == H3_FRAME_WEBTRANSPORT_BI_STREAM || H3Frame::is_reserved_type(ty) {
                return Err(invalid(
                    H3_FRAME_UNEXPECTED,
                    "invalid HTTP/3 control frame type",
                ));
            }
            if self.settings.is_none() && ty != H3Frame::TYPE_SETTINGS {
                return Err(invalid(
                    H3_MISSING_SETTINGS,
                    "HTTP/3 SETTINGS must be first",
                ));
            }
            if (self.settings.is_some() && ty == H3Frame::TYPE_SETTINGS)
                || matches!(
                    ty,
                    H3Frame::TYPE_DATA | H3Frame::TYPE_HEADERS | H3Frame::TYPE_PUSH_PROMISE
                )
                || (ty == H3Frame::TYPE_MAX_PUSH_ID && local == Side::Client)
            {
                return Err(invalid(
                    H3_FRAME_UNEXPECTED,
                    "unexpected HTTP/3 control frame",
                ));
            }
            let code = if ty == H3Frame::TYPE_SETTINGS {
                H3_SETTINGS_ERROR
            } else {
                H3_FRAME_ERROR
            };
            let Some(frame) =
                H3Frame::try_decode_bounded(&mut self.rx, MAX_H3_BUFFER).map_err(|e| (code, e))?
            else {
                break;
            };
            match frame {
                H3Frame::Settings(pairs) => {
                    self.settings = Some(PeerSettings::validate(local, &pairs)?)
                }
                H3Frame::Goaway(id) => {
                    if (local == Side::Client && !id.is_multiple_of(4))
                        || self.goaway.is_some_and(|previous| id > previous)
                    {
                        return Err(invalid(H3_ID_ERROR, "invalid HTTP/3 GOAWAY ID"));
                    }
                    self.goaway = Some(id);
                }
                H3Frame::Unknown { .. } => {}
                H3Frame::Headers(_) | H3Frame::Data(_) => {
                    return Err(invalid(
                        H3_FRAME_UNEXPECTED,
                        "unexpected HTTP/3 control frame",
                    ));
                }
            }
        }
        Ok(())
    }
}

impl WebTransport {
    pub(super) fn critical_data(
        &mut self,
        id: StreamId,
        data: &[u8],
        fin: bool,
        poll: &mut UnderlayPoll,
    ) -> FramingResult<()> {
        if fin {
            return Err(invalid(
                H3_CLOSED_CRITICAL_STREAM,
                "HTTP/3 critical stream closed",
            ));
        }
        if self.control.control != Some(id) {
            // This endpoint uses only static QPACK entries. Keep critical
            // stream ownership without queuing any dynamic-table state.
            return Ok(());
        }
        if self.control.rx.len().saturating_add(data.len()) > MAX_H3_BUFFER {
            return Err(invalid(H3_EXCESSIVE_LOAD, "HTTP/3 control buffer limit"));
        }
        self.control.rx.extend_from_slice(data);
        let awaiting = self.control.settings.is_none();
        self.control.drain(self.endpoint.side())?;
        if let Some(goaway) = self.control.goaway
            && self.endpoint.side() == Side::Client
            && self.connect.active().is_none()
            && self
                .connect
                .stream()
                .is_none_or(|id| u64::from(id) >= goaway)
        {
            return Err(invalid(H3_REQUEST_REJECTED, "HTTP/3 GOAWAY before CONNECT"));
        }
        if awaiting && self.control.settings.is_some() {
            self.settings_received(poll)?;
        }
        Ok(())
    }
}
