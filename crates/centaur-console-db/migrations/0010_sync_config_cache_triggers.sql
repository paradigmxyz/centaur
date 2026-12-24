-- Maintain `principals.sync_config_cache_version` via Postgres triggers instead
-- of manual application-side invalidation calls.
--
-- Fan-out tables use `FOR EACH STATEMENT` triggers with transition tables so
-- bulk statements (e.g. replacing a role's channel permissions or deleting a
-- role) bump each affected principal at most once per statement and lock
-- principal rows in deterministic `ORDER BY id` order to prevent deadlocks.

-- Helper: lock and bump a deduplicated set of principals in deterministic order.
CREATE OR REPLACE FUNCTION public.bump_sync_config_principals(p_ids bigint[])
RETURNS void
LANGUAGE plpgsql
AS $$
BEGIN
    IF p_ids IS NULL OR array_length(p_ids, 1) IS NULL THEN
        RETURN;
    END IF;

    PERFORM 1
    FROM public.principals
    WHERE id = ANY(p_ids)
    ORDER BY id
    FOR NO KEY UPDATE;

    UPDATE public.principals
    SET sync_config_cache_version = sync_config_cache_version + 1
    WHERE id = ANY(p_ids);
END;
$$;

-- Helper: bump every principal directly named or holding any listed role.
CREATE OR REPLACE FUNCTION public.bump_sync_config_for_grantees(
    p_principal_ids bigint[],
    p_role_ids bigint[]
)
RETURNS void
LANGUAGE plpgsql
AS $$
DECLARE
    affected bigint[];
BEGIN
    SELECT array_agg(DISTINCT pid) INTO affected
    FROM (
        SELECT unnest(COALESCE(p_principal_ids, ARRAY[]::bigint[])) AS pid
        UNION
        SELECT pr.principal_id AS pid
        FROM public.principal_roles pr
        WHERE pr.role_id = ANY(COALESCE(p_role_ids, ARRAY[]::bigint[]))
    ) ids
    WHERE pid IS NOT NULL;

    PERFORM public.bump_sync_config_principals(affected);
END;
$$;

-- Helper: bump every principal reachable through grants of any listed secret IDs.
CREATE OR REPLACE FUNCTION public.bump_sync_config_for_secrets(
    p_grant_column text,
    p_secret_ids bigint[]
)
RETURNS void
LANGUAGE plpgsql
AS $$
DECLARE
    affected bigint[];
BEGIN
    IF p_secret_ids IS NULL OR array_length(p_secret_ids, 1) IS NULL THEN
        RETURN;
    END IF;

    EXECUTE format(
        'SELECT array_agg(DISTINCT pid)
         FROM (
             SELECT principal_id AS pid FROM public.grants
             WHERE %I = ANY($1) AND principal_id IS NOT NULL
             UNION
             SELECT pr.principal_id AS pid FROM public.principal_roles pr
             WHERE pr.role_id IN (
                 SELECT role_id FROM public.grants
                 WHERE %I = ANY($1) AND role_id IS NOT NULL
             )
         ) ids',
        p_grant_column,
        p_grant_column
    )
    INTO affected
    USING p_secret_ids;

    PERFORM public.bump_sync_config_principals(affected);
END;
$$;

-- Helper: bump every principal reachable through `broker_credentials` IDs
-- (via either `secret_sources.broker_credential_id` or `static_secrets.broker_credential_id`).
CREATE OR REPLACE FUNCTION public.bump_sync_config_for_broker_credentials(
    p_credential_ids bigint[]
)
RETURNS void
LANGUAGE plpgsql
AS $$
DECLARE
    affected bigint[];
