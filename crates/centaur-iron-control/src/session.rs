//! Per-session principal registration.
//!
//! Roles are registered once at startup (see [`crate::register_role`]); a
//! When a session starts, [`SessionRegistrar`] upserts the session's principal.
//! Iron-control owns default role assignment for brand-new principals, while
//! existing principals keep their current assignments so operator revocations
//! in console or ``centaur-perms`` remain sticky. The principal is derived from
//! the thread key (see [`crate::derive_principal`]).

use std::collections::BTreeMap;

use serde_json::Value;

use crate::IronControlClient;
use crate::error::{IronControlError, Result};
use crate::models::{Principal, PrincipalInput, SlackChannelPermissionInput};
use crate::principal::{
    PrincipalRef, derive_github_requester_principal, derive_principal_with_slack_team,
    derive_slack_requester_principal, is_direct_message, slack_conversation_id,
};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct SessionPrincipalMetadata<'a> {
    actor_user_id: Option<&'a str>,
    slack_team_id: Option<&'a str>,
    slack_user_email: Option<&'a str>,
    conversation_name: Option<&'a str>,
}

impl<'a> SessionPrincipalMetadata<'a> {
    fn from_session_metadata(metadata: Option<&'a Value>) -> Self {
        let Some(metadata) = metadata else {
            return Self::default();
        };
        Self {
            actor_user_id: metadata
                .get("slack_user_id")
                .or_else(|| metadata.get("aad_object_id"))
                .or_else(|| metadata.get("user_id"))
                .and_then(Value::as_str),
            slack_team_id: metadata.get("slack_team_id").and_then(Value::as_str),
            slack_user_email: metadata.get("slack_user_email").and_then(Value::as_str),
            conversation_name: metadata
                .get("slack_conversation_name")
                .or_else(|| metadata.get("discord_conversation_name"))
                .or_else(|| metadata.get("linear_conversation_name"))
                .or_else(|| metadata.get("teams_conversation_name"))
                .and_then(Value::as_str),
        }
    }
}

/// Whether a turn has a human requester, and whether this runtime could
/// resolve it. `Absent` and `Unresolved` both mean the turn runs without a
/// requester principal, but only `Absent` proves that nobody was present. A
/// caller that derives a credential identity from the requester must not treat
/// an unresolved requester as nobody: two humans would collapse into one
/// identity.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RequesterResolution {
    /// This context has no separate requester (for example a DM thread).
    Absent,
    /// The requester resolved to this principal.
    Resolved(Principal),
    /// A requester was present but could not be resolved or is not approved.
    Unresolved,
}

impl RequesterResolution {
    #[must_use]
    pub fn principal(&self) -> Option<&Principal> {
        match self {
            Self::Resolved(principal) => Some(principal),
            Self::Absent | Self::Unresolved => None,
        }
    }

    #[must_use]
    pub fn is_unresolved(&self) -> bool {
        matches!(self, Self::Unresolved)
    }
}

/// Registers a session's principal against iron-control at session start.
///
/// Cheap to clone (the inner [`IronControlClient`] shares a connection pool),
/// so it can live on a shared runtime handle.
#[derive(Clone, Debug)]
pub struct SessionRegistrar {
    client: IronControlClient,
}

impl SessionRegistrar {
    pub fn new(client: IronControlClient) -> Self {
        Self { client }
    }

    /// Upsert the principal for ``thread_key`` using the session metadata the
    /// ingress supplied. Returns the upserted principal record (its ``id`` is
    /// the OID) so callers can bind the session's egress proxy to the same
    /// identity.
    ///
    /// Re-registering an existing channel/user refreshes identity metadata but
    /// leaves its role assignments to iron-control.
    pub async fn register_session(
        &self,
        thread_key: &str,
        metadata: Option<&Value>,
    ) -> Result<Principal> {
        self.resolve_session(thread_key, metadata, true).await
    }

