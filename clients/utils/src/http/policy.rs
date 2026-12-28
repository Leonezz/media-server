use tokio_util::bytes::Bytes;
use url::{Origin, Url};
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::{
    auth::WwwAuthenticateChallenge,
    errors::{ClientUtilsError, ClientUtilsResult},
};

use super::{HttpClientConfig, HttpEndpoint, HttpMethod, HttpRequest, HttpResponseHead};

/// Authorization and permission to submit media or control requests are both
/// pinned to the original HTTP origin. A response cannot extend this scope.
#[derive(Clone, Debug)]
pub struct CredentialScope(Origin);

impl CredentialScope {
    pub(super) fn new(initial: &Url) -> ClientUtilsResult<Self> {
        let scope = Self(initial.origin());
        scope.validate(initial)?;
        Ok(scope)
    }

    fn validate(&self, url: &Url) -> ClientUtilsResult<()> {
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
            || url.origin() != self.0
        {
            return Err(ClientUtilsError::InvalidUrl(
                "HTTP target is outside the authorized scope".into(),
            ));
        }
        Ok(())
    }

    /// Resolve a Location or Link against the effective response URL. Validate
    /// the base and result before they can be used for any I/O or cleanup.
    pub fn resolve(&self, base: &Url, reference: &str) -> ClientUtilsResult<Url> {
        self.validate(base)?;
        if reference.trim().is_empty() {
            return Err(ClientUtilsError::InvalidUrl("empty HTTP reference".into()));
        }
        let url = base.join(reference)?;
        self.validate(&url)?;
        Ok(url)
    }
}

pub(super) enum Next {
    Finish,
    Retry { reuse: bool },
}

/// Per-exchange redirect and credential policy, independent of backend and socket state.
pub(super) struct RequestPolicy<'a> {
    config: &'a HttpClientConfig,
    scope: &'a CredentialScope,
    pub(super) url: Url,
    pub(super) endpoint: HttpEndpoint,
    method: HttpMethod,
    extra_headers: Vec<(String, String)>,
    body: Bytes,
    redirects: usize,
    auth_retried: bool,
    basic: Option<String>,
    digest: Option<String>,
}

impl<'a> RequestPolicy<'a> {
    pub(super) fn new(
        config: &'a HttpClientConfig,
        scope: &'a CredentialScope,
        url: &Url,
        method: HttpMethod,
        extra_headers: Vec<(String, String)>,
        body: Bytes,
    ) -> ClientUtilsResult<Self> {
        scope.validate(url)?;
        let mut has_auth = config.auth.is_some();
        for (name, value) in &extra_headers {
            if name.eq_ignore_ascii_case("host") {
                return Err(ClientUtilsError::HttpProtocol(
                    "Host is derived from the HTTP target".into(),
                ));
            }
            if name.eq_ignore_ascii_case("authorization") {
                if has_auth || value.trim().is_empty() {
                    return Err(ClientUtilsError::HttpProtocol(
                        "invalid or conflicting Authorization".into(),
                    ));
                }
                has_auth = true;
            }
        }
        let endpoint = HttpEndpoint::from_url(url)?;
        Ok(Self {
            config,
            scope,
            url: url.clone(),
            endpoint,
            method,
            extra_headers,
            body,
            redirects: 0,
            auth_retried: false,
            basic: None,
            digest: None,
        })
    }

    pub(super) fn request(&self) -> ClientUtilsResult<HttpRequest> {
        let mut req = HttpRequest::new(self.method, self.endpoint.path_and_query.clone())
            .with_header("Host", self.endpoint.host_header.clone())
            .with_header("User-Agent", self.config.user_agent.clone())
            .with_body(self.body.clone());
        for (name, value) in &self.extra_headers {
            req.set_header(name, value.clone());
        }
        if let Some(header) = self.digest.as_ref().or(self.basic.as_ref()) {
            req.set_header("Authorization", header.clone());
        } else if let Some(auth) = &self.config.auth
            && let Some(header) = auth.preemptive_header()
        {
            req.set_header("Authorization", header);
        }
        // Both backends must reject injected fields before encoding any credentials.
        for (name, value) in &req.headers {
            if name.is_empty()
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
                || value.bytes().any(|b| b.is_ascii_control() && b != b'\t')
            {
                return Err(ClientUtilsError::HttpProtocol("invalid HTTP header".into()));
            }
        }
        Ok(req)
    }

    pub(super) fn on_response(&mut self, head: &HttpResponseHead) -> ClientUtilsResult<Next> {
        if head.is_redirect()
            && let Some(location) = head.location()?
        {
            self.redirect(head.status, location)?;
        } else if head.status != 401 || !self.answer_challenge(head)? {
            return Ok(Next::Finish);
        }

        let close = head
            .header_values("Connection")
            .chain(
                self.extra_headers
                    .iter()
                    .filter(|(key, _)| key.eq_ignore_ascii_case("connection"))
                    .map(|(_, value)| value.as_str()),
            )
            .any(|value| {
                value
                    .split(',')
                    .any(|token| token.trim().eq_ignore_ascii_case("close"))
            });
        Ok(Next::Retry { reuse: !close })
    }

    fn answer_challenge(&mut self, head: &HttpResponseHead) -> ClientUtilsResult<bool> {
        if self.auth_retried {
            return Ok(false);
        }
        let Some((user, pass)) = self
            .config
            .auth
            .as_ref()
            .and_then(|auth| auth.credentials())
        else {
            return Ok(false);
        };
        // Keep the HTTP policy of answering only the first field.
        let Some(challenge) = WwwAuthenticateChallenge::select(head.header("WWW-Authenticate"))
            .ctx(ClientUtilsError::AuthChallenge, |error| {
                frame!(
                    "http.challenge",
                    method = self.method.as_str(),
                    status = head.status,
                    redirects = self.redirects
                )
                .with_reason(error.diagnostic())
            })?
        else {
            return Ok(false);
        };

        let header = challenge.respond(
            self.method.as_str(),
            &self.endpoint.path_and_query,
            user,
            pass,
            1,
            None,
        );
        match challenge {
            WwwAuthenticateChallenge::Basic { .. } => self.basic = Some(header),
            WwwAuthenticateChallenge::Digest { .. } => self.digest = Some(header),
        }
        self.auth_retried = true;
        Ok(true)
    }

    fn redirect(&mut self, status: u16, location: &str) -> ClientUtilsResult<()> {
        if self.redirects >= self.config.max_redirects {
            return Err(ClientUtilsError::RedirectLimitExceeded(
                self.config.max_redirects,
            ));
        }
        let url = self.scope.resolve(&self.url, location)?;
        let endpoint = HttpEndpoint::from_url(&url)?;
        if status == 303 || (matches!(status, 301 | 302) && self.method == HttpMethod::Post) {
            self.method = HttpMethod::Get;
            self.body = Bytes::new();
        }

        // Digest is bound to the request URI. Only Basic can follow a same-origin redirect.
        self.auth_retried = false;
        self.digest = None;
        self.url = url;
        self.endpoint = endpoint;
        self.redirects += 1;
        Ok(())
    }
}