BEGIN
    IF p_credential_ids IS NULL OR array_length(p_credential_ids, 1) IS NULL THEN
        RETURN;
    END IF;

    WITH owner_grants AS (
        SELECT g.principal_id, g.role_id
        FROM public.secret_sources s
        JOIN public.grants g
          ON g.static_secret_id = s.static_secret_id
          OR g.gcp_auth_secret_id = s.gcp_auth_secret_id
          OR g.gcp_id_token_secret_id = s.gcp_id_token_secret_id
          OR g.aws_auth_secret_id = s.aws_auth_secret_id
          OR g.oauth_token_secret_id = s.oauth_token_secret_id
          OR g.pg_dsn_secret_id = s.pg_dsn_secret_id
          OR g.hmac_secret_id = s.hmac_secret_id
          OR g.ssh_key_secret_id = s.ssh_key_secret_id
        WHERE s.source_type = 'token_broker'
          AND s.broker_credential_id = ANY(p_credential_ids)
        UNION
        SELECT g.principal_id, g.role_id
        FROM public.static_secrets ss
        JOIN public.grants g ON g.static_secret_id = ss.id
        WHERE ss.broker_credential_id = ANY(p_credential_ids)
    )
    SELECT array_agg(DISTINCT pid) INTO affected
    FROM (
        SELECT principal_id AS pid FROM owner_grants WHERE principal_id IS NOT NULL
        UNION
        SELECT pr.principal_id AS pid
        FROM public.principal_roles pr
        JOIN owner_grants og ON og.role_id = pr.role_id
    ) ids;

    PERFORM public.bump_sync_config_principals(affected);
END;
$$;

-- 1. `principals` (BEFORE UPDATE FOR EACH ROW): bump in-place with zero extra queries.
CREATE OR REPLACE FUNCTION public.trg_principals_bump_sync_config()
RETURNS trigger
LANGUAGE plpgsql
AS $$
BEGIN
    IF NEW.name IS DISTINCT FROM OLD.name
       OR NEW.labels IS DISTINCT FROM OLD.labels
       OR NEW.kind IS DISTINCT FROM OLD.kind
       OR NEW.slack_user_id IS DISTINCT FROM OLD.slack_user_id
       OR NEW.slack_channel_id IS DISTINCT FROM OLD.slack_channel_id
       OR NEW.slack_team_id IS DISTINCT FROM OLD.slack_team_id
       OR NEW.slack_email IS DISTINCT FROM OLD.slack_email
       OR NEW.console_user_id IS DISTINCT FROM OLD.console_user_id
       OR NEW.sandbox_sessions_read_enabled IS DISTINCT FROM OLD.sandbox_sessions_read_enabled
       OR NEW.sandbox_workflows_read_enabled IS DISTINCT FROM OLD.sandbox_workflows_read_enabled
       OR NEW.sandbox_workflows_write_enabled IS DISTINCT FROM OLD.sandbox_workflows_write_enabled
    THEN
        NEW.sync_config_cache_version := OLD.sync_config_cache_version + 1;
    END IF;
    RETURN NEW;
END;
$$;

CREATE TRIGGER trg_principals_sync_config_version
    BEFORE UPDATE ON public.principals
    FOR EACH ROW
    EXECUTE FUNCTION public.trg_principals_bump_sync_config();

-- 2. `principal_roles` (statement-level).
CREATE OR REPLACE FUNCTION public.trg_principal_roles_insert_sync_config()
RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE affected bigint[];
BEGIN
    SELECT array_agg(DISTINCT principal_id) INTO affected FROM new_rows;
    PERFORM public.bump_sync_config_principals(affected);
    RETURN NULL;
END;
$$;

CREATE OR REPLACE FUNCTION public.trg_principal_roles_delete_sync_config()
RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE affected bigint[];
BEGIN
    SELECT array_agg(DISTINCT principal_id) INTO affected FROM old_rows;
    PERFORM public.bump_sync_config_principals(affected);
    RETURN NULL;
END;
$$;

CREATE OR REPLACE FUNCTION public.trg_principal_roles_update_sync_config()
RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE affected bigint[];
BEGIN
    SELECT array_agg(DISTINCT pid) INTO affected
    FROM (
        SELECT principal_id AS pid FROM old_rows
        UNION
        SELECT principal_id AS pid FROM new_rows
    ) ids;
    PERFORM public.bump_sync_config_principals(affected);
    RETURN NULL;
END;
$$;

CREATE TRIGGER trg_principal_roles_ins_sync_config
    AFTER INSERT ON public.principal_roles
    REFERENCING NEW TABLE AS new_rows
    FOR EACH STATEMENT EXECUTE FUNCTION public.trg_principal_roles_insert_sync_config();

