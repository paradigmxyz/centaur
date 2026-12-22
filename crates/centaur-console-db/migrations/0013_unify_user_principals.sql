-- Unify `console_user` and `slack_dm` principals into a single `user` principal
-- 1:1 with `users`. `user_identities` is the sole source of truth for a user's
-- Slack identity; `principals` stores no Slack identity columns on `kind = 'user'`.
-- External Slack Connect actors are isolated as `kind = 'external_slack_user'`.

-- One-shot helper used by this migration and dropped at the end.
CREATE OR REPLACE FUNCTION public.merge_user_principal(winner_id bigint, loser_id bigint)
RETURNS void
LANGUAGE plpgsql
AS $$
DECLARE
    w record;
    l record;
    merged_repo_cache text;
BEGIN
    IF winner_id = loser_id THEN
        RETURN;
    END IF;

    PERFORM 1
    FROM public.principals
    WHERE id IN (winner_id, loser_id)
    ORDER BY id
    FOR UPDATE;

    SELECT * INTO w FROM public.principals WHERE id = winner_id;
    SELECT * INTO l FROM public.principals WHERE id = loser_id;
    IF NOT FOUND OR w.id IS NULL THEN
        RETURN;
    END IF;

    -- 1. principal_roles: union
    DELETE FROM public.principal_roles lr
    USING public.principal_roles wr
    WHERE wr.principal_id = winner_id
      AND lr.principal_id = loser_id
      AND wr.role_id = lr.role_id;
    UPDATE public.principal_roles
    SET principal_id = winner_id, updated_at = now()
    WHERE principal_id = loser_id;

    -- 2. grants: raise priority on duplicates, delete duplicates, move remainder
    UPDATE public.grants wg
    SET priority = GREATEST(wg.priority, lg.priority), updated_at = now()
    FROM public.grants lg
    WHERE wg.principal_id = winner_id
      AND lg.principal_id = loser_id
      AND (
          (wg.static_secret_id IS NOT NULL AND wg.static_secret_id = lg.static_secret_id) OR
          (wg.gcp_auth_secret_id IS NOT NULL AND wg.gcp_auth_secret_id = lg.gcp_auth_secret_id) OR
          (wg.gcp_id_token_secret_id IS NOT NULL AND wg.gcp_id_token_secret_id = lg.gcp_id_token_secret_id) OR
          (wg.aws_auth_secret_id IS NOT NULL AND wg.aws_auth_secret_id = lg.aws_auth_secret_id) OR
          (wg.oauth_token_secret_id IS NOT NULL AND wg.oauth_token_secret_id = lg.oauth_token_secret_id) OR
          (wg.pg_dsn_secret_id IS NOT NULL AND wg.pg_dsn_secret_id = lg.pg_dsn_secret_id) OR
          (wg.hmac_secret_id IS NOT NULL AND wg.hmac_secret_id = lg.hmac_secret_id) OR
          (wg.ssh_key_secret_id IS NOT NULL AND wg.ssh_key_secret_id = lg.ssh_key_secret_id)
      );
    DELETE FROM public.grants lg
    USING public.grants wg
    WHERE wg.principal_id = winner_id
      AND lg.principal_id = loser_id
      AND (
          (wg.static_secret_id IS NOT NULL AND wg.static_secret_id = lg.static_secret_id) OR
          (wg.gcp_auth_secret_id IS NOT NULL AND wg.gcp_auth_secret_id = lg.gcp_auth_secret_id) OR
          (wg.gcp_id_token_secret_id IS NOT NULL AND wg.gcp_id_token_secret_id = lg.gcp_id_token_secret_id) OR
          (wg.aws_auth_secret_id IS NOT NULL AND wg.aws_auth_secret_id = lg.aws_auth_secret_id) OR
          (wg.oauth_token_secret_id IS NOT NULL AND wg.oauth_token_secret_id = lg.oauth_token_secret_id) OR
          (wg.pg_dsn_secret_id IS NOT NULL AND wg.pg_dsn_secret_id = lg.pg_dsn_secret_id) OR
          (wg.hmac_secret_id IS NOT NULL AND wg.hmac_secret_id = lg.hmac_secret_id) OR
          (wg.ssh_key_secret_id IS NOT NULL AND wg.ssh_key_secret_id = lg.ssh_key_secret_id)
      );
    UPDATE public.grants
    SET principal_id = winner_id, updated_at = now()
    WHERE principal_id = loser_id;

    -- 3. slack_channel_permissions: OR booleans on duplicates, delete duplicates, move remainder
    UPDATE public.slack_channel_permissions wp
    SET upload_enabled = wp.upload_enabled OR lp.upload_enabled,
        download_enabled = wp.download_enabled OR lp.download_enabled,
        history_enabled = wp.history_enabled OR lp.history_enabled,
        updated_at = now()
    FROM public.slack_channel_permissions lp
    WHERE wp.principal_id = winner_id
      AND lp.principal_id = loser_id
      AND wp.channel_id = lp.channel_id;
    DELETE FROM public.slack_channel_permissions lp
    USING public.slack_channel_permissions wp
    WHERE wp.principal_id = winner_id
      AND lp.principal_id = loser_id
      AND wp.channel_id = lp.channel_id;
    UPDATE public.slack_channel_permissions
    SET principal_id = winner_id, updated_at = now()
    WHERE principal_id = loser_id;

    -- 4. api_client_principals: preserve default flag without colliding on partial unique index
    WITH loser_defaults AS (
        DELETE FROM public.api_client_principals la
        USING public.api_client_principals wa
        WHERE wa.principal_id = winner_id
          AND la.principal_id = loser_id
          AND wa.api_client_id = la.api_client_id
        RETURNING la.api_client_id, la."default" AS was_default
    )
    UPDATE public.api_client_principals wa
    SET "default" = wa."default" OR ld.was_default,
        updated_at = now()
    FROM loser_defaults ld
    WHERE wa.principal_id = winner_id
      AND wa.api_client_id = ld.api_client_id;
    UPDATE public.api_client_principals
    SET principal_id = winner_id, updated_at = now()
    WHERE principal_id = loser_id;

    -- 5. Direct FK references (disambiguate colliding scheduled_tasks names first)
    UPDATE public.scheduled_tasks lt
    SET name = lt.name || ' (merged ' || lt.id || ')',
        updated_at = now()
    WHERE lt.principal_id = loser_id
      AND EXISTS (
          SELECT 1 FROM public.scheduled_tasks wt
          WHERE wt.principal_id = winner_id AND wt.name = lt.name
      );
    UPDATE public.scheduled_tasks SET principal_id = winner_id WHERE principal_id = loser_id;
    UPDATE public.mcp_oauth_authorization_codes SET principal_id = winner_id WHERE principal_id = loser_id;
    UPDATE public.mcp_oauth_refresh_tokens SET principal_id = winner_id WHERE principal_id = loser_id;
    UPDATE public.proxies SET principal_id = winner_id WHERE principal_id = loser_id;
    UPDATE public.proxies SET requester_principal_id = winner_id WHERE requester_principal_id = loser_id;

    -- 6. Merge attributes onto winner (delete loser first so unique indexes cannot collide)
    merged_repo_cache := CASE
        WHEN w.sandbox_repo_cache = 'all' OR l.sandbox_repo_cache = 'all' THEN 'all'
        WHEN w.sandbox_repo_cache = 'public' OR l.sandbox_repo_cache = 'public' THEN 'public'
        ELSE 'none'
    END;

    DELETE FROM public.principals WHERE id = loser_id;

    UPDATE public.principals
    SET console_user_id = COALESCE(w.console_user_id, l.console_user_id),
        slack_user_id = COALESCE(NULLIF(btrim(w.slack_user_id), ''), NULLIF(btrim(l.slack_user_id), '')),
        slack_team_id = COALESCE(NULLIF(btrim(w.slack_team_id), ''), NULLIF(btrim(l.slack_team_id), '')),
        slack_email = COALESCE(NULLIF(btrim(w.slack_email), ''), NULLIF(btrim(l.slack_email), '')),
        labels = (l.labels || w.labels) || jsonb_build_object('centaur.sandbox_repo_cache', merged_repo_cache),
        sandbox_repo_cache = merged_repo_cache,
        sandbox_api_server_enabled = w.sandbox_api_server_enabled OR l.sandbox_api_server_enabled,
        sandbox_observability_enabled = w.sandbox_observability_enabled OR l.sandbox_observability_enabled,
        sandbox_sessions_read_enabled = w.sandbox_sessions_read_enabled OR l.sandbox_sessions_read_enabled,
        sandbox_workflows_read_enabled = w.sandbox_workflows_read_enabled OR l.sandbox_workflows_read_enabled,
        sandbox_workflows_write_enabled = w.sandbox_workflows_write_enabled OR l.sandbox_workflows_write_enabled,
        default_bot_id = COALESCE(w.default_bot_id, l.default_bot_id),
        sync_config_cache_version = sync_config_cache_version + 1,
        updated_at = now()
    WHERE id = winner_id;
