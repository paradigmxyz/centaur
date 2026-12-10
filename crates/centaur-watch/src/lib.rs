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
    GithubSignalKind, InboundSignal, MAX_DEBOUNCE_SECS, MAX_TTL_SECS, MIN_TTL_SECS,
    PatchWatchInput, ResourceAuthorizer, SessionWatch, SignalApplyResult, SignalKind,
    WatchDispatch, WatchError, WatchStatus, WatchSystemSignalKind, format_wake_prompt,
    format_wake_summary, normalize_head_sha, normalize_repo, normalize_resource_key,
    normalize_role, validate_ttl_seconds,
};
pub use migrate::run as run_migrations;
pub use store::WatchStore;

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    #[test]
    fn rust_signal_kinds_match_typescript_manifest_and_connector() {
        // Cross-language drift guard: Rust's SignalKind::ALL must match
        // `packages/watch-events/signal-kinds.json` 1:1 by namespace.
        let manifest_raw = include_str!("../../../packages/watch-events/signal-kinds.json");
        let manifest: BTreeMap<String, Vec<String>> =
            serde_json::from_str(manifest_raw).expect("valid signal-kinds.json");

        let mut rust_grouped: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for kind in SignalKind::ALL {
            rust_grouped
                .entry(kind.namespace().to_owned())
                .or_default()
                .push(kind.as_str().to_owned());
        }
        assert_eq!(
            rust_grouped, manifest,
            "Rust SignalKind::ALL drifted from packages/watch-events/signal-kinds.json"
        );

        // Also guard the Code Mode connector's WatchSignalKind union (connectors
        // compile in isolation and cannot import from packages/*).
        let connector_src = include_str!("../../../connectors/centaur_watch/index.ts");
        let connector_kinds = extract_connector_signal_kinds(connector_src);
        let all_rust: Vec<String> = SignalKind::ALL
            .into_iter()
            .map(|k| k.as_str().to_owned())
            .collect();
        assert_eq!(
            connector_kinds, all_rust,
            "connectors/centaur_watch WatchSignalKind drifted from Rust SignalKind::ALL"
        );
    }

    fn extract_connector_signal_kinds(source: &str) -> Vec<String> {
        let start = source
            .find("export type WatchSignalKind =")
            .expect("WatchSignalKind type export in connectors/centaur_watch/index.ts");
        let body = &source[start..];
        let end = body.find(';').expect("WatchSignalKind semicolon");
        body[..end]
            .split('"')
            .skip(1)
            .step_by(2)
            .map(ToOwned::to_owned)
            .collect()
    }

    #[test]
    fn parses_known_namespaced_signal_kinds_and_rejects_unknown() {
        assert_eq!(
            SignalKind::parse("  GitHub.CI_Failed ").unwrap(),
            SignalKind::Github(GithubSignalKind::CiFailed)
        );
        assert_eq!(
            SignalKind::parse("watch.fallback").unwrap(),
            SignalKind::FALLBACK
        );

        assert!(SignalKind::parse("ci_failed").is_err());
        assert!(SignalKind::parse("github.ci_faield").is_err());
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
    fn validates_ttl_and_canonical_signal_defaults() {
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

        let ci: InboundSignal = serde_json::from_str(r#"{"kind":"github.ci_failed"}"#).unwrap();
        assert!(ci.effective_wake());
        assert!(!ci.effective_terminal());
        assert_eq!(ci.effective_debounce_secs(), 30);

        let sync: InboundSignal = serde_json::from_str(
            r#"{"kind":"github.pr_sync","resource_key":"github:pr:org/repo#1","head_sha":"abcdef01"}"#,
        )
        .unwrap();
        assert!(!sync.effective_wake());

        let closed: InboundSignal = serde_json::from_str(r#"{"kind":"github.pr_closed"}"#).unwrap();
        assert!(closed.effective_wake());
        assert!(closed.effective_terminal());
        assert_eq!(closed.effective_debounce_secs(), 0);

        let clamped: InboundSignal =
            serde_json::from_str(r#"{"kind":"github.comment","debounce_seconds":9999}"#).unwrap();
        assert_eq!(clamped.effective_debounce_secs(), MAX_DEBOUNCE_SECS);
    }

    #[test]
    fn wake_prompt_and_summary_are_deterministic_and_typed() {
        let p1 = format_wake_prompt(
            "github:pr:org/repo#42",
            "pr-shepherd",
            &[
                SignalKind::Github(GithubSignalKind::Comment),
                SignalKind::Github(GithubSignalKind::CiFailed),
                SignalKind::Github(GithubSignalKind::Comment),
            ],
            false,
        );
        let p2 = format_wake_prompt(
            "github:pr:org/repo#42",
            "pr-shepherd",
            &[
                SignalKind::Github(GithubSignalKind::CiFailed),
                SignalKind::Github(GithubSignalKind::Comment),
            ],
            false,
        );
        assert_eq!(p1, p2);
        assert!(p1.contains("github:pr:org/repo#42"));
        assert!(p1.contains("github.ci_failed, github.comment"));
        assert!(p1.contains("release this watch"));

        let closed = format_wake_prompt(
            "github:pr:org/repo#42",
            "pr-shepherd",
            &[SignalKind::Github(GithubSignalKind::PrClosed)],
            true,
        );
        assert!(closed.contains("automatically expired"));

        let summary = format_wake_summary(
            "github:pr:org/repo#42",
            "pr-shepherd",
            &[
                SignalKind::Github(GithubSignalKind::ReviewSubmitted),
                SignalKind::Github(GithubSignalKind::CiPassed),
            ],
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