CREATE TRIGGER trg_principal_roles_del_sync_config
    AFTER DELETE ON public.principal_roles
    REFERENCING OLD TABLE AS old_rows
    FOR EACH STATEMENT EXECUTE FUNCTION public.trg_principal_roles_delete_sync_config();

CREATE TRIGGER trg_principal_roles_upd_sync_config
    AFTER UPDATE ON public.principal_roles
    REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows
    FOR EACH STATEMENT EXECUTE FUNCTION public.trg_principal_roles_update_sync_config();

-- 3. `grants` (statement-level).
CREATE OR REPLACE FUNCTION public.trg_grants_insert_sync_config()
RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE p_ids bigint[]; r_ids bigint[];
BEGIN
    SELECT array_agg(DISTINCT principal_id) FILTER (WHERE principal_id IS NOT NULL),
           array_agg(DISTINCT role_id) FILTER (WHERE role_id IS NOT NULL)
    INTO p_ids, r_ids
    FROM new_rows;
    PERFORM public.bump_sync_config_for_grantees(p_ids, r_ids);
    RETURN NULL;
END;
$$;

CREATE OR REPLACE FUNCTION public.trg_grants_delete_sync_config()
RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE p_ids bigint[]; r_ids bigint[];
BEGIN
    SELECT array_agg(DISTINCT principal_id) FILTER (WHERE principal_id IS NOT NULL),
           array_agg(DISTINCT role_id) FILTER (WHERE role_id IS NOT NULL)
    INTO p_ids, r_ids
    FROM old_rows;
    PERFORM public.bump_sync_config_for_grantees(p_ids, r_ids);
    RETURN NULL;
END;
$$;

CREATE OR REPLACE FUNCTION public.trg_grants_update_sync_config()
RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE p_ids bigint[]; r_ids bigint[];
BEGIN
    SELECT array_agg(DISTINCT pid) FILTER (WHERE pid IS NOT NULL),
           array_agg(DISTINCT rid) FILTER (WHERE rid IS NOT NULL)
    INTO p_ids, r_ids
    FROM (
        SELECT principal_id AS pid, role_id AS rid FROM old_rows
        UNION ALL
        SELECT principal_id AS pid, role_id AS rid FROM new_rows
    ) rows;
    PERFORM public.bump_sync_config_for_grantees(p_ids, r_ids);
    RETURN NULL;
END;
$$;

CREATE TRIGGER trg_grants_ins_sync_config
    AFTER INSERT ON public.grants
    REFERENCING NEW TABLE AS new_rows
    FOR EACH STATEMENT EXECUTE FUNCTION public.trg_grants_insert_sync_config();

CREATE TRIGGER trg_grants_del_sync_config
    AFTER DELETE ON public.grants
    REFERENCING OLD TABLE AS old_rows
    FOR EACH STATEMENT EXECUTE FUNCTION public.trg_grants_delete_sync_config();

CREATE TRIGGER trg_grants_upd_sync_config
    AFTER UPDATE ON public.grants
    REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows
    FOR EACH STATEMENT EXECUTE FUNCTION public.trg_grants_update_sync_config();

-- 4. `slack_channel_permissions` (statement-level).
CREATE OR REPLACE FUNCTION public.trg_slack_perms_insert_sync_config()
RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE p_ids bigint[]; r_ids bigint[];
BEGIN
    SELECT array_agg(DISTINCT principal_id) FILTER (WHERE principal_id IS NOT NULL),
           array_agg(DISTINCT role_id) FILTER (WHERE role_id IS NOT NULL)
    INTO p_ids, r_ids
    FROM new_rows;
    PERFORM public.bump_sync_config_for_grantees(p_ids, r_ids);
    RETURN NULL;
END;
$$;

CREATE OR REPLACE FUNCTION public.trg_slack_perms_delete_sync_config()
RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE p_ids bigint[]; r_ids bigint[];
BEGIN
    SELECT array_agg(DISTINCT principal_id) FILTER (WHERE principal_id IS NOT NULL),
           array_agg(DISTINCT role_id) FILTER (WHERE role_id IS NOT NULL)
    INTO p_ids, r_ids
    FROM old_rows;
    PERFORM public.bump_sync_config_for_grantees(p_ids, r_ids);
    RETURN NULL;
