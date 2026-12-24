use std::{
    collections::HashMap,
    sync::RwLock,
    time::{Duration, Instant},
};

use sha2::{Digest, Sha256};

use crate::{models::ProxyRecord, tokens::TokenWindows};

const ENTRY_TTL: Duration = Duration::from_secs(10 * 60);

fn generation_fingerprint(proxy: &ProxyRecord, token_windows: TokenWindows) -> Option<[u8; 32]> {
    // Structured serialization preserves field boundaries. serde_json's default
    // map representation sorts object keys independently of insertion order.
    let bytes = serde_json::to_vec(&(
        &proxy.name,
        &proxy.labels,
        proxy.principal_id,
        proxy.principal_assigned_at,
        proxy.principal_cache_version,
        &proxy.principal,
        &proxy.console_user_email,
        &proxy.actor_email,
        proxy.console_user_id,
        proxy.console_user_admin,
        &proxy.console_user_status,
        (
            proxy.slack_bot_home_team,
            proxy.slack_channel_active,
            proxy.autonomous_channel_turn,
        ),
        &proxy.slack_history_channel_ids,
        token_windows.sandbox,
        token_windows.centaur_id_token,
    ))
    .ok()?;
    Some(Sha256::digest(bytes).into())
}

struct Entry {
    generation: [u8; 32],
    config_hash: String,
    created_at: Instant,
    /// Earliest UTC epoch-second expiry among delivered broker tokens.
    expires_at: Option<i64>,
}

#[derive(Default)]
pub(crate) struct SyncCache {
    entries: RwLock<HashMap<i64, Entry>>,
}

impl SyncCache {
    pub(crate) fn matching_hash(
        &self,
        proxy: &ProxyRecord,
        token_windows: TokenWindows,
        client_hash: &str,
        now: i64,
    ) -> Option<String> {
        // Requester unions depend on OAuth-app eligibility that is intentionally
        // assembled live and is not covered by the principal cache version.
        if proxy.fallback_principal_id.is_some()
            || proxy.requester_principal_id.is_some()
            || proxy.has_owner_only_grant
        {
            return None;
        }
        let generation = generation_fingerprint(proxy, token_windows)?;
        let entries = self.entries.read().unwrap_or_else(|lock| lock.into_inner());
        let entry = entries.get(&proxy.id)?;
        (entry.created_at.elapsed() < ENTRY_TTL
            && entry.expires_at.is_none_or(|expires_at| now < expires_at)
            && entry.generation == generation
            && entry.config_hash == client_hash)
            .then(|| entry.config_hash.clone())
    }