    /// Resolve a session principal, optionally creating it when absent.
    ///
    /// With `create_if_missing` disabled, an existing principal is returned
    /// without a create-capable foreign-ID upsert. This keeps preapproved-only
    /// admission fail-closed even if an operator concurrently deletes it.
    pub async fn resolve_session(
        &self,
        thread_key: &str,
        metadata: Option<&Value>,
        create_if_missing: bool,
    ) -> Result<Principal> {
        let metadata = SessionPrincipalMetadata::from_session_metadata(metadata);
        let principal = derive_principal_with_slack_team(
            thread_key,
            metadata.actor_user_id,
            metadata.slack_team_id,
            metadata.conversation_name,
        )?;
        let mut input = principal.to_principal_input();
        apply_slack_dm_email(thread_key, metadata.slack_user_email, &mut input);
        let existing = self.merge_existing_labels(&mut input).await?;
        let slack_permission = session_slack_permission(thread_key, &input, existing.is_some());
        let record = match principal_write(existing, create_if_missing) {
            PrincipalWrite::UseExisting(record) => record,
            PrincipalWrite::Upsert => self.client.refresh_principal(&input).await?,
            PrincipalWrite::Reject => {
                return Err(IronControlError::SessionPrincipalNotPreapproved {
                    foreign_id: input.foreign_id,
                });
            }
        };
        if let Some(permission) = slack_permission {
            self.client
                .refresh_slack_channel_permission(&record.id, &permission)
                .await?;
        }
        Ok(record)
    }

    /// Bind the principal of the human requesting this turn, resolved from the
    /// execute metadata (see [`requester_plan`]): fetched for authenticated
    /// Console executions and upserted for Slack channel and GitHub turns.
    /// Returns ``Ok(None)`` when the metadata carries no eligible requester.
    /// For Slack that includes DM threads (the conversation principal already
    /// is the user's) and requesters not proven to belong to the Slack app's
    /// home team, which prevents Slack Connect users from supplying requester
    /// credentials to a shared channel turn.
    ///
    /// Unlike [`Self::register_session`], this never writes Slack channel
    /// permissions: the requester principal only scopes proxy credentials, and
    /// the conversation principal already owns the thread's Slack permission.
    /// Roles are left to iron-control's default assignment, as for sessions.
    pub async fn register_requester(
        &self,
        thread_key: &str,
        metadata: Option<&Value>,
    ) -> Result<Option<Principal>> {
        self.resolve_requester(thread_key, metadata, true).await
    }

    /// Resolve the human requesting a turn. When creation is disabled, a
    /// missing derived requester is omitted so an approved conversation can
    /// proceed without implicitly approving that user for a future DM.
    pub async fn resolve_requester(
        &self,
        thread_key: &str,
        metadata: Option<&Value>,
        create_if_missing: bool,
    ) -> Result<Option<Principal>> {
        Ok(self
            .resolve_requester_outcome(thread_key, metadata, create_if_missing)
            .await?
            .principal()
            .cloned())
    }

    /// Resolve the human requesting a turn, preserving whether a requester was
    /// present but could not be resolved. Callers that only need the principal
    /// can use [`Self::resolve_requester`].
    pub async fn resolve_requester_outcome(
        &self,
        thread_key: &str,
        metadata: Option<&Value>,
        create_if_missing: bool,
    ) -> Result<RequesterResolution> {
        let Some(metadata) = metadata else {
            return Ok(RequesterResolution::Absent);
        };
        match requester_plan(thread_key, metadata) {
            None if metadata_names_a_requester(thread_key, metadata) => {
                Ok(RequesterResolution::Unresolved)
            }
            None => Ok(RequesterResolution::Absent),
            // The console owns console-user principals: fetch, never upsert.
            Some(RequesterPlan::FetchExisting(foreign_id)) => self
                .client
                .get_principal(&foreign_id)
                .await
                .map(RequesterResolution::Resolved),
            Some(RequesterPlan::UpsertDerived(principal)) => {
                let mut input = principal.to_principal_input();
                set_slack_email(
                    &mut input,
                    metadata.get("slack_user_email").and_then(Value::as_str),
                );
                let existing = self.merge_existing_labels(&mut input).await?;
                match principal_write(existing, create_if_missing) {
                    PrincipalWrite::UseExisting(principal) => {
                        Ok(RequesterResolution::Resolved(principal))
                    }
                    PrincipalWrite::Upsert => self
                        .client
                        .refresh_principal(&input)
                        .await
                        .map(RequesterResolution::Resolved),
                    PrincipalWrite::Reject => Ok(RequesterResolution::Unresolved),
                }
            }
        }
    }

    pub async fn get_principal(&self, principal: &str) -> Result<Principal> {
        self.client.get_principal(principal).await
    }