END;
$$;

CREATE OR REPLACE FUNCTION public.trg_slack_perms_update_sync_config()
RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE p_ids bigint[]; r_ids bigint[];
BEGIN
    SELECT array_agg(DISTINCT pid) FILTER (WHERE pid IS NOT NULL),
           array_agg(DISTINCT rid) FILTER (WHERE rid IS NOT NULL)
    INTO p_ids, r_ids
    FROM (
        SELECT principal_id AS pid, role_id AS rid FROM old_rows
        UNION ALL
        SELECT principal_id AS pid, role_id AS rid FROM new_rows
    ) rows;
    PERFORM public.bump_sync_config_for_grantees(p_ids, r_ids);
    RETURN NULL;
END;
$$;

CREATE TRIGGER trg_slack_perms_ins_sync_config
    AFTER INSERT ON public.slack_channel_permissions
    REFERENCING NEW TABLE AS new_rows
    FOR EACH STATEMENT EXECUTE FUNCTION public.trg_slack_perms_insert_sync_config();

CREATE TRIGGER trg_slack_perms_del_sync_config
    AFTER DELETE ON public.slack_channel_permissions
    REFERENCING OLD TABLE AS old_rows
    FOR EACH STATEMENT EXECUTE FUNCTION public.trg_slack_perms_delete_sync_config();

CREATE TRIGGER trg_slack_perms_upd_sync_config
    AFTER UPDATE ON public.slack_channel_permissions
    REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows
    FOR EACH STATEMENT EXECUTE FUNCTION public.trg_slack_perms_update_sync_config();

-- 5. Secret tables (statement-level AFTER UPDATE; deletes remove grants first,
--    which fires the `grants` delete trigger).
CREATE OR REPLACE FUNCTION public.trg_secret_table_update_sync_config()
RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    grant_col text := TG_ARGV[0];
    s_ids bigint[];
BEGIN
    SELECT array_agg(DISTINCT id) INTO s_ids FROM new_rows;
    PERFORM public.bump_sync_config_for_secrets(grant_col, s_ids);
    RETURN NULL;
END;
$$;

CREATE TRIGGER trg_static_secrets_upd_sync_config
    AFTER UPDATE ON public.static_secrets
    REFERENCING NEW TABLE AS new_rows
    FOR EACH STATEMENT EXECUTE FUNCTION public.trg_secret_table_update_sync_config('static_secret_id');

CREATE TRIGGER trg_gcp_auth_secrets_upd_sync_config
    AFTER UPDATE ON public.gcp_auth_secrets
    REFERENCING NEW TABLE AS new_rows
    FOR EACH STATEMENT EXECUTE FUNCTION public.trg_secret_table_update_sync_config('gcp_auth_secret_id');

CREATE TRIGGER trg_gcp_id_token_secrets_upd_sync_config
    AFTER UPDATE ON public.gcp_id_token_secrets
    REFERENCING NEW TABLE AS new_rows
    FOR EACH STATEMENT EXECUTE FUNCTION public.trg_secret_table_update_sync_config('gcp_id_token_secret_id');

CREATE TRIGGER trg_aws_auth_secrets_upd_sync_config
    AFTER UPDATE ON public.aws_auth_secrets
    REFERENCING NEW TABLE AS new_rows
    FOR EACH STATEMENT EXECUTE FUNCTION public.trg_secret_table_update_sync_config('aws_auth_secret_id');

CREATE TRIGGER trg_oauth_token_secrets_upd_sync_config
    AFTER UPDATE ON public.oauth_token_secrets
    REFERENCING NEW TABLE AS new_rows
    FOR EACH STATEMENT EXECUTE FUNCTION public.trg_secret_table_update_sync_config('oauth_token_secret_id');