END;
$$;

-- 1. Remove built-in Slack system principals (USLACK / USLACKBOT) and isolate
--    non-home-team (or unknown-team) slack_dm rows as external_slack_user.
DO $$
DECLARE
    system_ids bigint[];
BEGIN
    SELECT array_agg(p.id) INTO system_ids
    FROM public.principals p
    WHERE p.kind = 'slack_dm'
      AND upper(btrim(COALESCE(p.slack_user_id, ''))) IN ('USLACK', 'USLACKBOT')
      AND NOT EXISTS (SELECT 1 FROM public.bots b WHERE b.principal_id = p.id);

    IF system_ids IS NOT NULL AND array_length(system_ids, 1) > 0 THEN
        DELETE FROM public.principal_roles WHERE principal_id = ANY(system_ids);
        DELETE FROM public.grants WHERE principal_id = ANY(system_ids);
        DELETE FROM public.slack_channel_permissions WHERE principal_id = ANY(system_ids);
        DELETE FROM public.mcp_oauth_authorization_codes WHERE principal_id = ANY(system_ids);
        DELETE FROM public.mcp_oauth_refresh_tokens WHERE principal_id = ANY(system_ids);
        DELETE FROM public.principals WHERE id = ANY(system_ids);
    END IF;
END;
$$;