    /// Fold an existing principal's labels under the freshly derived ones so
    /// labels an operator or the console added survive re-registration.
    /// Returns the existing record when one was found.
    async fn merge_existing_labels(&self, input: &mut PrincipalInput) -> Result<Option<Principal>> {
        let existing = match self.client.get_principal(&input.foreign_id).await {
            Ok(existing) => existing,
            Err(error) if error.is_not_found() => return Ok(None),
            Err(error) => return Err(error),
        };
        merge_labels(&existing.labels, input);
        Ok(Some(existing))
    }
}

/// Fold ``existing`` labels under ``input``'s, so freshly derived labels win
/// while labels added by an operator or the console survive re-registration.
fn merge_labels(existing: &BTreeMap<String, String>, input: &mut PrincipalInput) {
    let mut labels = existing.clone();
    labels.extend(std::mem::take(&mut input.labels));
    input.labels = labels;
}

/// How a derived principal is resolved against iron-control.
#[derive(Debug, Eq, PartialEq)]
enum PrincipalWrite {
    /// Return the existing record without a create-capable upsert.
    UseExisting(Principal),
    /// Upsert the derived identity (creating it, or refreshing its metadata).
    Upsert,
    /// The principal is absent and may not be created.
    Reject,
}

fn principal_write(existing: Option<Principal>, create_if_missing: bool) -> PrincipalWrite {
    match (existing, create_if_missing) {
        (_, true) => PrincipalWrite::Upsert,
        (Some(existing), false) => PrincipalWrite::UseExisting(existing),
        (None, false) => PrincipalWrite::Reject,
    }
}

/// The Slack permission a session registration writes. New principals get
/// their channel's permission; existing channel principals keep operator edits,
/// while DM user principals are refreshed so each DM stays reachable.
fn session_slack_permission(
    thread_key: &str,
    input: &PrincipalInput,
    exists: bool,
) -> Option<SlackChannelPermissionInput> {
    let permission = slack_permission_for_thread(
        thread_key,
        input.slack_channel_id.as_deref(),
        input.slack_user_id.as_deref(),
    )?;
    (!exists || is_direct_message(Some(&permission.channel_id))).then_some(permission)
}

/// How a turn's requester principal is resolved from the execute metadata.
/// Adding a source is one arm here, not another branch in the registrar.
#[derive(Debug)]
enum RequesterPlan {
    /// Fetch a principal the console service provisioned for its
    /// authenticated user. The API server strips this metadata field from
    /// every caller except the authenticated Console service, so checking the
    /// field also covers Console replies to non-Console threads.
    FetchExisting(String),
    /// Upsert the api-rs-owned per-user principal derived from the ingress's
    /// verified actor identity (Slack channel turns, GitHub turns).
    UpsertDerived(PrincipalRef),
}