CREATE TRIGGER trg_pg_dsn_secrets_upd_sync_config
    AFTER UPDATE ON public.pg_dsn_secrets
    REFERENCING NEW TABLE AS new_rows
    FOR EACH STATEMENT EXECUTE FUNCTION public.trg_secret_table_update_sync_config('pg_dsn_secret_id');

CREATE TRIGGER trg_hmac_secrets_upd_sync_config
    AFTER UPDATE ON public.hmac_secrets
    REFERENCING NEW TABLE AS new_rows
    FOR EACH STATEMENT EXECUTE FUNCTION public.trg_secret_table_update_sync_config('hmac_secret_id');

CREATE TRIGGER trg_ssh_key_secrets_upd_sync_config
    AFTER UPDATE ON public.ssh_key_secrets
    REFERENCING NEW TABLE AS new_rows
    FOR EACH STATEMENT EXECUTE FUNCTION public.trg_secret_table_update_sync_config('ssh_key_secret_id');

-- 6. `secret_sources` (statement-level; on UPDATE covers both OLD and NEW owners).
CREATE OR REPLACE FUNCTION public.trg_secret_sources_insert_sync_config()
RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE affected bigint[];
BEGIN
    WITH affected_grants AS (
        SELECT g.principal_id, g.role_id FROM public.grants g
        WHERE g.static_secret_id IN (SELECT static_secret_id FROM new_rows WHERE static_secret_id IS NOT NULL)
           OR g.gcp_auth_secret_id IN (SELECT gcp_auth_secret_id FROM new_rows WHERE gcp_auth_secret_id IS NOT NULL)
           OR g.gcp_id_token_secret_id IN (SELECT gcp_id_token_secret_id FROM new_rows WHERE gcp_id_token_secret_id IS NOT NULL)
           OR g.aws_auth_secret_id IN (SELECT aws_auth_secret_id FROM new_rows WHERE aws_auth_secret_id IS NOT NULL)
           OR g.oauth_token_secret_id IN (SELECT oauth_token_secret_id FROM new_rows WHERE oauth_token_secret_id IS NOT NULL)
           OR g.pg_dsn_secret_id IN (SELECT pg_dsn_secret_id FROM new_rows WHERE pg_dsn_secret_id IS NOT NULL)
           OR g.hmac_secret_id IN (SELECT hmac_secret_id FROM new_rows WHERE hmac_secret_id IS NOT NULL)
           OR g.ssh_key_secret_id IN (SELECT ssh_key_secret_id FROM new_rows WHERE ssh_key_secret_id IS NOT NULL)
    )
    SELECT array_agg(DISTINCT pid) INTO affected
    FROM (
        SELECT principal_id AS pid FROM affected_grants WHERE principal_id IS NOT NULL
        UNION
        SELECT pr.principal_id AS pid FROM public.principal_roles pr
        JOIN affected_grants ag ON ag.role_id = pr.role_id
    ) ids;
    PERFORM public.bump_sync_config_principals(affected);
    RETURN NULL;
END;
$$;

CREATE OR REPLACE FUNCTION public.trg_secret_sources_delete_sync_config()
RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE affected bigint[];
BEGIN
    WITH affected_grants AS (
        SELECT g.principal_id, g.role_id FROM public.grants g
        WHERE g.static_secret_id IN (SELECT static_secret_id FROM old_rows WHERE static_secret_id IS NOT NULL)
           OR g.gcp_auth_secret_id IN (SELECT gcp_auth_secret_id FROM old_rows WHERE gcp_auth_secret_id IS NOT NULL)
           OR g.gcp_id_token_secret_id IN (SELECT gcp_id_token_secret_id FROM old_rows WHERE gcp_id_token_secret_id IS NOT NULL)
           OR g.aws_auth_secret_id IN (SELECT aws_auth_secret_id FROM old_rows WHERE aws_auth_secret_id IS NOT NULL)
           OR g.oauth_token_secret_id IN (SELECT oauth_token_secret_id FROM old_rows WHERE oauth_token_secret_id IS NOT NULL)
           OR g.pg_dsn_secret_id IN (SELECT pg_dsn_secret_id FROM old_rows WHERE pg_dsn_secret_id IS NOT NULL)
           OR g.hmac_secret_id IN (SELECT hmac_secret_id FROM old_rows WHERE hmac_secret_id IS NOT NULL)
           OR g.ssh_key_secret_id IN (SELECT ssh_key_secret_id FROM old_rows WHERE ssh_key_secret_id IS NOT NULL)
    )
    SELECT array_agg(DISTINCT pid) INTO affected
    FROM (
        SELECT principal_id AS pid FROM affected_grants WHERE principal_id IS NOT NULL
        UNION
        SELECT pr.principal_id AS pid FROM public.principal_roles pr
        JOIN affected_grants ag ON ag.role_id = pr.role_id
    ) ids;
    PERFORM public.bump_sync_config_principals(affected);
    RETURN NULL;
