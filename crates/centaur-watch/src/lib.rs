//! Embedded session watches and durable dispatch outbox for Centaur.
//!
//! Owns two Postgres tables in the `watch` schema (`watch.session_watches` and
//! `watch.watch_dispatches`) migrated via an independent tracking schema
//! (`centaur_watch_migrations`).

pub mod domain;
pub mod migrate;
pub mod store;

pub use domain::{
    AllowAllAuthorizer, ClaimWatchInput, DEFAULT_BUSY_DEFER_SECS, DEFAULT_DISPATCH_LEASE_SECS,
    DEFAULT_FALLBACK_SECS, DEFAULT_MAX_ATTEMPTS, DEFAULT_ROLE, DEFAULT_TTL_SECS, DispatchPhase,
    InboundSignal, InboundSignalKind, MAX_TTL_SECS, MIN_TTL_SECS, PatchWatchInput,
    ResourceAuthorizer, SessionWatch, SignalApplyResult, SignalKind, WatchDispatch, WatchError,
    WatchStatus, format_wake_prompt, format_wake_summary, normalize_head_sha, normalize_repo,
    normalize_resource_key, normalize_role, validate_ttl_seconds,
};
pub use migrate::run as run_migrations;
pub use store::WatchStore;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_github_pr_resource_keys() {
        assert_eq!(
            normalize_resource_key("  GitHub:PR:Org/Repo-Name#42 ").unwrap(),
            "github:pr:org/repo-name#42"
        );
        assert_eq!(
            normalize_resource_key("linear:issue:ENG-123").unwrap(),
            "linear:issue:eng-123"
        );

        assert!(normalize_resource_key("github:pr:org/repo#0").is_err());
        assert!(normalize_resource_key("github:pr:org/repo#abc").is_err());
        assert!(normalize_resource_key("github:pr:orgonly#12").is_err());
        assert!(normalize_resource_key("github:pr:org/repo").is_err());
        assert!(normalize_resource_key("github:pr:org/repo#1\ninjected").is_err());
        assert!(normalize_resource_key("not-a-key").is_err());
    }

    #[test]
    fn normalizes_roles_repos_and_shas() {
        assert_eq!(normalize_role(" PR-Shepherd_1 ").unwrap(), "pr-shepherd_1");
        assert!(normalize_role("").is_err());
        assert!(normalize_role("bad role").is_err());
        assert!(normalize_role("bad:role").is_err());

        assert_eq!(normalize_repo("Org/My.Repo_1").unwrap(), "org/my.repo_1");
        assert!(normalize_repo("org/repo/extra").is_err());
        assert!(normalize_repo("../etc").is_err());

        assert_eq!(
            normalize_head_sha("ABCDEF0123456789").unwrap(),
            "abcdef0123456789"
        );
        assert!(normalize_head_sha("short").is_err());
        assert!(normalize_head_sha("zzzzzzzz").is_err());
    }

    #[test]
    fn validates_ttl_bounds() {
        assert_eq!(validate_ttl_seconds(None).unwrap(), DEFAULT_TTL_SECS);
        assert_eq!(validate_ttl_seconds(Some(MIN_TTL_SECS)).unwrap(), MIN_TTL_SECS);
        assert_eq!(validate_ttl_seconds(Some(MAX_TTL_SECS)).unwrap(), MAX_TTL_SECS);
        assert!(validate_ttl_seconds(Some(MIN_TTL_SECS - 1)).is_err());
        assert!(validate_ttl_seconds(Some(MAX_TTL_SECS + 1)).is_err());
    }

    #[test]
    fn pr_sync_is_not_a_wake_kind() {
        assert_eq!(InboundSignalKind::PrSync.as_wake_kind(), None);
        assert_eq!(
            InboundSignalKind::CiFailed.as_wake_kind(),
            Some(SignalKind::CiFailed)
        );
        assert_eq!(SignalKind::CiFailed.debounce_secs(), 30);
        assert_eq!(SignalKind::Comment.debounce_secs(), 5);
        assert_eq!(SignalKind::PrClosed.debounce_secs(), 0);
    }

    #[test]
    fn wake_prompt_and_summary_are_deterministic_and_closed_vocabulary() {
        let p1 = format_wake_prompt(
            "github:pr:org/repo#42",
            "pr-shepherd",
            &[SignalKind::Comment, SignalKind::CiFailed, SignalKind::Comment],
        );
        let p2 = format_wake_prompt(
            "github:pr:org/repo#42",
            "pr-shepherd",
            &[SignalKind::CiFailed, SignalKind::Comment],
        );
        assert_eq!(p1, p2);
        assert!(p1.contains("github:pr:org/repo#42"));
        assert!(p1.contains("ci_failed, comment"));
        assert!(p1.contains("release this watch"));

        let closed = format_wake_prompt(
            "github:pr:org/repo#42",
            "pr-shepherd",
            &[SignalKind::PrClosed],
        );
        assert!(closed.contains("automatically expired"));

        let summary = format_wake_summary(
            "github:pr:org/repo#42",
            "pr-shepherd",
            &[SignalKind::ReviewSubmitted, SignalKind::CiPassed],
        );
        assert_eq!(
            summary,
            "Watch wake for github:pr:org/repo#42 (pr-shepherd): ci_passed, review_submitted"
        );
    }

    #[tokio::test]
    async fn allow_all_authorizer_permits_claims() {
        let auth = AllowAllAuthorizer;
        auth.authorize_claim("alice", "github:pr:org/repo#42")
            .await
            .unwrap();
    }
}