UPDATE public.principals p
SET kind = 'external_slack_user',
    console_user_id = NULL,
    foreign_id = NULL,
    updated_at = now()
WHERE p.kind = 'slack_dm'
  AND (
      p.slack_team_id IS NULL
      OR NOT EXISTS (
          SELECT 1 FROM public.slack_bot_channels c WHERE c.team_id = p.slack_team_id
      )
  );

-- 2. Merge existing home-team (slack_dm, console_user) pairs sharing console_user_id
--    or user_identities(provider='slack'), keeping the slack_dm OID as winner.
DO $$
DECLARE
    pair record;
BEGIN
    FOR pair IN
        SELECT s.id AS winner_id, c.id AS loser_id
        FROM public.principals s
        JOIN public.principals c
          ON c.console_user_id = s.console_user_id
         AND c.id <> s.id
        WHERE s.kind = 'slack_dm'
          AND c.kind = 'console_user'
          AND EXISTS (SELECT 1 FROM public.slack_bot_channels ch WHERE ch.team_id = s.slack_team_id)
          AND (
              c.slack_user_id IS NULL OR btrim(c.slack_user_id) = ''
              OR (c.slack_team_id = s.slack_team_id AND c.slack_user_id = s.slack_user_id)
          )
        ORDER BY s.id, c.id
    LOOP
        PERFORM public.merge_user_principal(pair.winner_id, pair.loser_id);
    END LOOP;

    FOR pair IN
        SELECT s.id AS winner_id, c.id AS loser_id
        FROM public.principals s
        JOIN public.user_identities ui
          ON ui.provider = 'slack'
         AND lower(btrim(ui.subject)) = lower(btrim(s.slack_user_id))
         AND lower(btrim(ui.team_id)) = lower(btrim(s.slack_team_id))
        JOIN public.principals c
          ON c.kind = 'console_user'
         AND c.console_user_id = ui.user_id
         AND c.id <> s.id
        WHERE s.kind = 'slack_dm'
          AND s.console_user_id IS NULL
          AND EXISTS (SELECT 1 FROM public.slack_bot_channels ch WHERE ch.team_id = s.slack_team_id)
          AND (
              c.slack_user_id IS NULL OR btrim(c.slack_user_id) = ''
              OR (c.slack_team_id = s.slack_team_id AND c.slack_user_id = s.slack_user_id)
          )
        ORDER BY s.id, c.id
    LOOP
        PERFORM public.merge_user_principal(pair.winner_id, pair.loser_id);
    END LOOP;