END;
$$;

CREATE OR REPLACE FUNCTION public.trg_secret_sources_update_sync_config()
RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE affected bigint[];
BEGIN
    WITH touched AS (
        SELECT static_secret_id, gcp_auth_secret_id, gcp_id_token_secret_id, aws_auth_secret_id,
               oauth_token_secret_id, pg_dsn_secret_id, hmac_secret_id, ssh_key_secret_id
        FROM old_rows
        UNION ALL
        SELECT static_secret_id, gcp_auth_secret_id, gcp_id_token_secret_id, aws_auth_secret_id,
               oauth_token_secret_id, pg_dsn_secret_id, hmac_secret_id, ssh_key_secret_id
        FROM new_rows
    ),
    affected_grants AS (
        SELECT g.principal_id, g.role_id FROM public.grants g
        WHERE g.static_secret_id IN (SELECT static_secret_id FROM touched WHERE static_secret_id IS NOT NULL)
           OR g.gcp_auth_secret_id IN (SELECT gcp_auth_secret_id FROM touched WHERE gcp_auth_secret_id IS NOT NULL)
           OR g.gcp_id_token_secret_id IN (SELECT gcp_id_token_secret_id FROM touched WHERE gcp_id_token_secret_id IS NOT NULL)
           OR g.aws_auth_secret_id IN (SELECT aws_auth_secret_id FROM touched WHERE aws_auth_secret_id IS NOT NULL)
           OR g.oauth_token_secret_id IN (SELECT oauth_token_secret_id FROM touched WHERE oauth_token_secret_id IS NOT NULL)
           OR g.pg_dsn_secret_id IN (SELECT pg_dsn_secret_id FROM touched WHERE pg_dsn_secret_id IS NOT NULL)
           OR g.hmac_secret_id IN (SELECT hmac_secret_id FROM touched WHERE hmac_secret_id IS NOT NULL)
           OR g.ssh_key_secret_id IN (SELECT ssh_key_secret_id FROM touched WHERE ssh_key_secret_id IS NOT NULL)
    )
    SELECT array_agg(DISTINCT pid) INTO affected
    FROM (
        SELECT principal_id AS pid FROM affected_grants WHERE principal_id IS NOT NULL
        UNION
        SELECT pr.principal_id AS pid FROM public.principal_roles pr
        JOIN affected_grants ag ON ag.role_id = pr.role_id
    ) ids;
    PERFORM public.bump_sync_config_principals(affected);
    RETURN NULL;
END;
$$;

CREATE TRIGGER trg_secret_sources_ins_sync_config
    AFTER INSERT ON public.secret_sources
    REFERENCING NEW TABLE AS new_rows
    FOR EACH STATEMENT EXECUTE FUNCTION public.trg_secret_sources_insert_sync_config();

CREATE TRIGGER trg_secret_sources_del_sync_config
    AFTER DELETE ON public.secret_sources
    REFERENCING OLD TABLE AS old_rows
    FOR EACH STATEMENT EXECUTE FUNCTION public.trg_secret_sources_delete_sync_config();

CREATE TRIGGER trg_secret_sources_upd_sync_config
    AFTER UPDATE ON public.secret_sources
    REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows
    FOR EACH STATEMENT EXECUTE FUNCTION public.trg_secret_sources_update_sync_config();

