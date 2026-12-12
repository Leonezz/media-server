use super::RtspMiddleware;
use crate::SERVER_AGENT;
use rtsp_formats::header::RtspHeader;

#[derive(Debug)]
pub struct ResponseHeaderAppender;

impl RtspMiddleware for ResponseHeaderAppender {
    fn pre_response(
        &mut self,
        request: &rtsp_formats::request::RtspRequest,
        mut response: rtsp_formats::response::RtspResponse,
    ) -> crate::errors::RtspServerResult<rtsp_formats::response::RtspResponse> {
        let cseq = request.headers().cseq().unwrap_or(0);
        response.set_header(RtspHeader::CSeq, cseq.to_string())?;
        response.set_header(RtspHeader::Server, SERVER_AGENT)?;
        response.set_header(RtspHeader::Date, chrono::Utc::now().to_rfc2822())?;
        response.set_version(request.version().clone())?;
        Ok(response)
    }
}