END;
$$;

-- 3. Resolve remaining duplicates sharing console_user_id or (slack_team_id, slack_user_id).
DO $$
DECLARE
    dup record;
    conflict_count bigint;
BEGIN
    SELECT count(*) INTO conflict_count
    FROM public.principals a
    JOIN public.principals b
      ON a.id < b.id
     AND a.slack_team_id = b.slack_team_id
     AND a.slack_user_id = b.slack_user_id
    WHERE a.slack_team_id IS NOT NULL AND btrim(a.slack_team_id) <> ''
      AND a.slack_user_id IS NOT NULL AND btrim(a.slack_user_id) <> ''
      AND a.console_user_id IS NOT NULL
      AND b.console_user_id IS NOT NULL
      AND a.console_user_id <> b.console_user_id;
    IF conflict_count > 0 THEN
        RAISE EXCEPTION 'cannot migrate: % principal pairs share a Slack identity with conflicting console_user_id values', conflict_count;
    END IF;

    FOR dup IN
        SELECT first_value(id) OVER (
                   PARTITION BY console_user_id
                   ORDER BY (kind = 'console_user') DESC, (kind = 'slack_dm') DESC, id ASC
               ) AS winner_id,
               first_value(slack_team_id) OVER (
                   PARTITION BY console_user_id
                   ORDER BY (kind = 'console_user') DESC, (kind = 'slack_dm') DESC, id ASC
               ) AS winner_team,
               first_value(slack_user_id) OVER (
                   PARTITION BY console_user_id
                   ORDER BY (kind = 'console_user') DESC, (kind = 'slack_dm') DESC, id ASC
               ) AS winner_user,
               id AS loser_id,
               kind AS loser_kind,
               slack_team_id AS loser_team,
               slack_user_id AS loser_user
        FROM public.principals
        WHERE console_user_id IS NOT NULL
    LOOP
        IF dup.winner_id <> dup.loser_id THEN
            IF dup.loser_user IS NULL OR btrim(dup.loser_user) = ''
               OR (dup.loser_team = dup.winner_team AND dup.loser_user = dup.winner_user)
            THEN
                PERFORM public.merge_user_principal(dup.winner_id, dup.loser_id);
            ELSIF dup.loser_kind = 'slack_dm' THEN
                UPDATE public.principals
                SET kind = 'external_slack_user',
                    console_user_id = NULL,
                    foreign_id = NULL,
                    updated_at = now()
                WHERE id = dup.loser_id;
            ELSE
                UPDATE public.principals
                SET console_user_id = NULL, updated_at = now()
                WHERE id = dup.loser_id;
            END IF;
        END IF;
    END LOOP;

    FOR dup IN
        SELECT first_value(id) OVER (
                   PARTITION BY slack_team_id, slack_user_id
                   ORDER BY (console_user_id IS NOT NULL) DESC, (kind = 'slack_dm') DESC, id ASC
               ) AS winner_id,
               id AS loser_id
        FROM public.principals
        WHERE slack_team_id IS NOT NULL AND btrim(slack_team_id) <> ''
          AND slack_user_id IS NOT NULL AND btrim(slack_user_id) <> ''
    LOOP
        IF dup.winner_id <> dup.loser_id THEN
            PERFORM public.merge_user_principal(dup.winner_id, dup.loser_id);
        END IF;
    END LOOP;
END;
$$;

-- 4. Backfill `users` for home-team `slack_dm` principals with console_user_id IS NULL.
DO $$
DECLARE
    p record;
    matched_user_id bigint;
    existing_holder record;
    clean_email text;
    clean_name text;