-- 7. `request_rules` (statement-level; on UPDATE covers both OLD and NEW owners).
CREATE OR REPLACE FUNCTION public.trg_request_rules_insert_sync_config()
RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE affected bigint[];
BEGIN
    WITH affected_grants AS (
        SELECT g.principal_id, g.role_id FROM public.grants g
        WHERE g.static_secret_id IN (SELECT static_secret_id FROM new_rows WHERE static_secret_id IS NOT NULL)
           OR g.gcp_auth_secret_id IN (SELECT gcp_auth_secret_id FROM new_rows WHERE gcp_auth_secret_id IS NOT NULL)
           OR g.gcp_id_token_secret_id IN (SELECT gcp_id_token_secret_id FROM new_rows WHERE gcp_id_token_secret_id IS NOT NULL)
           OR g.aws_auth_secret_id IN (SELECT aws_auth_secret_id FROM new_rows WHERE aws_auth_secret_id IS NOT NULL)
           OR g.oauth_token_secret_id IN (SELECT oauth_token_secret_id FROM new_rows WHERE oauth_token_secret_id IS NOT NULL)
           OR g.hmac_secret_id IN (SELECT hmac_secret_id FROM new_rows WHERE hmac_secret_id IS NOT NULL)
    )
    SELECT array_agg(DISTINCT pid) INTO affected
    FROM (
        SELECT principal_id AS pid FROM affected_grants WHERE principal_id IS NOT NULL
        UNION
        SELECT pr.principal_id AS pid FROM public.principal_roles pr
        JOIN affected_grants ag ON ag.role_id = pr.role_id
    ) ids;
    PERFORM public.bump_sync_config_principals(affected);
    RETURN NULL;
END;
$$;

CREATE OR REPLACE FUNCTION public.trg_request_rules_delete_sync_config()
RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE affected bigint[];
BEGIN
    WITH affected_grants AS (
        SELECT g.principal_id, g.role_id FROM public.grants g
        WHERE g.static_secret_id IN (SELECT static_secret_id FROM old_rows WHERE static_secret_id IS NOT NULL)
           OR g.gcp_auth_secret_id IN (SELECT gcp_auth_secret_id FROM old_rows WHERE gcp_auth_secret_id IS NOT NULL)
           OR g.gcp_id_token_secret_id IN (SELECT gcp_id_token_secret_id FROM old_rows WHERE gcp_id_token_secret_id IS NOT NULL)
           OR g.aws_auth_secret_id IN (SELECT aws_auth_secret_id FROM old_rows WHERE aws_auth_secret_id IS NOT NULL)
           OR g.oauth_token_secret_id IN (SELECT oauth_token_secret_id FROM old_rows WHERE oauth_token_secret_id IS NOT NULL)
           OR g.hmac_secret_id IN (SELECT hmac_secret_id FROM old_rows WHERE hmac_secret_id IS NOT NULL)
    )
    SELECT array_agg(DISTINCT pid) INTO affected
    FROM (
        SELECT principal_id AS pid FROM affected_grants WHERE principal_id IS NOT NULL
        UNION
        SELECT pr.principal_id AS pid FROM public.principal_roles pr
        JOIN affected_grants ag ON ag.role_id = pr.role_id
    ) ids;
    PERFORM public.bump_sync_config_principals(affected);
    RETURN NULL;
END;
$$;

