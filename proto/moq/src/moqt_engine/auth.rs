//! Per-peer token aliases. The cache saves wire bytes, never an authorization result.

use super::{
    AuthToken, Bytes, HashMap, MoqtSessionEngine, RequestErrorCode, SessionErrorCode, SetupOption,
    TrackNamespace,
};
use moq_formats::transport::params::MessageParameter;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenScope {
    Publish(TrackNamespace),
    Play(TrackNamespace),
}

struct Entry {
    // SETUP has no media target. Its first explicit reference fixes the scope.
    scope: Option<TokenScope>,
    token_type: u64,
    value: Bytes,
}

#[derive(Default)]
pub(super) struct TokenCache {
    entries: HashMap<u64, Entry>,
    size: u64,
}

impl std::fmt::Debug for TokenCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenCache")
            .field("count", &self.entries.len())
            .finish()
    }
}

impl TokenCache {
    pub(super) fn setup(
        &mut self,
        options: &[SetupOption],
        limit: u64,
    ) -> Result<(), SessionErrorCode> {
        for option in options {
            let SetupOption::AuthorizationToken(token) = option else {
                continue;
            };
            match token {
                AuthToken::Register {
                    alias,
                    token_type,
                    token_value,
                } => {
                    // A SETUP registration that does not fit acts as USE_VALUE.
                    match self.register(*alias, *token_type, token_value, None, limit) {
                        Ok(()) | Err(SessionErrorCode::AuthTokenCacheOverflow) => {}
                        Err(code) => return Err(code),
                    }
                }
                AuthToken::Delete { .. } | AuthToken::UseAlias { .. } => {
                    return Err(SessionErrorCode::ProtocolViolation);
                }
                AuthToken::UseValue { .. } => {}
            }
        }
        Ok(())
    }

    fn register(
        &mut self,
        alias: u64,
        token_type: u64,
        value: &Bytes,
        scope: Option<TokenScope>,
        limit: u64,
    ) -> Result<(), SessionErrorCode> {
        // SETUP and media requests must reject malformed registrations before
        // checking aliases or charging the peer's cache budget.
        if value.is_empty() {
            return Err(SessionErrorCode::MalformedAuthToken);
        }
        if self.entries.contains_key(&alias) {
            return Err(SessionErrorCode::DuplicateAuthTokenAlias);
        }
        let cost = 16 + value.len() as u64;
        if cost > limit.saturating_sub(self.size) {
            return Err(SessionErrorCode::AuthTokenCacheOverflow);
        }
        self.entries.insert(
            alias,
            Entry {
                scope,
                token_type,
                // Avoid retaining the entire request buffer for a small token.
                value: Bytes::copy_from_slice(value),
            },
        );
        self.size += cost;
        Ok(())
    }
}

impl MoqtSessionEngine {
    /// Resolve a single media credential. DELETE only retires an alias and
    /// leaves the request anonymous. Every use still requires policy approval.
    pub fn resolve_authorization(
        &mut self,
        scope: TokenScope,
        params: &[MessageParameter],
    ) -> Result<Option<(u64, Bytes)>, RequestErrorCode> {
        self.authorization(scope, params, true)
    }

    /// Inspect credentials without installing a new alias or binding an existing
    /// one to a scope while the corresponding request can still be cancelled.
    pub fn preview_authorization(
        &mut self,
        scope: TokenScope,
        params: &[MessageParameter],
    ) -> Result<Option<(u64, Bytes)>, RequestErrorCode> {
        self.authorization(scope, params, false)
    }

    fn authorization(
        &mut self,
        scope: TokenScope,
        params: &[MessageParameter],
        commit: bool,
    ) -> Result<Option<(u64, Bytes)>, RequestErrorCode> {
        if self.closed {
            return Err(RequestErrorCode::GoingAway);
        }
        let mut tokens = params.iter().filter_map(|param| match param {
            MessageParameter::AuthorizationToken(token) => Some(token),
            _ => None,
        });
        let Some(token) = tokens.next() else {
            return Ok(None);
        };
        if tokens.next().is_some() {
            return Err(RequestErrorCode::MalformedAuthToken);
        }
        let (token_type, value) = match token {
            AuthToken::Register {
                alias,
                token_type,
                token_value,
            } => {
                if commit
                    && let Err(code) = self.tokens.register(
                        *alias,
                        *token_type,
                        token_value,
                        Some(scope),
                        self.cfg.max_auth_token_cache_size,
                    )
                {
                    if code == SessionErrorCode::MalformedAuthToken {
                        return Err(RequestErrorCode::MalformedAuthToken);
                    }
                    self.fail_session(code, "token registration failed");
                    return Err(RequestErrorCode::GoingAway);
                }
                (*token_type, token_value)
            }
            AuthToken::UseValue {
                token_type,
                token_value,
            } => (*token_type, token_value),
            AuthToken::UseAlias { alias } | AuthToken::Delete { alias } => {
                let entry = self
                    .tokens
                    .entries
                    .get_mut(alias)
                    .ok_or(RequestErrorCode::UnknownAuthTokenAlias)?;
                if entry.scope.as_ref().is_some_and(|bound| *bound != scope) {
                    return Err(RequestErrorCode::Unauthorized);
                }
                if matches!(token, AuthToken::Delete { .. }) {
                    if !commit {
                        return Ok(None);
                    }
                    self.tokens.size -= 16 + entry.value.len() as u64;
                    self.tokens.entries.remove(alias);
                    return Ok(None);
                }
                if commit {
                    entry.scope.get_or_insert(scope);
                }
                (entry.token_type, &entry.value)
            }
        };
        if value.is_empty() {
            return Err(RequestErrorCode::MalformedAuthToken);
        }
        Ok(Some((token_type, value.clone())))
    }
}
