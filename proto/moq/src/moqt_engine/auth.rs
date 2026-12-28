//! §8.9. Token compression is part of ordered message processing. Cache
//! mutations survive a rejected request, and never confer admission.
use std::{collections::HashSet, sync::Arc};

use moq_formats::transport::{
    messages::{RequestStreamMessage, RequestUpdateMessage},
    params::MessageParameter,
};

use super::{
    AuthToken, Bytes, HashMap, MoqtSessionEngine, RequestErrorCode, SessionErrorCode, SetupOption,
    TrackNamespace,
};

/// §9.1.3 charges fixed overhead even when the token value is empty.
const TOKEN_OVERHEAD: u64 = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenScope {
    Publish(TrackNamespace),
    Play(TrackNamespace),
}

impl TokenScope {
    // Do not pin an entire request frame in the cache through a namespace field.
    fn retained(&self) -> Self {
        let namespace = match self {
            Self::Publish(ns) | Self::Play(ns) => ns,
        };
        let owned = TrackNamespace(
            namespace
                .0
                .iter()
                .map(|field| Bytes::copy_from_slice(field))
                .collect(),
        );
        match self {
            Self::Publish(_) => Self::Publish(owned),
            Self::Play(_) => Self::Play(owned),
        }
    }
}

struct Entry {
    // SETUP has no media target. The first explicit reference fixes the scope.
    scope: Option<Arc<TokenScope>>,
    token_type: u64,
    value: Bytes,
}

impl Entry {
    fn allows(&self, scope: &TokenScope) -> bool {
        self.scope.as_deref().is_none_or(|bound| bound == scope)
    }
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
        let mut seen = HashSet::new();
        for option in options {
            let SetupOption::AuthorizationToken(token) = option else {
                continue;
            };
            let (kind, value) = match token {
                AuthToken::Register {
                    alias,
                    token_type,
                    token_value,
                } => {
                    // SETUP can cross the peer's advertisement. An over-budget
                    // registration therefore behaves exactly like USE_VALUE.
                    match self.register(*alias, *token_type, token_value, None, limit) {
                        Ok(()) | Err(SessionErrorCode::AuthTokenCacheOverflow) => {}
                        Err(code) => return Err(code),
                    }
                    (*token_type, token_value)
                }
                AuthToken::UseValue {
                    token_type,
                    token_value,
                } => (*token_type, token_value),
                AuthToken::Delete { .. } | AuthToken::UseAlias { .. } => {
                    return Err(SessionErrorCode::RoleViolation);
                }
            };
            if value.is_empty() || !seen.insert((kind, value)) {
                return Err(SessionErrorCode::MalformedAuthToken);
            }
        }
        Ok(())
    }

    fn register(
        &mut self,
        alias: u64,
        token_type: u64,
        value: &Bytes,
        scope: Option<Arc<TokenScope>>,
        limit: u64,
    ) -> Result<(), SessionErrorCode> {
        if self.entries.contains_key(&alias) {
            return Err(SessionErrorCode::DuplicateAuthTokenAlias);
        }
        let cost = TOKEN_OVERHEAD + value.len() as u64;
        if cost > limit.saturating_sub(self.size) {
            return Err(SessionErrorCode::AuthTokenCacheOverflow);
        }
        self.entries.insert(
            alias,
            Entry {
                scope,
                token_type,
                value: Bytes::copy_from_slice(value),
            },
        );
        self.size += cost;
        Ok(())
    }

    /// Process every change even when the message will receive a request
    /// error. A session error takes precedence. USE_ALIAS becomes its value
    /// now, before a later DELETE or re-registration can affect this event.
    fn receive(
        &mut self,
        scope: &TokenScope,
        params: &mut [MessageParameter],
        limit: u64,
    ) -> Result<Option<RequestErrorCode>, SessionErrorCode> {
        let mut invalid = None;
        let mut seen = HashSet::new();
        // A single message can register many aliases under a long namespace.
        // Keep one compact copy, allocated only if an entry actually needs it.
        let mut retained = None;
        let mut retain_scope =
            || Arc::clone(retained.get_or_insert_with(|| Arc::new(scope.retained())));
        for parameter in params.iter_mut() {
            let MessageParameter::AuthorizationToken(token) = parameter else {
                continue;
            };
            match token {
                AuthToken::Register {
                    alias,
                    token_type,
                    token_value,
                } => {
                    self.register(
                        *alias,
                        *token_type,
                        token_value,
                        Some(retain_scope()),
                        limit,
                    )?;
                }
                AuthToken::UseValue { .. } => {}
                AuthToken::Delete { alias } => {
                    // §8.9 scopes alias ownership to the sender and session.
                    // Deleting it neither uses a credential nor grants access.
                    let entry = self
                        .entries
                        .remove(alias)
                        .ok_or(SessionErrorCode::UnknownAuthTokenAlias)?;
                    self.size -= TOKEN_OVERHEAD + entry.value.len() as u64;
                    continue;
                }
                AuthToken::UseAlias { alias } => {
                    let alias = *alias;
                    let entry = self
                        .entries
                        .get_mut(&alias)
                        .ok_or(SessionErrorCode::UnknownAuthTokenAlias)?;
                    if !entry.allows(scope) {
                        invalid.get_or_insert(RequestErrorCode::Unauthorized);
                        continue;
                    }
                    entry.scope.get_or_insert_with(&mut retain_scope);
                    *token = AuthToken::UseValue {
                        token_type: entry.token_type,
                        token_value: entry.value.clone(),
                    };
                }
            }
            let (kind, value) = match token {
                AuthToken::UseValue {
                    token_type,
                    token_value,
                }
                | AuthToken::Register {
                    token_type,
                    token_value,
                    ..
                } => (*token_type, token_value),
                _ => unreachable!("references were resolved above"),
            };
            if invalid.is_none() && (value.is_empty() || !seen.insert((kind, value.clone()))) {
                invalid = Some(RequestErrorCode::MalformedAuthToken);
            }
        }
        Ok(invalid)
    }
}