CREATE OR REPLACE FUNCTION public.trg_request_rules_update_sync_config()
RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE affected bigint[];
BEGIN
    WITH touched AS (
        SELECT static_secret_id, gcp_auth_secret_id, gcp_id_token_secret_id,
               aws_auth_secret_id, oauth_token_secret_id, hmac_secret_id
        FROM old_rows
        UNION ALL
        SELECT static_secret_id, gcp_auth_secret_id, gcp_id_token_secret_id,
               aws_auth_secret_id, oauth_token_secret_id, hmac_secret_id
        FROM new_rows
    ),
    affected_grants AS (
        SELECT g.principal_id, g.role_id FROM public.grants g
        WHERE g.static_secret_id IN (SELECT static_secret_id FROM touched WHERE static_secret_id IS NOT NULL)
           OR g.gcp_auth_secret_id IN (SELECT gcp_auth_secret_id FROM touched WHERE gcp_auth_secret_id IS NOT NULL)
           OR g.gcp_id_token_secret_id IN (SELECT gcp_id_token_secret_id FROM touched WHERE gcp_id_token_secret_id IS NOT NULL)
           OR g.aws_auth_secret_id IN (SELECT aws_auth_secret_id FROM touched WHERE aws_auth_secret_id IS NOT NULL)
           OR g.oauth_token_secret_id IN (SELECT oauth_token_secret_id FROM touched WHERE oauth_token_secret_id IS NOT NULL)
           OR g.hmac_secret_id IN (SELECT hmac_secret_id FROM touched WHERE hmac_secret_id IS NOT NULL)
    )
    SELECT array_agg(DISTINCT pid) INTO affected
    FROM (
        SELECT principal_id AS pid FROM affected_grants WHERE principal_id IS NOT NULL
        UNION
        SELECT pr.principal_id AS pid FROM public.principal_roles pr
        JOIN affected_grants ag ON ag.role_id = pr.role_id
    ) ids;
    PERFORM public.bump_sync_config_principals(affected);
    RETURN NULL;
END;
$$;

CREATE TRIGGER trg_request_rules_ins_sync_config
    AFTER INSERT ON public.request_rules
    REFERENCING NEW TABLE AS new_rows
    FOR EACH STATEMENT EXECUTE FUNCTION public.trg_request_rules_insert_sync_config();

CREATE TRIGGER trg_request_rules_del_sync_config
    AFTER DELETE ON public.request_rules
    REFERENCING OLD TABLE AS old_rows
    FOR EACH STATEMENT EXECUTE FUNCTION public.trg_request_rules_delete_sync_config();

CREATE TRIGGER trg_request_rules_upd_sync_config
    AFTER UPDATE ON public.request_rules
    REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows
    FOR EACH STATEMENT EXECUTE FUNCTION public.trg_request_rules_update_sync_config();

-- 8. `broker_credentials` (statement-level AFTER UPDATE; ignores retry-only updates).
CREATE OR REPLACE FUNCTION public.trg_broker_credentials_update_sync_config()
RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE cred_ids bigint[];
BEGIN
    SELECT array_agg(DISTINCT n.id) INTO cred_ids
    FROM new_rows n
    JOIN old_rows o ON o.id = n.id
    WHERE n.access_token IS DISTINCT FROM o.access_token
       OR n.dead IS DISTINCT FROM o.dead
       OR n.last_refresh IS DISTINCT FROM o.last_refresh
       OR n.expires_at IS DISTINCT FROM o.expires_at
       OR n.oauth_app_id IS DISTINCT FROM o.oauth_app_id
       OR n.created_by_id IS DISTINCT FROM o.created_by_id;

    PERFORM public.bump_sync_config_for_broker_credentials(cred_ids);
    RETURN NULL;
END;
$$;

CREATE TRIGGER trg_broker_credentials_upd_sync_config
    AFTER UPDATE ON public.broker_credentials
    REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows
    FOR EACH STATEMENT EXECUTE FUNCTION public.trg_broker_credentials_update_sync_config();

-- 9. `oauth_apps` (statement-level AFTER UPDATE on delivery eligibility flags).
CREATE OR REPLACE FUNCTION public.trg_oauth_apps_update_sync_config()
RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE cred_ids bigint[];
BEGIN
    SELECT array_agg(DISTINCT bc.id) INTO cred_ids
    FROM new_rows n
    JOIN old_rows o ON o.id = n.id
    JOIN public.broker_credentials bc ON bc.oauth_app_id = n.id
    WHERE n.owner_only IS DISTINCT FROM o.owner_only
       OR n.shared IS DISTINCT FROM o.shared
       OR n.enabled IS DISTINCT FROM o.enabled;

    PERFORM public.bump_sync_config_for_broker_credentials(cred_ids);
    RETURN NULL;
END;
$$;

CREATE TRIGGER trg_oauth_apps_upd_sync_config
    AFTER UPDATE ON public.oauth_apps
    REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows
    FOR EACH STATEMENT EXECUTE FUNCTION public.trg_oauth_apps_update_sync_config();
