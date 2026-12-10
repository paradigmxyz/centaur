//! Resolving the Console user who linked a provider account, so a turn that
//! provider's ingress starts can run as the person who triggered it.
//!
//! The consent itself is the proof: the user was signed in to Console and
//! authorized that provider account, whose id the provider strategy stored as
//! the credential's `provider_subject` (for Linear, the Linear user id).
//!
//! Only connections that identify a provider account count: the app must be
//! enabled, not `shared` (an admin-connected account the whole organization
//! uses), and not `owner_only` (keyed by the Console user rather than the
//! provider account). The credential must be live and its connecting user
//! active. Emails are never matched, since a provider email can drift from the
//! Console login. When different active users linked the same account through
//! different apps, the account resolves to no one.

use sqlx::PgPool;

use crate::areas::auth_pages::{UserPrincipal, provision_user_principal};
use crate::users::console_user;
use crate::{ConsoleUser, Error, Result};

/// The providers whose accounts can name a turn's requester.
pub const LINKED_REQUESTER_PROVIDERS: [&str; 1] = ["linear"];

/// The single active Console user who linked `provider` account `subject`, or
/// `None` when no user, or more than one user, did.
///
/// An unsupported provider or a blank subject is [`Error::InvalidData`]; a
/// database failure is an error, never "unlinked".
pub async fn find_linked_requester(
    pool: &PgPool,
    provider: &str,
    subject: &str,
) -> Result<Option<ConsoleUser>> {
    if !LINKED_REQUESTER_PROVIDERS.contains(&provider) {
        return Err(Error::InvalidData(format!(
            "provider must be one of {}",
            LINKED_REQUESTER_PROVIDERS.join(", ")
        )));
    }
    let subject = subject.trim();
    if subject.is_empty() {
        return Err(Error::InvalidData("subject can't be blank".to_owned()));
    }
    // Two rows are enough to know the link is ambiguous.
    let rows = sqlx::query(
        "SELECT id, email, name, admin, status FROM users \
         WHERE status = 'active' AND id IN ( \
           SELECT bc.created_by_id FROM broker_credentials bc \
           JOIN oauth_apps oa ON oa.id = bc.oauth_app_id \
           WHERE bc.provider_subject = $1 AND bc.dead = false \
             AND oa.provider = $2 AND oa.enabled = true \
             AND oa.shared = false AND oa.owner_only = false) \
         ORDER BY id LIMIT 2",
    )
    .bind(subject)
    .bind(provider)
    .fetch_all(pool)
    .await?;
    match rows.as_slice() {
        [row] => Ok(Some(console_user(row)?)),
        _ => Ok(None),
    }
}

/// The console-user principal of the user who linked `provider` account
/// `subject`, provisioned if needed (the same provisioner the MCP consent path
/// uses). `None` when no unique eligible link exists.
pub async fn resolve_linked_requester(
    pool: &PgPool,
    provider: &str,
    subject: &str,
) -> Result<Option<UserPrincipal>> {
    match find_linked_requester(pool, provider, subject).await? {
        Some(user) => provision_user_principal(pool, &user).await.map(Some),
        None => Ok(None),
    }
}

/// Who to credit for a turn a linked requester triggered: the linked Console
/// user's name, and their GitHub login when it is known.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkedRequesterAttribution {
    /// The Console user's name, or their GitHub login when the name is blank.
    /// Never their email: the credit ends up in PR bodies, which people
    /// outside Console can read.
    pub name: String,
    /// The GitHub login of the user's own GitHub connection, when exactly one
    /// login is on record.
    pub github_login: Option<String>,
}

/// The attribution for the Console user who linked `provider` account
/// `subject`, or `None` when no unique eligible user did (the same rule as
/// [`find_linked_requester`]).
///
/// The GitHub login comes from the `github_login` label GitHub's consent flow
/// stores on the user's live GitHub credentials. Shared apps are skipped, since
/// they hold an account the whole organization uses. Zero logins, or several
/// different ones, leave it unknown rather than guessing. A user with neither
/// a name nor a known login has nothing safe to be credited by, so they get no
/// attribution.
pub async fn linked_requester_attribution(
    pool: &PgPool,
    provider: &str,
    subject: &str,
) -> Result<Option<LinkedRequesterAttribution>> {
    let Some(user) = find_linked_requester(pool, provider, subject).await? else {
        return Ok(None);
    };
    let logins: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT btrim(bc.labels->>'github_login') FROM broker_credentials bc \
         JOIN oauth_apps oa ON oa.id = bc.oauth_app_id \
         WHERE bc.created_by_id = $1 AND bc.dead = false \
           AND oa.provider = 'github' AND oa.enabled = true AND oa.shared = false \
           AND btrim(coalesce(bc.labels->>'github_login', '')) <> '' \
         LIMIT 2",
    )
    .bind(user.id)
    .fetch_all(pool)
    .await?;
    let github_login = match logins.as_slice() {
        [login] => Some(login.clone()),
        _ => None,
    };
    let name = user
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| github_login.clone());
    Ok(name.map(|name| LinkedRequesterAttribution { name, github_login }))
}