fn requester_plan(thread_key: &str, metadata: &Value) -> Option<RequesterPlan> {
    if metadata.get("requester_principal_foreign_id").is_some() {
        let foreign_id = metadata
            .get("requester_principal_foreign_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|foreign_id| !foreign_id.is_empty())?;
        return Some(RequesterPlan::FetchExisting(foreign_id.to_owned()));
    }
    // githubbot forwards the comment author (`user_id`, `user_name`) from the
    // signature-verified webhook payload. Let the derivation helper recognize
    // every GitHub-owned session family, including work sessions.
    if let Some(principal) = metadata
        .get("user_id")
        .and_then(Value::as_str)
        .and_then(|user_id| {
            derive_github_requester_principal(
                thread_key,
                user_id,
                metadata.get("user_name").and_then(Value::as_str),
            )
        })
    {
        return Some(RequesterPlan::UpsertDerived(principal));
    }
    let slack_team_id = eligible_slack_requester_team(metadata)?;
    let slack_user_id = metadata.get("slack_user_id").and_then(Value::as_str)?;
    derive_slack_requester_principal(
        thread_key,
        slack_user_id,
        slack_team_id,
        metadata.get("slack_display_name").and_then(Value::as_str),
    )
    .map(RequesterPlan::UpsertDerived)
}

/// Whether the metadata names a human requester even when [`requester_plan`]
/// refused to turn that human into a requester. A DM is the one Slack context
/// with no separate requester: its conversation principal already is the user.
///
/// Slack ingress metadata always carries the message author as a generic
/// `user_id`; on a DM that id is the conversation's own user, not a separate
/// requester. Check for the DM before reading that field, or a real DM turn
/// looks like an unresolved requester and loses hands.
fn metadata_names_a_requester(thread_key: &str, metadata: &Value) -> bool {
    let has = |key: &str| {
        metadata
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .is_some_and(|value| !value.is_empty())
    };
    // The Console provisions a requester principal for its authenticated user
    // even on a DM thread, so that field always names a separate requester.
    if has("requester_principal_foreign_id") {
        return true;
    }
    if is_direct_message(slack_conversation_id(thread_key)) {
        return false;
    }
    has("user_id") || has("slack_user_id")
}

fn eligible_slack_requester_team(metadata: &Value) -> Option<&str> {
    let requester_team = metadata
        .get("slack_team_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|team| !team.is_empty())?;
    let home_team = metadata
        .get("slack_home_team_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|team| !team.is_empty())?;
    (requester_team == home_team).then_some(requester_team)
}

fn slack_permission_for_thread(
    thread_key: &str,
    slack_channel_id: Option<&str>,
    slack_user_id: Option<&str>,
) -> Option<SlackChannelPermissionInput> {
    if let Some(channel_id) = slack_channel_id {
        let channel_id = channel_id.trim();
        return (!is_direct_message(Some(channel_id)))
            .then(|| slack_permission(channel_id.to_owned()));
    }

    slack_user_id?;
    let conversation_id = slack_conversation_id(thread_key)?;
    is_direct_message(Some(conversation_id)).then(|| slack_permission(conversation_id.to_owned()))
}

fn apply_slack_dm_email(
    thread_key: &str,
    slack_user_email: Option<&str>,
    input: &mut PrincipalInput,
) {
    let Some(conversation_id) = slack_conversation_id(thread_key) else {
        return;
    };
    if is_direct_message(Some(conversation_id)) {
        set_slack_email(input, slack_user_email);
    }
}

/// Stamp ``slack_email`` on a user principal, skipping blank emails. Shared by
/// the DM session path and the channel requester path so a user carries the
/// same identity either way.
fn set_slack_email(input: &mut PrincipalInput, slack_user_email: Option<&str>) {
    let Some(email) = slack_user_email
        .map(str::trim)
        .filter(|email| !email.is_empty())
    else {
        return;
    };
    if input.slack_user_id.is_some() {
        input.slack_email = Some(email.to_owned());
    }
}

fn slack_permission(channel_id: String) -> SlackChannelPermissionInput {
    SlackChannelPermissionInput {
        channel_id,
        upload_enabled: true,
        download_enabled: true,
        history_enabled: true,
    }
}

#[cfg(test)]
mod tests {
    use crate::{PrincipalDerivationError, derive_principal};
    use serde_json::json;

    use super::*;

    #[test]
    fn session_principal_metadata_prefers_slack_user_then_teams_ids() {
        assert_eq!(
            SessionPrincipalMetadata::from_session_metadata(Some(&json!({
                "slack_user_id": "U1",
                "aad_object_id": "aad-user-1",
                "user_id": "teams-user-1"
            })))
            .actor_user_id,
            Some("U1")
        );
        assert_eq!(
            SessionPrincipalMetadata::from_session_metadata(Some(&json!({
                "aad_object_id": "aad-user-1",
                "user_id": "teams-user-1"
            })))
            .actor_user_id,
            Some("aad-user-1")
        );
        assert_eq!(
            SessionPrincipalMetadata::from_session_metadata(Some(&json!({
                "user_id": "teams-user-1"
            })))
            .actor_user_id,
            Some("teams-user-1")
        );
    }

    #[test]
    fn session_principal_metadata_accepts_teams_name() {
        assert_eq!(
            SessionPrincipalMetadata::from_session_metadata(Some(&json!({
                "teams_conversation_name": "Casey Harper"
            })))
            .conversation_name,
            Some("Casey Harper")
        );
    }

    #[test]
    fn session_principal_metadata_carries_slack_team_id() {
        assert_eq!(
            SessionPrincipalMetadata::from_session_metadata(Some(&json!({
                "slack_team_id": "T123"
            })))
            .slack_team_id,
            Some("T123")
        );
    }

    #[test]
    fn session_principal_metadata_carries_slack_user_email() {
        assert_eq!(
            SessionPrincipalMetadata::from_session_metadata(Some(&json!({
                "slack_user_email": "ada@example.com"
            })))
            .slack_user_email,
            Some("ada@example.com")
        );
    }

    #[test]
    fn slack_dm_email_applies_only_to_dm_user_principals() {
        let mut dm_input = derive_principal("slack:T123:D123:ts", Some("U123"), None)
            .expect("DM principal should be derivable")
            .to_principal_input();
        apply_slack_dm_email(
            "slack:T123:D123:1773364194.179929",
            Some(" ada@example.com "),
            &mut dm_input,
        );
        assert_eq!(dm_input.slack_email.as_deref(), Some("ada@example.com"));

        let mut channel_input = derive_principal("slack:T123:C123:ts", Some("U123"), None)
            .expect("channel principal should be derivable")
            .to_principal_input();
        apply_slack_dm_email(
            "slack:T123:C123:1773364194.179929",
            Some("ada@example.com"),
            &mut channel_input,
        );
        assert_eq!(channel_input.slack_email, None);
    }

    #[tokio::test]
    async fn register_session_rejects_slack_dm_without_team_id() {
        let registrar = SessionRegistrar::new(unconnected_client());
        let metadata = json!({ "slack_user_id": "U123" });

        let error = registrar
            .register_session("slack:D123:1773364194.179929", Some(&metadata))
            .await
            .unwrap_err();

        assert!(matches!(
            error,
            IronControlError::PrincipalDerivation(PrincipalDerivationError::MissingSlackTeamId)
        ));
    }

    #[tokio::test]
    async fn register_session_rejects_slack_dm_without_user_id() {
        let registrar = SessionRegistrar::new(unconnected_client());
        let metadata = json!({ "slack_team_id": "T123" });

        let error = registrar
            .register_session("slack:D123:1773364194.179929", Some(&metadata))
            .await
            .unwrap_err();

        assert!(matches!(
            error,
            IronControlError::PrincipalDerivation(PrincipalDerivationError::MissingSlackUserId)
        ));
    }

    #[test]
    fn principal_write_creates_only_when_allowed() {
        let existing = Principal {
            id: "prn_existing".to_owned(),
            foreign_id: Some("slack-channel-t123-c123".to_owned()),
            name: "Slack Channel #general".to_owned(),
            labels: Default::default(),
            sandbox_observability_enabled: true,
        };

        assert_eq!(
            principal_write(Some(existing.clone()), false),
            PrincipalWrite::UseExisting(existing.clone())
        );
        assert_eq!(principal_write(None, false), PrincipalWrite::Reject);
        assert_eq!(
            principal_write(Some(existing), true),
            PrincipalWrite::Upsert
        );
        assert_eq!(principal_write(None, true), PrincipalWrite::Upsert);
    }

    #[test]
    fn session_slack_permission_preserves_existing_channel_grants() {
        let permission = |thread_key: &str, actor: Option<&str>, exists: bool| {
            let input = derive_principal(thread_key, actor, None)
                .expect("principal should be derivable")
                .to_principal_input();
            session_slack_permission(thread_key, &input, exists)
                .map(|permission| permission.channel_id)
        };

        let channel = "slack:T123:C123:1773364194.179929";
        let dm = "slack:T123:D123:1773364194.179929";
        assert_eq!(
            permission(channel, Some("U123"), false).as_deref(),
            Some("C123")
        );
        assert_eq!(
            permission(channel, Some("U123"), true),
            None,
            "operator edits to an existing channel's permission must survive"
        );
        assert_eq!(permission(dm, Some("U123"), false).as_deref(), Some("D123"));
        assert_eq!(permission(dm, Some("U123"), true).as_deref(), Some("D123"));
        assert_eq!(permission("linear:issue-1", None, false), None);
    }

    #[test]
    fn merge_labels_keeps_existing_labels_under_derived_ones() {
        let mut input = derive_principal("slack:T123:C123:ts", None, None)
            .expect("channel principal should be derivable")
            .to_principal_input();
        let existing = BTreeMap::from([
            ("managed-by".to_owned(), "operator".to_owned()),
            ("team".to_owned(), "finance".to_owned()),
        ]);

        merge_labels(&existing, &mut input);

        assert_eq!(
            input.labels,
            BTreeMap::from([
                ("managed-by".to_owned(), "centaur".to_owned()),
                ("team".to_owned(), "finance".to_owned()),
            ])
        );
    }

    #[test]
    fn requester_plan_skips_ineligible_requesters() {
        let slack_requester = json!({
            "slack_user_id": "U123",
            "slack_team_id": "T123",
            "slack_home_team_id": "T123"
        });
        for (thread_key, metadata) in [
            // The DM conversation principal already is the user's.
            ("slack:T123:D123:1773364194.179929", slack_requester.clone()),
            ("linear:issue-1", slack_requester),
            (
                "slack:T123:C123:1773364194.179929",
                json!({
                    "aad_object_id": "aad-user-1",
                    "user_id": "teams-user-1",
                    "slack_team_id": "T123",
                    "slack_home_team_id": "T123"
                }),
            ),
            (
                "slack:T_HOME:C123:1773364194.179929",
                json!({
                    "slack_user_id": "U123",
                    "slack_team_id": "T_EXTERNAL",
                    "slack_home_team_id": "T_HOME"
                }),
            ),
            (
                "slack:T123:C123:1773364194.179929",
                json!({"slack_user_id": "U123", "slack_team_id": "T123"}),
            ),
            (
                "console:9f1b7a3c-2d4e-4f6a-8b0c-1d2e3f4a5b6c",
                json!({"user_email": "ada@example.com"}),
            ),
            ("github:acme/widgets:12", json!({"user_name": "ada"})),
            (
                "linear:issue-1",
                json!({"user_id": "90210001", "user_name": "ada"}),
            ),
        ] {
            assert!(
                requester_plan(thread_key, &metadata).is_none(),
                "{thread_key} {metadata}"
            );
        }
    }

    #[test]
    fn metadata_names_a_requester_except_for_dms_and_empty_metadata() {
        let slack_requester = json!({
            "slack_user_id": "U123",
            "slack_team_id": "T_EXTERNAL",
            "slack_home_team_id": "T_HOME"
        });
        assert!(!metadata_names_a_requester(
            "slack:T123:D123:1773364194.179929",
            &slack_requester
        ));
        assert!(metadata_names_a_requester(
            "slack:T123:C123:1773364194.179929",
            &slack_requester
        ));
        assert!(metadata_names_a_requester(
            "console:9f1b7a3c-2d4e-4f6a-8b0c-1d2e3f4a5b6c",
            &json!({"requester_principal_foreign_id": "user-1"})
        ));
        assert!(metadata_names_a_requester(
            "github:acme/widgets:12",
            &json!({"user_id": "90210001"})
        ));
        assert!(!metadata_names_a_requester(
            "slack:T123:C123:1773364194.179929",
            &json!({"source": "test"})
        ));
        assert!(!metadata_names_a_requester(
            "console:9f1b7a3c-2d4e-4f6a-8b0c-1d2e3f4a5b6c",
            &json!({"user_email": "ada@example.com"})
        ));
    }

    /// The real Slack execute metadata shape (`sessionMetadata` in
    /// services/slackbotv2/src/session-api.ts): a DM always carries the author
    /// as `user_id`, but that user is the conversation principal, not a
    /// separate requester.
    #[test]
    fn real_slack_dm_execute_metadata_is_not_an_unresolved_requester() {
        let thread_key = "slack:T123:D123:1773364194.179929";
        let metadata = json!({
            "source": "slackbotv2",
            "platform": "slack",
            "message_id": "1773364194.179929",
            "thread_id": thread_key,
            "is_mention": false,
            "timestamp": "1773364194.179929",
            "user_id": "U123",
            "user_name": "ada",
            "slack_text_source": "text",
            "slack_home_team_id": "T123",
            "slack_user_id": "U123",
            "slack_team_id": "T123",
            "slack_channel_id": "D123",
            "slack_user_name": "ada",
            "slack_display_name": "Ada Lovelace",
            "slack_user_email": "ada@example.com",
            "action": "execute"
        });
        assert!(requester_plan(thread_key, &metadata).is_none());
        assert!(!metadata_names_a_requester(thread_key, &metadata));
    }

    #[tokio::test]
    async fn real_slack_dm_execute_metadata_resolves_to_absent() {
        let thread_key = "slack:T123:D123:1773364194.179929";
        let metadata = json!({
            "source": "slackbotv2",
            "platform": "slack",
            "message_id": "1773364194.179929",
            "thread_id": thread_key,
            "is_mention": false,
            "timestamp": "1773364194.179929",
            "user_id": "U123",
            "user_name": "ada",
            "slack_home_team_id": "T123",
            "slack_user_id": "U123",
            "slack_team_id": "T123",
            "slack_channel_id": "D123",
            "action": "execute"
        });
        let registrar = SessionRegistrar::new(unconnected_client());
        assert_eq!(
            registrar
                .resolve_requester_outcome(thread_key, Some(&metadata), true)
                .await
                .expect("a DM never reaches Console"),
            RequesterResolution::Absent
        );
    }

    #[test]
    fn requester_plan_fetches_console_requesters_on_any_thread() {
        let metadata = json!({
            "requester_principal_foreign_id": " console-user-ada-example-com-abc123 "
        });
        for thread_key in [
            "console:9f1b7a3c-2d4e-4f6a-8b0c-1d2e3f4a5b6c",
            "slack:T123:C123:1773364194.179929",
        ] {
            let Some(RequesterPlan::FetchExisting(foreign_id)) =
                requester_plan(thread_key, &metadata)
            else {
                panic!("expected a console requester fetch for {thread_key}");
            };
            assert_eq!(foreign_id, "console-user-ada-example-com-abc123");
        }
    }

    #[test]
    fn requester_plan_upserts_home_team_slack_channel_requesters() {
        let Some(RequesterPlan::UpsertDerived(principal)) = requester_plan(
            "slack:T123:C123:1773364194.179929",
            &json!({
                "slack_user_id": "U123",
                "slack_team_id": "T123",
                "slack_home_team_id": "T123",
                "slack_display_name": "Ada Lovelace"
            }),
        ) else {
            panic!("expected a Slack requester upsert");
        };
        assert_eq!(principal.foreign_id, "slack-user-t123-u123");
    }

    #[test]
    fn slack_email_applies_only_to_user_principals_with_non_blank_email() {
        let mut user_input = derive_principal("slack:T123:D123:ts", Some("U123"), None)
            .expect("DM principal should be derivable")
            .to_principal_input();
        set_slack_email(&mut user_input, Some(" ada@example.com "));
        assert_eq!(user_input.slack_email.as_deref(), Some("ada@example.com"));

        let mut blank_input = derive_principal("slack:T123:D123:ts", Some("U123"), None)
            .expect("DM principal should be derivable")
            .to_principal_input();
        set_slack_email(&mut blank_input, Some("   "));
        assert_eq!(blank_input.slack_email, None);

        let mut channel_input = derive_principal("slack:T123:C123:ts", None, None)
            .expect("channel principal should be derivable")
            .to_principal_input();
        set_slack_email(&mut channel_input, Some("ada@example.com"));
        assert_eq!(channel_input.slack_email, None);
    }

    #[test]
    fn requester_plan_resolves_github_work_session_keys() {
        let metadata = json!({
            "user_id": "90210001",
            "user_name": "ada"
        });

        for thread_key in [
            "github:acme/widgets:12",
            "github-issue:acme/widgets:12",
            "github-manage:acme/widgets:12",
        ] {
            let Some(RequesterPlan::UpsertDerived(principal)) =
                requester_plan(thread_key, &metadata)
            else {
                panic!("expected a GitHub requester for {thread_key}");
            };
            assert_eq!(principal.foreign_id, "github-user-90210001");
        }
    }

    #[test]
    fn requester_team_eligibility_requires_matching_non_blank_teams() {
        for metadata in [
            json!({"slack_home_team_id": "T123"}),
            json!({"slack_team_id": "T123"}),
            json!({"slack_team_id": "", "slack_home_team_id": "T123"}),
            json!({"slack_team_id": "T123", "slack_home_team_id": "   "}),
            json!({"slack_team_id": "T_EXTERNAL", "slack_home_team_id": "T_HOME"}),
        ] {
            assert_eq!(eligible_slack_requester_team(&metadata), None);
        }

        assert_eq!(
            eligible_slack_requester_team(&json!({
                "slack_team_id": " T123 ",
                "slack_home_team_id": "T123"
            })),
            Some("T123")
        );
    }

    #[test]
    fn slack_permission_for_thread_skips_dm_channel_fallback_without_user() {
        assert_eq!(
            slack_permission_for_thread("slack:D123:ts", Some("D123"), None),
            None
        );
    }

    /// A client whose pool never connects: for paths that fail before any
    /// Console call.
    fn unconnected_client() -> IronControlClient {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_millis(200))
            .connect_lazy("postgres://unused@127.0.0.1:1/unused")
            .expect("a lazy pool never connects");
        IronControlClient::new(pool)
    }
}