BEGIN
    FOR p IN
        SELECT id, name, slack_user_id, slack_team_id, slack_email
        FROM public.principals
        WHERE kind = 'slack_dm'
          AND console_user_id IS NULL
          AND slack_team_id IS NOT NULL
          AND EXISTS (SELECT 1 FROM public.slack_bot_channels c WHERE c.team_id = slack_team_id)
        ORDER BY id
    LOOP
        matched_user_id := NULL;
        clean_email := NULLIF(lower(btrim(COALESCE(p.slack_email, ''))), '');

        IF p.slack_user_id IS NOT NULL AND btrim(p.slack_user_id) <> '' THEN
            SELECT ui.user_id INTO matched_user_id
            FROM public.user_identities ui
            WHERE ui.provider = 'slack'
              AND ui.subject = btrim(p.slack_user_id)
              AND (ui.team_id IS NULL OR ui.team_id = btrim(p.slack_team_id))
            LIMIT 1;
        END IF;

        IF matched_user_id IS NULL
           AND clean_email IS NOT NULL
           AND clean_email <> 'system@centaur.invalid'
           AND position('@' IN clean_email) > 1
        THEN
            SELECT u.id INTO matched_user_id
            FROM public.users u
            WHERE lower(u.email) = clean_email
              AND NOT EXISTS (
                  SELECT 1 FROM public.user_identities conflict
                  WHERE conflict.user_id = u.id
                    AND conflict.provider = 'slack'
                    AND conflict.subject !~ '^\s*$'
                    AND conflict.team_id !~ '^\s*$'
                    AND (lower(btrim(conflict.subject)), lower(btrim(conflict.team_id)))
                        IS DISTINCT FROM (lower(btrim(p.slack_user_id)), lower(btrim(p.slack_team_id)))
              )
            ORDER BY u.id
            LIMIT 1;

            IF matched_user_id IS NULL
               AND NOT EXISTS (SELECT 1 FROM public.users WHERE lower(email) = clean_email)
            THEN
                clean_name := NULLIF(btrim(regexp_replace(COALESCE(p.name, ''), '^Slack DM @', '')), '');
                IF clean_name LIKE 'Slack User %' THEN
                    clean_name := NULL;
                END IF;
                INSERT INTO public.users (email, name, status, admin, created_at, updated_at)
                VALUES (clean_email, clean_name, 'active', false, now() AT TIME ZONE 'UTC', now() AT TIME ZONE 'UTC')
                RETURNING id INTO matched_user_id;
            END IF;
        END IF;

        IF matched_user_id IS NOT NULL THEN
            SELECT id, slack_user_id INTO existing_holder
            FROM public.principals
            WHERE console_user_id = matched_user_id;

            IF FOUND AND existing_holder.id <> p.id THEN
                IF existing_holder.slack_user_id IS NULL OR btrim(existing_holder.slack_user_id) = '' THEN
                    PERFORM public.merge_user_principal(p.id, existing_holder.id);
                END IF;
            ELSE
                UPDATE public.principals
                SET console_user_id = matched_user_id, updated_at = now()
                WHERE id = p.id;
            END IF;
        END IF;
    END LOOP;
END;
$$;

-- 5. Move home-team Slack identities from `principals` into `user_identities`
--    (the single source of truth) with `email_verified = false`. Abort loudly
--    if a principal's Slack subject is already owned by a different user.
DO $$
DECLARE
    conflict_count bigint;
BEGIN
    SELECT count(*) INTO conflict_count
    FROM public.principals p
    JOIN public.user_identities ui
      ON ui.provider = 'slack'
     AND ui.subject = btrim(p.slack_user_id)
     AND ui.user_id <> p.console_user_id
    WHERE p.kind IN ('slack_dm', 'console_user', 'user')
      AND p.console_user_id IS NOT NULL
      AND p.slack_user_id IS NOT NULL AND btrim(p.slack_user_id) <> ''
      AND p.slack_team_id IS NOT NULL AND btrim(p.slack_team_id) <> ''
      AND EXISTS (SELECT 1 FROM public.slack_bot_channels c WHERE c.team_id = p.slack_team_id);
    IF conflict_count > 0 THEN
        RAISE EXCEPTION 'cannot migrate: % principals have a Slack subject owned by a different user in user_identities', conflict_count;
    END IF;
END;
$$;

