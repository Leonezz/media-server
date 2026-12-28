//! Rules evaluate an exact, borrowed action and never receive credentials.
use super::{
    Action, AuthError, AuthProtocol, ManagementAction, MoqLocationFilter, MoqOperation, PlayIntent,
    RequestMeta, ResourceAction, Subject,
};
use std::{fmt, sync::Arc};
use stream_types::{LayerSelection, PublicAttributes};
use tokio::time::Instant;

#[derive(Clone, Copy)]
pub struct PolicyInput<'a> {
    pub meta: &'a RequestMeta,
    pub action: Action<'a>,
    pub subject: &'a Subject,
}
#[derive(Debug, Clone, Default)]
pub struct Approval {
    pub attributes: PublicAttributes,
    /// Restrict management reads to one registration, even across key reuse.
    /// Global aggregates and operations outside this projection fail closed.
    pub instance_id: Option<String>,
    pub expires_at: Option<Instant>,
}
#[derive(Debug, Clone)]
pub enum Decision {
    Allow(Approval),
    Deny,
    NotApplicable,
}
pub trait AccessPolicy: Send + Sync + fmt::Debug {
    fn evaluate(&self, input: PolicyInput<'_>) -> Result<Decision, AuthError>;
}
#[derive(Debug)]
pub struct RequireIdentity;
impl AccessPolicy for RequireIdentity {
    fn evaluate(&self, input: PolicyInput<'_>) -> Result<Decision, AuthError> {
        Ok(if matches!(input.subject, Subject::Authenticated { .. }) {
            Decision::Allow(Approval::default())
        } else {
            Decision::Deny
        })
    }
}
#[derive(Debug)]
pub struct PublicPlayback(pub Vec<PlayIntent>);
impl PublicPlayback {
    fn permits(
        &self,
        meta: &RequestMeta,
        stream: &stream_types::StreamIdentifier,
        options: &stream_types::PlaybackOptions,
    ) -> bool {
        self.0.iter().any(|allowed| {
            let layer_ok = allowed.options.layer() == options.layer()
                || (matches!(meta.protocol, AuthProtocol::Hls | AuthProtocol::Dash)
                    && matches!(allowed.options.layer(), LayerSelection::Auto)
                    && matches!(options.layer(), LayerSelection::Fixed(_)));
            &allowed.stream == stream
                && allowed.options.replay() == options.replay()
                && layer_ok
                && (!options.tracks().audio() || allowed.options.tracks().audio())
                && (!options.tracks().video() || allowed.options.tracks().video())
        })
    }
}
impl AccessPolicy for PublicPlayback {
    fn evaluate(&self, input: PolicyInput<'_>) -> Result<Decision, AuthError> {
        Ok(match input.action {
            Action::Management(ManagementAction::MoqEndpoint) => {
                Decision::Allow(Approval::default())
            }
            Action::Resource(intent)
                if matches!(input.subject, Subject::WhepResource(_))
                    && matches!(
                        intent.action,
                        ResourceAction::Patch
                            | ResourceAction::Delete
                            | ResourceAction::SelectLayer
                            | ResourceAction::ResetLayer
                    ) =>
            {
                Decision::Allow(Approval::default())
            }
            Action::Play(_)
                if match input.meta.moq.as_ref().map(|m| &m.operation) {
                    // A public playback URL grants neither discovery nor
                    // enumeration of tracks and past publications.
                    Some(
                        MoqOperation::Fetch { .. }
                        | MoqOperation::SubscribeNamespace
                        | MoqOperation::SubscribeTracks,
                    ) => true,
                    Some(MoqOperation::Fill { filter, .. }) => {
                        !matches!(filter, MoqLocationFilter::RelativeStart { groups: 1 })
                    }
                    _ => false,
                } =>
            {
                Decision::NotApplicable
            }
            Action::Play(play) if self.permits(input.meta, &play.stream, &play.options) => {
                Decision::Allow(Approval::default())
            }
            Action::Describe(desc) if self.permits(input.meta, &desc.stream, &desc.options) => {
                Decision::Allow(Approval::default())
            }
            _ => Decision::NotApplicable,
        })
    }
}

pub(super) fn earliest(a: Option<Instant>, b: Option<Instant>) -> Option<Instant> {
    a.into_iter().chain(b).min()
}

#[derive(Debug)]
pub struct Rules {
    all: bool,
    rules: Vec<Arc<dyn AccessPolicy>>,
}
impl Rules {
    pub fn all_of(rules: Vec<Arc<dyn AccessPolicy>>) -> Result<Self, AuthError> {
        Self::new(true, rules)
    }
    pub fn any_of(rules: Vec<Arc<dyn AccessPolicy>>) -> Result<Self, AuthError> {
        Self::new(false, rules)
    }
    fn new(all: bool, rules: Vec<Arc<dyn AccessPolicy>>) -> Result<Self, AuthError> {
        if rules.is_empty() {
            return Err(AuthError::forbidden("empty rules"));
        }
        Ok(Self { all, rules })
    }
}
impl AccessPolicy for Rules {
    fn evaluate(&self, input: PolicyInput<'_>) -> Result<Decision, AuthError> {
        let mut result: Option<Approval> = None;
        let mut missing = false;
        for rule in &self.rules {
            match rule.evaluate(input)? {
                Decision::Deny => return Ok(Decision::Deny),
                Decision::NotApplicable if self.all => missing = true,
                Decision::NotApplicable => {}
                Decision::Allow(approval) => match &mut result {
                    None => result = Some(approval),
                    Some(old) if self.all => {
                        old.expires_at = earliest(old.expires_at, approval.expires_at);
                        match (&old.instance_id, approval.instance_id) {
                            (Some(left), Some(right)) if *left != right => {
                                return Ok(Decision::Deny);
                            }
                            (None, right) => old.instance_id = right,
                            _ => {}
                        }
                        if old.attributes != approval.attributes {
                            old.attributes = PublicAttributes::default();
                        }
                    }
                    Some(_) => {}
                },
            }
        }
        if missing {
            return Ok(Decision::NotApplicable);
        }
        Ok(result.map_or(Decision::NotApplicable, Decision::Allow))
    }
}