    pub(crate) fn store(
        &self,
        proxy: &ProxyRecord,
        token_windows: TokenWindows,
        config_hash: String,
        expires_at: Option<i64>,
    ) {
        if proxy.fallback_principal_id.is_some()
            || proxy.requester_principal_id.is_some()
            || proxy.has_owner_only_grant
        {
            return;
        }
        let Some(generation) = generation_fingerprint(proxy, token_windows) else {
            return;
        };
        let mut entries = self
            .entries
            .write()
            .unwrap_or_else(|lock| lock.into_inner());
        entries.retain(|_, entry| entry.created_at.elapsed() < ENTRY_TTL);
        entries.insert(
            proxy.id,
            Entry {
                generation,
                config_hash,
                created_at: Instant::now(),
                expires_at,
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use chrono::{TimeZone, Utc};
    use serde_json::json;

    use super::SyncCache;
    use crate::{models::ProxyRecord, tokens::TokenWindows};

    fn proxy() -> ProxyRecord {
        ProxyRecord {
            id: 7,
            name: "sandbox-7".to_owned(),
            labels: json!({"team": "infra"}),
            principal_id: Some(11),
            fallback_principal_id: None,
            requester_principal_id: None,
            suppress_console_delegate: false,
            autonomous_channel_turn: false,
            principal_assigned_at: Some(Utc.timestamp_opt(1_700_000_000, 0).unwrap()),
            requester_principal_assigned_at: None,
            principal_cache_version: Some(3),
            principal: Some(json!({"id": 11, "labels": {}})),
            console_user_email: Some("user@example.com".to_owned()),
            actor_email: Some("user@example.com".to_owned()),
            console_user_id: Some(13),
            console_user_admin: true,
            console_user_status: Some("active".to_owned()),
            slack_bot_home_team: true,
            slack_channel_active: false,
            slack_history_channel_ids: json!(["C12345678"]),
            has_owner_only_grant: false,
        }
    }

    fn windows() -> TokenWindows {
        TokenWindows {
            sandbox: Some(1_699_920_000),
            centaur_id_token: None,
        }
    }

    #[test]
    fn matches_only_a_server_hash_for_the_same_generation() {
        let cache = SyncCache::default();
        let mut proxy = proxy();
        let windows = windows();
        let now = 1_700_000_000;

        assert_eq!(
            cache.matching_hash(&proxy, windows, "sha256:current", now),
            None
        );
        cache.store(&proxy, windows, "sha256:current".to_owned(), None);

        assert_eq!(
            cache.matching_hash(&proxy, windows, "sha256:current", now),
            Some("sha256:current".to_owned())
        );
        assert_eq!(
            cache.matching_hash(&proxy, windows, "sha256:stale", now),
            None
        );

        proxy.principal_cache_version = Some(4);
        assert_eq!(
            cache.matching_hash(&proxy, windows, "sha256:current", now),
            None
        );
    }

    #[test]
    fn broker_token_expiry_invalidates_the_hash() {
        let cache = SyncCache::default();
        let proxy = proxy();
        let windows = windows();
        let expires_at = 1_700_000_060;
        cache.store(
            &proxy,
            windows,
            "sha256:current".to_owned(),
            Some(expires_at),
        );

        assert_eq!(
            cache.matching_hash(&proxy, windows, "sha256:current", expires_at - 1),
            Some("sha256:current".to_owned())
        );
        assert_eq!(
            cache.matching_hash(&proxy, windows, "sha256:current", expires_at),
            None
        );
    }

    #[test]
    fn proxy_specific_changes_invalidate_the_hash() {
        let cache = SyncCache::default();
        let now = 1_700_000_000;
        cache.store(&proxy(), windows(), "sha256:current".to_owned(), None);

        let changes: &[fn(&mut ProxyRecord)] = &[
            |p| p.name.push_str("-renamed"),
            |p| p.labels["team"] = json!("other"),
            |p| p.principal_id = Some(22),
            |p| p.principal_assigned_at = None,
            |p| p.principal.as_mut().unwrap()["labels"] = json!({"tenant": "other"}),
            |p| p.console_user_email = Some("other@example.com".to_owned()),
            |p| p.console_user_id = Some(23),
            |p| p.slack_history_channel_ids = json!([]),
        ];
        for change in changes {
            let mut changed = proxy();
            change(&mut changed);
            assert_eq!(
                cache.matching_hash(&changed, windows(), "sha256:current", now),
                None
            );
        }

        let mut reordered = proxy();
        reordered.principal = Some(json!({"labels": {}, "id": 11}));
        assert_eq!(
            cache.matching_hash(&reordered, windows(), "sha256:current", now),
            Some("sha256:current".to_owned())
        );
    }

    #[test]
    fn requester_unions_bypass_the_cache() {
        let cache = SyncCache::default();
        let mut proxy = proxy();
        proxy.requester_principal_id = Some(12);
        cache.store(&proxy, windows(), "sha256:current".to_owned(), None);

        assert_eq!(
            cache.matching_hash(&proxy, windows(), "sha256:current", 1_700_000_000),
            None
        );
    }

    #[test]
    fn owner_only_grants_bypass_the_cache() {
        let cache = SyncCache::default();
        let mut proxy = proxy();
        proxy.has_owner_only_grant = true;
        cache.store(&proxy, windows(), "sha256:current".to_owned(), None);

        assert_eq!(
            cache.matching_hash(&proxy, windows(), "sha256:current", 1_700_000_000),
            None
        );
    }

    #[test]
    fn jwt_window_changes_invalidate_the_hash() {
        let cache = SyncCache::default();
        let proxy = proxy();
        let windows = windows();
        cache.store(&proxy, windows, "sha256:current".to_owned(), None);

        let next_window = TokenWindows {
            sandbox: windows.sandbox.map(|window| window + 86_400),
            centaur_id_token: windows.centaur_id_token,
        };
        assert_eq!(
            cache.matching_hash(&proxy, next_window, "sha256:current", 1_700_000_000),
            None
        );
    }
}