INSERT INTO public.user_identities (user_id, provider, subject, team_id, email, email_verified, created_at, updated_at)
SELECT p.console_user_id,
       'slack',
       btrim(p.slack_user_id),
       btrim(p.slack_team_id),
       NULLIF(lower(btrim(COALESCE(p.slack_email, ''))), ''),
       false,
       now() AT TIME ZONE 'UTC',
       now() AT TIME ZONE 'UTC'
FROM public.principals p
WHERE p.kind IN ('slack_dm', 'console_user', 'user')
  AND p.console_user_id IS NOT NULL
  AND p.slack_user_id IS NOT NULL AND btrim(p.slack_user_id) <> ''
  AND p.slack_team_id IS NOT NULL AND btrim(p.slack_team_id) <> ''
  AND EXISTS (SELECT 1 FROM public.slack_bot_channels c WHERE c.team_id = p.slack_team_id)
ON CONFLICT (provider, subject) DO NOTHING;

-- 6. Normalize remaining user/legacy rows:
--    - Unlinked slack_dm/console_user/user with Slack IDs -> external_slack_user.
--    - Unlinked slack_dm/console_user/user without Slack IDs -> unknown.
--    - Linked console_user/slack_dm/user -> kind = 'user' with Slack cols & foreign_id cleared.
--    - Non-user kinds never carry console_user_id.
UPDATE public.principals
SET kind = CASE
        WHEN slack_team_id IS NOT NULL AND btrim(slack_team_id) <> ''
         AND slack_user_id IS NOT NULL AND btrim(slack_user_id) <> ''
        THEN 'external_slack_user'
        ELSE 'unknown'
    END,
    foreign_id = CASE
        WHEN slack_team_id IS NOT NULL AND btrim(slack_team_id) <> ''
         AND slack_user_id IS NOT NULL AND btrim(slack_user_id) <> ''
        THEN NULL
        ELSE foreign_id
    END,
    updated_at = now()
WHERE kind IN ('slack_dm', 'console_user', 'user')
  AND console_user_id IS NULL;

UPDATE public.principals
SET kind = 'user',
    foreign_id = NULL,
    slack_user_id = NULL,
    slack_team_id = NULL,
    slack_email = NULL,
    name = CASE
        WHEN name LIKE 'Slack DM @%' THEN NULLIF(btrim(substring(name FROM 11)), '')
        ELSE name
    END,
    updated_at = now()
WHERE kind IN ('console_user', 'slack_dm', 'user')
  AND console_user_id IS NOT NULL;

UPDATE public.principals
SET console_user_id = NULL,
    updated_at = now()
WHERE kind <> 'user'
  AND console_user_id IS NOT NULL;

-- 7. Enforce invariants:
--    - `user` iff `console_user_id IS NOT NULL`, with no Slack identity columns or foreign_id.
--    - Retired kinds (`slack_dm`, `console_user`) cannot be inserted or left behind.
--    - `external_slack_user` is unique on (slack_team_id, slack_user_id).
ALTER TABLE public.principals
    ADD CONSTRAINT principals_user_identity_invariants
    CHECK (
        kind <> 'user' OR (
            console_user_id IS NOT NULL
            AND foreign_id IS NULL
            AND slack_user_id IS NULL
            AND slack_team_id IS NULL
            AND slack_email IS NULL
        )
    );

ALTER TABLE public.principals
    ADD CONSTRAINT principals_console_user_only_on_user
    CHECK (console_user_id IS NULL OR kind = 'user');

ALTER TABLE public.principals
    ADD CONSTRAINT principals_no_legacy_user_kinds
    CHECK (kind NOT IN ('slack_dm', 'console_user'));

DROP INDEX IF EXISTS public.index_principals_on_console_user_id;
CREATE UNIQUE INDEX index_principals_on_console_user_id_unique
    ON public.principals USING btree (console_user_id)
    WHERE console_user_id IS NOT NULL;

CREATE UNIQUE INDEX index_principals_on_external_slack_identity_unique
    ON public.principals USING btree (slack_team_id, slack_user_id)
    WHERE kind = 'external_slack_user'
      AND slack_team_id IS NOT NULL AND btrim(slack_team_id) <> ''
      AND slack_user_id IS NOT NULL AND btrim(slack_user_id) <> '';

-- Drop the one-shot migration helper so no permanent stored procedure remains.
DROP FUNCTION public.merge_user_principal(bigint, bigint);
