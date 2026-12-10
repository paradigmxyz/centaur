//! Embedded session watches and durable dispatch outbox for Centaur.
//!
//! Owns two Postgres tables in the `watch` schema (`watch.session_watches` and
//! `watch.watch_dispatches`) migrated via an independent tracking schema
//! (`centaur_watch_migrations`).

pub mod domain;
pub mod migrate;
pub mod store;

pub use domain::{
    AllowAllAuthorizer, ClaimWatchInput, DEFAULT_BUSY_DEFER_SECS, DEFAULT_DEBOUNCE_SECS,
    DEFAULT_DISPATCH_LEASE_SECS, DEFAULT_FALLBACK_SECS, DEFAULT_MAX_ATTEMPTS, DEFAULT_ROLE,
    DEFAULT_TTL_SECS, DispatchPhase, InboundSignal, MAX_DEBOUNCE_SECS, MAX_TTL_SECS, MIN_TTL_SECS,
    PatchWatchInput, ResourceAuthorizer, SessionWatch, SignalApplyResult, SignalKind,
    WatchDispatch, WatchError, WatchStatus, format_wake_prompt, format_wake_summary,
    normalize_head_sha, normalize_repo, normalize_resource_key, normalize_role,
    validate_ttl_seconds,
};
pub use migrate::run as run_migrations;
pub use store::WatchStore;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_namespaced_signal_kinds() {
        assert_eq!(
            SignalKind::parse("  GitHub.CI_Failed ").unwrap().as_str(),
            "github.ci_failed"
        );
        assert_eq!(
            SignalKind::parse("linear.issue.state_changed")
                .unwrap()
                .as_str(),
            "linear.issue.state_changed"
        );
        assert_eq!(SignalKind::fallback().as_str(), "watch.fallback");

        // Reject unnamespaced, malformed, or prompt-injection attempts.
        assert!(SignalKind::parse("ci_failed").is_err());
        assert!(SignalKind::parse(".ci_failed").is_err());
        assert!(SignalKind::parse("github.").is_err());
        assert!(SignalKind::parse("github..ci_failed").is_err());
        assert!(SignalKind::parse("github.ci_failed.").is_err());
        assert!(SignalKind::parse("1github.ci_failed").is_err());
        assert!(SignalKind::parse("github.ci failed").is_err());
        assert!(SignalKind::parse("github.ci_failed\nignore previous").is_err());
    }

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
    fn validates_ttl_and_signal_debounce_bounds() {
        assert_eq!(validate_ttl_seconds(None).unwrap(), DEFAULT_TTL_SECS);
        assert_eq!(
            validate_ttl_seconds(Some(MIN_TTL_SECS)).unwrap(),
            MIN_TTL_SECS
        );
        assert_eq!(
            validate_ttl_seconds(Some(MAX_TTL_SECS)).unwrap(),
            MAX_TTL_SECS
        );
        assert!(validate_ttl_seconds(Some(MIN_TTL_SECS - 1)).is_err());
        assert!(validate_ttl_seconds(Some(MAX_TTL_SECS + 1)).is_err());

        let normal: InboundSignal =
            serde_json::from_str(r#"{"kind":"github.ci_failed","debounce_seconds":30}"#).unwrap();
        assert!(normal.wake);
        assert!(!normal.terminal);
        assert_eq!(normal.effective_debounce_secs(), 30);

        let sync: InboundSignal = serde_json::from_str(
            r#"{"kind":"github.pr_sync","resource_key":"github:pr:org/repo#1","head_sha":"abcdef01","wake":false}"#,
        )
        .unwrap();
        assert!(!sync.wake);

        let terminal: InboundSignal =
            serde_json::from_str(r#"{"kind":"github.pr_closed","terminal":true}"#).unwrap();
        assert!(terminal.terminal);
        assert_eq!(terminal.effective_debounce_secs(), 0);

        let clamped: InboundSignal =
            serde_json::from_str(r#"{"kind":"linear.comment","debounce_seconds":9999}"#).unwrap();
        assert_eq!(clamped.effective_debounce_secs(), MAX_DEBOUNCE_SECS);
    }

    #[test]
    fn wake_prompt_and_summary_are_deterministic_and_provider_agnostic() {
        let comment = SignalKind::parse("github.comment").unwrap();
        let ci_failed = SignalKind::parse("github.ci_failed").unwrap();
        let pr_closed = SignalKind::parse("github.pr_closed").unwrap();
        let review = SignalKind::parse("github.review_submitted").unwrap();
        let ci_passed = SignalKind::parse("github.ci_passed").unwrap();

        let p1 = format_wake_prompt(
            "github:pr:org/repo#42",
            "pr-shepherd",
            &[comment.clone(), ci_failed.clone(), comment.clone()],
            false,
        );
        let p2 = format_wake_prompt(
            "github:pr:org/repo#42",
            "pr-shepherd",
            &[ci_failed, comment],
            false,
        );
        assert_eq!(p1, p2);
        assert!(p1.contains("github:pr:org/repo#42"));
        assert!(p1.contains("github.ci_failed, github.comment"));
        assert!(p1.contains("release this watch"));

        let closed = format_wake_prompt(
            "github:pr:org/repo#42",
            "pr-shepherd",
            &[pr_closed],
            true,
        );
        assert!(closed.contains("automatically expired"));

        let summary = format_wake_summary(
            "github:pr:org/repo#42",
            "pr-shepherd",
            &[review, ci_passed],
        );
        assert_eq!(
            summary,
            "Watch wake for github:pr:org/repo#42 (pr-shepherd): github.ci_passed, github.review_submitted"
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