impl MoqtSessionEngine {
    pub(super) fn receive_request_tokens(
        &mut self,
        msg: &mut RequestStreamMessage,
    ) -> Result<(), RequestErrorCode> {
        use RequestStreamMessage as M;
        if !msg
            .parameters()
            .iter()
            .any(|p| matches!(p, MessageParameter::AuthorizationToken(_)))
        {
            return Ok(());
        }
        let (scope, params) = match msg {
            M::PublishNamespace(m) => (TokenScope::Publish(m.namespace.clone()), &mut m.parameters),
            M::Publish(m) => (
                TokenScope::Publish(m.track.namespace.clone()),
                &mut m.parameters,
            ),
            M::Subscribe(m) => (
                TokenScope::Play(m.track.namespace.clone()),
                &mut m.parameters,
            ),
            M::SubscribeNamespace(m) => (
                TokenScope::Play(m.namespace_prefix.clone()),
                &mut m.parameters,
            ),
            M::SubscribeTracks(m) => (
                TokenScope::Play(m.namespace_prefix.clone()),
                &mut m.parameters,
            ),
            M::Fetch(m) => (
                TokenScope::Play(m.track.namespace.clone()),
                &mut m.parameters,
            ),
            M::TrackStatus(m) => (
                TokenScope::Play(m.track.namespace.clone()),
                &mut m.parameters,
            ),
            _ => return Ok(()),
        };
        self.receive_tokens(scope, params)
    }

    pub(super) fn receive_update_tokens(
        &mut self,
        scope: TokenScope,
        update: &mut RequestUpdateMessage,
    ) -> Result<(), RequestErrorCode> {
        self.receive_tokens(scope, &mut update.parameters)
    }

    fn receive_tokens(
        &mut self,
        scope: TokenScope,
        params: &mut [MessageParameter],
    ) -> Result<(), RequestErrorCode> {
        match self
            .tokens
            .receive(&scope, params, self.cfg.max_auth_token_cache_size)
        {
            Ok(None) => Ok(()),
            Ok(Some(code)) => Err(code),
            Err(code) => {
                self.fail_session(code, "invalid authorization token operation");
                Err(RequestErrorCode::GoingAway)
            }
        }
    }
}
