use tokio_util::bytes::Bytes;
use url::Url;

use crate::{
    auth::WwwAuthenticateChallenge,
    errors::{ClientUtilsError, ClientUtilsResult},
};

use super::{HttpClientConfig, HttpEndpoint, HttpMethod, HttpRequest, HttpResponseHead};

pub(super) enum Next {
    Finish,
    Retry { reuse: bool },
}

/// Per-exchange redirect and credential policy, independent of backend and socket state.
pub(super) struct RequestPolicy<'a> {
    config: &'a HttpClientConfig,
    initial_origin: HttpEndpoint,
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
        url: &Url,
        method: HttpMethod,
        extra_headers: Vec<(String, String)>,
        body: Bytes,
    ) -> ClientUtilsResult<Self> {
        let endpoint = HttpEndpoint::from_url(url)?;
        Ok(Self {
            config,
            initial_origin: endpoint.clone(),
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

    pub(super) fn request(&self) -> HttpRequest {
        let same_origin = self.endpoint.same_origin(&self.initial_origin);
        let mut req = HttpRequest::new(self.method, self.endpoint.path_and_query.clone())
            .with_header("Host", self.endpoint.host_header.clone())
            .with_header("User-Agent", self.config.user_agent.clone())
            .with_body(self.body.clone());
        for (name, value) in &self.extra_headers {
            if same_origin || !is_sensitive_auth_header(name) {
                req.set_header(name, value.clone());
            }
        }
        if same_origin {
            if let Some(header) = self.digest.as_ref().or(self.basic.as_ref()) {
                req.set_header("Authorization", header.clone());
            } else if !req.has_header("Authorization")
                && let Some(auth) = &self.config.auth
                && let Some(header) = auth.preemptive_header()
            {
                req.set_header("Authorization", header);
            }
        }
        req
    }

    pub(super) fn on_response(&mut self, head: &HttpResponseHead) -> ClientUtilsResult<Next> {
        let same_origin = if head.status == 401 && self.answer_challenge(head) {
            true
        } else if head.is_redirect()
            && let Some(location) = head.header("Location")
        {
            self.redirect(head.status, location)?
        } else {
            return Ok(Next::Finish);
        };

        let close = head
            .header("Connection")
            .is_some_and(|v| v.eq_ignore_ascii_case("close"));
        Ok(Next::Retry {
            reuse: same_origin && !close,
        })
    }

    fn answer_challenge(&mut self, head: &HttpResponseHead) -> bool {
        if self.auth_retried || !self.endpoint.same_origin(&self.initial_origin) {
            return false;
        }
        let Some((user, pass)) = self
            .config
            .auth
            .as_ref()
            .and_then(|auth| auth.credentials())
        else {
            return false;
        };
        let Some(challenge) = head
            .header("WWW-Authenticate")
            .and_then(|value| WwwAuthenticateChallenge::parse(value).ok())
        else {
            return false;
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
        true
    }

    /// Update the target and report whether the current connection still matches.
    fn redirect(&mut self, status: u16, location: &str) -> ClientUtilsResult<bool> {
        if self.redirects >= self.config.max_redirects {
            return Err(ClientUtilsError::RedirectLimitExceeded(
                self.config.max_redirects,
            ));
        }
        let url = self.url.join(location)?;
        let endpoint = HttpEndpoint::from_url(&url)?;
        let same_origin = endpoint.same_origin(&self.endpoint);
        if status == 303 || (matches!(status, 301 | 302) && self.method == HttpMethod::Post) {
            self.method = HttpMethod::Get;
            self.body = Bytes::new();
        }

        // Digest is bound to the request URI. Only Basic can follow a same-origin redirect.
        self.auth_retried = false;
        self.digest = None;
        if !endpoint.same_origin(&self.initial_origin) {
            self.basic = None;
        }
        self.url = url;
        self.endpoint = endpoint;
        self.redirects += 1;
        Ok(same_origin)
    }
}

fn is_sensitive_auth_header(name: &str) -> bool {
    name.eq_ignore_ascii_case("authorization")
        || name.eq_ignore_ascii_case("proxy-authorization")
        || name.eq_ignore_ascii_case("cookie")
}
