use std::{
    io,
    sync::{Arc, Mutex},
    time::Duration,
};

use ::http::{StatusCode, header};
use client_utils::{
    http::{
        DefaultHttpBackend, HttpClient, HttpClientBackend, HttpClientConfig, HttpClientConnection,
        HttpMethod,
    },
    tap::NoopTap,
};
use cluster_types::{NodeReport, REPORT_LIMIT, node::ServerInfo};
use iana_formats::media_types::mime_matches;
use tokio::time::timeout;
use tokio_util::bytes::Bytes;
use url::Url;
use uuid::Uuid;
use yams_diagnostics::ResultExt;

use crate::AgentError;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(3);
const INFO_LIMIT: usize = 128 * 1024;
const JSON: &str = "application/json";
const SSE: &str = "text/event-stream";
pub(super) const PAYLOAD_TOO_LARGE: u16 = StatusCode::PAYLOAD_TOO_LARGE.as_u16();

pub(super) type Connection = <DefaultHttpBackend as HttpClientBackend>::Connection<NoopTap>;

pub(super) struct Endpoint {
    origin: Url,
    client: HttpClient,
}

impl Endpoint {
    pub(super) fn try_new(raw: &str) -> Result<Self, AgentError> {
        let origin = Url::parse(raw)?;
        if origin.path() != "/" || origin.query().is_some() || origin.port() == Some(0) {
            return Err(AgentError::Origin);
        }
        // CredentialScope validates scheme, userinfo, fragments and subsequent targets.
        let client = HttpClient::new(
            HttpClientConfig {
                max_redirects: 0,
                connect_timeout: REQUEST_TIMEOUT,
                ..Default::default()
            },
            &origin,
        )?;
        Ok(Self { origin, client })
    }

    async fn get(&self, path: &str, mime: &str) -> Result<Connection, AgentError> {
        let (_, head, body) = self
            .client
            .execute_with_tap(
                &self.origin.join(path)?,
                HttpMethod::Get,
                vec![(header::ACCEPT.as_str().into(), mime.into())],
                Bytes::new(),
                Arc::new(Mutex::new(NoopTap)),
            )
            .await?;
        if head.status != StatusCode::OK.as_u16() {
            return Err(AgentError::Status(head.status));
        }
        let mut types = head.header_values(header::CONTENT_TYPE.as_str());
        if !matches!((types.next(), types.next()), (Some(value), None) if mime_matches(value, mime))
        {
            return Err(AgentError::ContentType);
        }
        Ok(body)
    }

    pub(super) async fn info(&self) -> Result<ServerInfo, AgentError> {
        let mut response = self.get("/rest/v1/server-info", JSON).await?;
        Ok(serde_json::from_slice(
            &response.collect_body(INFO_LIMIT).await?,
        )?)
    }

    pub(super) async fn watch(&self) -> Result<Connection, AgentError> {
        self.get("/rest/v1/node/watch", SSE).await
    }

    pub(super) async fn report(&self, id: Uuid, report: NodeReport) -> Result<(), AgentError> {
        let mut body = ReportBody::default();
        serde_json::to_writer(&mut body, &report).at(AgentError::Encode)?;
        let target = self.origin.join(&format!("/v1/nodes/{id}"))?;
        let (_, head, _) = timeout(
            REQUEST_TIMEOUT,
            self.client.execute_with_tap(
                &target,
                HttpMethod::Put,
                vec![(header::CONTENT_TYPE.as_str().into(), JSON.into())],
                Bytes::from(body.0),
                Arc::new(Mutex::new(NoopTap)),
            ),
        )
        .await??;
        if head.status != StatusCode::NO_CONTENT.as_u16() {
            return Err(AgentError::Status(head.status));
        }
        Ok(())
    }
}

// The row limit bounds the directory. Escaped names can still exceed the
// scheduler's byte budget; stop serialization before issuing any request.
#[derive(Default)]
struct ReportBody(Vec<u8>);

impl io::Write for ReportBody {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > REPORT_LIMIT - self.0.len() {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
