-- Maintain `principals.sync_config_cache_version` via Postgres triggers instead
-- of manual application-side invalidation calls. Any write to a table that
-- affects a principal's proxy sync configuration automatically bumps the
-- affected principals' cache versions within the same transaction.

-- Helper: bump every principal directly named or holding `p_role_id`.
CREATE OR REPLACE FUNCTION public.bump_sync_config_for_grantee(
    p_principal_id bigint,
    p_role_id bigint
)
RETURNS void
LANGUAGE plpgsql
AS $$
BEGIN
    IF p_principal_id IS NOT NULL THEN
        UPDATE public.principals
        SET sync_config_cache_version = sync_config_cache_version + 1
        WHERE id = p_principal_id;
    ELSIF p_role_id IS NOT NULL THEN
        UPDATE public.principals
        SET sync_config_cache_version = sync_config_cache_version + 1
        WHERE id IN (
            SELECT principal_id
            FROM public.principal_roles
            WHERE role_id = p_role_id
        );
    END IF;
END;
$$;

-- Helper: bump every principal reachable through grants of a secret.
CREATE OR REPLACE FUNCTION public.bump_sync_config_for_secret(
    p_grant_column text,
    p_secret_id bigint
)
RETURNS void
LANGUAGE plpgsql
AS $$
BEGIN
    IF p_secret_id IS NULL THEN
        RETURN;
    END IF;
    EXECUTE format(
        'UPDATE public.principals
         SET sync_config_cache_version = sync_config_cache_version + 1
         WHERE id IN (
             SELECT principal_id FROM public.grants
             WHERE %I = $1 AND principal_id IS NOT NULL
             UNION
             SELECT pr.principal_id FROM public.principal_roles pr
             WHERE pr.role_id IN (
                 SELECT role_id FROM public.grants
                 WHERE %I = $1 AND role_id IS NOT NULL
             )
         )',
        p_grant_column,
        p_grant_column
    )
    USING p_secret_id;
END;
$$;

-- 1. `principals` (BEFORE UPDATE): bump in-place when any sync-relevant column changes.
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

-- 2. `principal_roles`: bump the principal whenever a role is assigned/removed.
CREATE OR REPLACE FUNCTION public.trg_principal_roles_bump_sync_config()
RETURNS trigger
LANGUAGE plpgsql
AS $$
BEGIN
    IF TG_OP = 'INSERT' THEN
        PERFORM public.bump_sync_config_for_grantee(NEW.principal_id, NULL);
    ELSIF TG_OP = 'DELETE' THEN
        PERFORM public.bump_sync_config_for_grantee(OLD.principal_id, NULL);
    ELSIF TG_OP = 'UPDATE' THEN
        IF NEW.principal_id IS DISTINCT FROM OLD.principal_id
           OR NEW.role_id IS DISTINCT FROM OLD.role_id
        THEN
            PERFORM public.bump_sync_config_for_grantee(OLD.principal_id, NULL);
            IF NEW.principal_id IS DISTINCT FROM OLD.principal_id THEN
                PERFORM public.bump_sync_config_for_grantee(NEW.principal_id, NULL);
            END IF;
        END IF;
    END IF;
    RETURN NULL;
END;
$$;

CREATE TRIGGER trg_principal_roles_sync_config_version
    AFTER INSERT OR UPDATE OR DELETE ON public.principal_roles
    FOR EACH ROW
    EXECUTE FUNCTION public.trg_principal_roles_bump_sync_config();

-- 3. `grants`: bump the grantee (principal or role's principals) on grant changes.
CREATE OR REPLACE FUNCTION public.trg_grants_bump_sync_config()
RETURNS trigger
LANGUAGE plpgsql
AS $$
BEGIN
    IF TG_OP = 'INSERT' THEN
        PERFORM public.bump_sync_config_for_grantee(NEW.principal_id, NEW.role_id);
    ELSIF TG_OP = 'DELETE' THEN
        PERFORM public.bump_sync_config_for_grantee(OLD.principal_id, OLD.role_id);
    ELSIF TG_OP = 'UPDATE' THEN
        IF NEW.principal_id IS DISTINCT FROM OLD.principal_id
           OR NEW.role_id IS DISTINCT FROM OLD.role_id
           OR NEW.priority IS DISTINCT FROM OLD.priority
           OR NEW.static_secret_id IS DISTINCT FROM OLD.static_secret_id
           OR NEW.gcp_auth_secret_id IS DISTINCT FROM OLD.gcp_auth_secret_id
           OR NEW.gcp_id_token_secret_id IS DISTINCT FROM OLD.gcp_id_token_secret_id
           OR NEW.aws_auth_secret_id IS DISTINCT FROM OLD.aws_auth_secret_id
           OR NEW.oauth_token_secret_id IS DISTINCT FROM OLD.oauth_token_secret_id
           OR NEW.pg_dsn_secret_id IS DISTINCT FROM OLD.pg_dsn_secret_id
           OR NEW.hmac_secret_id IS DISTINCT FROM OLD.hmac_secret_id
           OR NEW.ssh_key_secret_id IS DISTINCT FROM OLD.ssh_key_secret_id
        THEN
            PERFORM public.bump_sync_config_for_grantee(OLD.principal_id, OLD.role_id);
            IF NEW.principal_id IS DISTINCT FROM OLD.principal_id
               OR NEW.role_id IS DISTINCT FROM OLD.role_id
            THEN
                PERFORM public.bump_sync_config_for_grantee(NEW.principal_id, NEW.role_id);
            END IF;
        END IF;
    END IF;
    RETURN NULL;
END;
$$;

CREATE TRIGGER trg_grants_sync_config_version
    AFTER INSERT OR UPDATE OR DELETE ON public.grants
    FOR EACH ROW
    EXECUTE FUNCTION public.trg_grants_bump_sync_config();

-- 4. `slack_channel_permissions`: bump grantee when permissions change.
CREATE OR REPLACE FUNCTION public.trg_slack_channel_permissions_bump_sync_config()
RETURNS trigger
LANGUAGE plpgsql
AS $$
BEGIN
    IF TG_OP = 'INSERT' THEN
        PERFORM public.bump_sync_config_for_grantee(NEW.principal_id, NEW.role_id);
    ELSIF TG_OP = 'DELETE' THEN
        PERFORM public.bump_sync_config_for_grantee(OLD.principal_id, OLD.role_id);
    ELSIF TG_OP = 'UPDATE' THEN
        IF NEW.principal_id IS DISTINCT FROM OLD.principal_id
           OR NEW.role_id IS DISTINCT FROM OLD.role_id
           OR NEW.channel_id IS DISTINCT FROM OLD.channel_id
           OR NEW.upload_enabled IS DISTINCT FROM OLD.upload_enabled
           OR NEW.download_enabled IS DISTINCT FROM OLD.download_enabled
           OR NEW.history_enabled IS DISTINCT FROM OLD.history_enabled
        THEN
            PERFORM public.bump_sync_config_for_grantee(OLD.principal_id, OLD.role_id);
            IF NEW.principal_id IS DISTINCT FROM OLD.principal_id
               OR NEW.role_id IS DISTINCT FROM OLD.role_id
            THEN
                PERFORM public.bump_sync_config_for_grantee(NEW.principal_id, NEW.role_id);
            END IF;
        END IF;
    END IF;
    RETURN NULL;
END;
$$;

CREATE TRIGGER trg_slack_channel_permissions_sync_config_version
    AFTER INSERT OR UPDATE OR DELETE ON public.slack_channel_permissions
    FOR EACH ROW
    EXECUTE FUNCTION public.trg_slack_channel_permissions_bump_sync_config();

-- 5. Secret tables: bump every principal granted the secret on update or delete.
--    Runs BEFORE DELETE so `grants` rows still exist if cascading deletes occur.
CREATE OR REPLACE FUNCTION public.trg_secret_table_bump_sync_config()
RETURNS trigger
LANGUAGE plpgsql
AS $$
DECLARE
    grant_col text := TG_ARGV[0];
BEGIN
    IF TG_OP = 'DELETE' THEN
        PERFORM public.bump_sync_config_for_secret(grant_col, OLD.id);
        RETURN OLD;
    ELSE
        PERFORM public.bump_sync_config_for_secret(grant_col, NEW.id);
        RETURN NEW;
    END IF;
END;
$$;

CREATE TRIGGER trg_static_secrets_sync_config_version
    AFTER UPDATE ON public.static_secrets
    FOR EACH ROW EXECUTE FUNCTION public.trg_secret_table_bump_sync_config('static_secret_id');
CREATE TRIGGER trg_static_secrets_delete_sync_config_version
    BEFORE DELETE ON public.static_secrets
    FOR EACH ROW EXECUTE FUNCTION public.trg_secret_table_bump_sync_config('static_secret_id');

CREATE TRIGGER trg_gcp_auth_secrets_sync_config_version
    AFTER UPDATE ON public.gcp_auth_secrets
    FOR EACH ROW EXECUTE FUNCTION public.trg_secret_table_bump_sync_config('gcp_auth_secret_id');
CREATE TRIGGER trg_gcp_auth_secrets_delete_sync_config_version
    BEFORE DELETE ON public.gcp_auth_secrets
    FOR EACH ROW EXECUTE FUNCTION public.trg_secret_table_bump_sync_config('gcp_auth_secret_id');

CREATE TRIGGER trg_gcp_id_token_secrets_sync_config_version
    AFTER UPDATE ON public.gcp_id_token_secrets
    FOR EACH ROW EXECUTE FUNCTION public.trg_secret_table_bump_sync_config('gcp_id_token_secret_id');
CREATE TRIGGER trg_gcp_id_token_secrets_delete_sync_config_version
    BEFORE DELETE ON public.gcp_id_token_secrets
    FOR EACH ROW EXECUTE FUNCTION public.trg_secret_table_bump_sync_config('gcp_id_token_secret_id');

CREATE TRIGGER trg_aws_auth_secrets_sync_config_version
    AFTER UPDATE ON public.aws_auth_secrets
    FOR EACH ROW EXECUTE FUNCTION public.trg_secret_table_bump_sync_config('aws_auth_secret_id');
CREATE TRIGGER trg_aws_auth_secrets_delete_sync_config_version
    BEFORE DELETE ON public.aws_auth_secrets
    FOR EACH ROW EXECUTE FUNCTION public.trg_secret_table_bump_sync_config('aws_auth_secret_id');

CREATE TRIGGER trg_oauth_token_secrets_sync_config_version
    AFTER UPDATE ON public.oauth_token_secrets
    FOR EACH ROW EXECUTE FUNCTION public.trg_secret_table_bump_sync_config('oauth_token_secret_id');
CREATE TRIGGER trg_oauth_token_secrets_delete_sync_config_version
    BEFORE DELETE ON public.oauth_token_secrets
    FOR EACH ROW EXECUTE FUNCTION public.trg_secret_table_bump_sync_config('oauth_token_secret_id');

CREATE TRIGGER trg_pg_dsn_secrets_sync_config_version
    AFTER UPDATE ON public.pg_dsn_secrets
    FOR EACH ROW EXECUTE FUNCTION public.trg_secret_table_bump_sync_config('pg_dsn_secret_id');
CREATE TRIGGER trg_pg_dsn_secrets_delete_sync_config_version
    BEFORE DELETE ON public.pg_dsn_secrets
    FOR EACH ROW EXECUTE FUNCTION public.trg_secret_table_bump_sync_config('pg_dsn_secret_id');

CREATE TRIGGER trg_hmac_secrets_sync_config_version
    AFTER UPDATE ON public.hmac_secrets
    FOR EACH ROW EXECUTE FUNCTION public.trg_secret_table_bump_sync_config('hmac_secret_id');
CREATE TRIGGER trg_hmac_secrets_delete_sync_config_version
    BEFORE DELETE ON public.hmac_secrets
    FOR EACH ROW EXECUTE FUNCTION public.trg_secret_table_bump_sync_config('hmac_secret_id');

CREATE TRIGGER trg_ssh_key_secrets_sync_config_version
    AFTER UPDATE ON public.ssh_key_secrets
    FOR EACH ROW EXECUTE FUNCTION public.trg_secret_table_bump_sync_config('ssh_key_secret_id');
CREATE TRIGGER trg_ssh_key_secrets_delete_sync_config_version
    BEFORE DELETE ON public.ssh_key_secrets
    FOR EACH ROW EXECUTE FUNCTION public.trg_secret_table_bump_sync_config('ssh_key_secret_id');

-- 6. `secret_sources`: bump principals granted the owning secret.
CREATE OR REPLACE FUNCTION public.trg_secret_sources_bump_sync_config()
RETURNS trigger
LANGUAGE plpgsql
AS $$
DECLARE
    r record;
BEGIN
    r := CASE WHEN TG_OP = 'DELETE' THEN OLD ELSE NEW END;
    IF r.static_secret_id IS NOT NULL THEN
        PERFORM public.bump_sync_config_for_secret('static_secret_id', r.static_secret_id);
    ELSIF r.gcp_auth_secret_id IS NOT NULL THEN
        PERFORM public.bump_sync_config_for_secret('gcp_auth_secret_id', r.gcp_auth_secret_id);
    ELSIF r.gcp_id_token_secret_id IS NOT NULL THEN
        PERFORM public.bump_sync_config_for_secret('gcp_id_token_secret_id', r.gcp_id_token_secret_id);
    ELSIF r.aws_auth_secret_id IS NOT NULL THEN
        PERFORM public.bump_sync_config_for_secret('aws_auth_secret_id', r.aws_auth_secret_id);
    ELSIF r.oauth_token_secret_id IS NOT NULL THEN
        PERFORM public.bump_sync_config_for_secret('oauth_token_secret_id', r.oauth_token_secret_id);
    ELSIF r.pg_dsn_secret_id IS NOT NULL THEN
        PERFORM public.bump_sync_config_for_secret('pg_dsn_secret_id', r.pg_dsn_secret_id);
    ELSIF r.hmac_secret_id IS NOT NULL THEN
        PERFORM public.bump_sync_config_for_secret('hmac_secret_id', r.hmac_secret_id);
    ELSIF r.ssh_key_secret_id IS NOT NULL THEN
        PERFORM public.bump_sync_config_for_secret('ssh_key_secret_id', r.ssh_key_secret_id);
    END IF;
    RETURN NULL;
END;
$$;

CREATE TRIGGER trg_secret_sources_sync_config_version
    AFTER INSERT OR UPDATE OR DELETE ON public.secret_sources
    FOR EACH ROW
    EXECUTE FUNCTION public.trg_secret_sources_bump_sync_config();

-- 7. `request_rules`: bump principals granted the owning secret.
CREATE OR REPLACE FUNCTION public.trg_request_rules_bump_sync_config()
RETURNS trigger
LANGUAGE plpgsql
AS $$
DECLARE
    r record;
BEGIN
    r := CASE WHEN TG_OP = 'DELETE' THEN OLD ELSE NEW END;
    IF r.static_secret_id IS NOT NULL THEN
        PERFORM public.bump_sync_config_for_secret('static_secret_id', r.static_secret_id);
    ELSIF r.gcp_auth_secret_id IS NOT NULL THEN
        PERFORM public.bump_sync_config_for_secret('gcp_auth_secret_id', r.gcp_auth_secret_id);
    ELSIF r.gcp_id_token_secret_id IS NOT NULL THEN
        PERFORM public.bump_sync_config_for_secret('gcp_id_token_secret_id', r.gcp_id_token_secret_id);
    ELSIF r.aws_auth_secret_id IS NOT NULL THEN
        PERFORM public.bump_sync_config_for_secret('aws_auth_secret_id', r.aws_auth_secret_id);
    ELSIF r.oauth_token_secret_id IS NOT NULL THEN
        PERFORM public.bump_sync_config_for_secret('oauth_token_secret_id', r.oauth_token_secret_id);
    ELSIF r.hmac_secret_id IS NOT NULL THEN
        PERFORM public.bump_sync_config_for_secret('hmac_secret_id', r.hmac_secret_id);
    END IF;
    RETURN NULL;
END;
$$;

CREATE TRIGGER trg_request_rules_sync_config_version
    AFTER INSERT OR UPDATE OR DELETE ON public.request_rules
    FOR EACH ROW
    EXECUTE FUNCTION public.trg_request_rules_bump_sync_config();

-- 8. `broker_credentials`: bump principals granted any `token_broker` secret
--    delivering this credential whenever token delivery state changes or it is
--    deleted. Ignores retry-only updates (`failure_count`, `next_attempt_at`).
CREATE OR REPLACE FUNCTION public.trg_broker_credentials_bump_sync_config()
RETURNS trigger
LANGUAGE plpgsql
AS $$
DECLARE
    cred_id bigint;
BEGIN
    IF TG_OP = 'UPDATE' THEN
        IF NEW.access_token IS NOT DISTINCT FROM OLD.access_token
           AND NEW.dead IS NOT DISTINCT FROM OLD.dead
           AND NEW.last_refresh IS NOT DISTINCT FROM OLD.last_refresh
           AND NEW.expires_at IS NOT DISTINCT FROM OLD.expires_at
        THEN
            RETURN NEW;
        END IF;
        cred_id := NEW.id;
    ELSE
        cred_id := OLD.id;
    END IF;

    WITH owner_grants AS (
        SELECT grants.principal_id, grants.role_id
        FROM public.secret_sources sources
        JOIN public.grants
          ON grants.static_secret_id = sources.static_secret_id
          OR grants.gcp_auth_secret_id = sources.gcp_auth_secret_id
          OR grants.gcp_id_token_secret_id = sources.gcp_id_token_secret_id
          OR grants.aws_auth_secret_id = sources.aws_auth_secret_id
          OR grants.oauth_token_secret_id = sources.oauth_token_secret_id
          OR grants.pg_dsn_secret_id = sources.pg_dsn_secret_id
          OR grants.hmac_secret_id = sources.hmac_secret_id
          OR grants.ssh_key_secret_id = sources.ssh_key_secret_id
        WHERE sources.source_type = 'token_broker'
          AND sources.broker_credential_id = cred_id
    )
    UPDATE public.principals
    SET sync_config_cache_version = sync_config_cache_version + 1
    WHERE id IN (SELECT principal_id FROM owner_grants WHERE principal_id IS NOT NULL)
       OR id IN (
           SELECT principal_roles.principal_id
           FROM public.principal_roles
           JOIN owner_grants ON owner_grants.role_id = principal_roles.role_id
       );

    IF TG_OP = 'DELETE' THEN
        RETURN OLD;
    END IF;
    RETURN NEW;
END;
$$;

CREATE TRIGGER trg_broker_credentials_sync_config_version
    AFTER UPDATE ON public.broker_credentials
    FOR EACH ROW
    EXECUTE FUNCTION public.trg_broker_credentials_bump_sync_config();

CREATE TRIGGER trg_broker_credentials_delete_sync_config_version
    BEFORE DELETE ON public.broker_credentials
    FOR EACH ROW
    EXECUTE FUNCTION public.trg_broker_credentials_bump_sync_config();

-- 9. `oauth_apps`: bump principals granted any `token_broker` secret backed by
--    this app when delivery eligibility (`owner_only`, `shared`, `enabled`) changes.
CREATE OR REPLACE FUNCTION public.trg_oauth_apps_bump_sync_config()
RETURNS trigger
LANGUAGE plpgsql
AS $$
BEGIN
    IF NEW.owner_only IS NOT DISTINCT FROM OLD.owner_only
       AND NEW.shared IS NOT DISTINCT FROM OLD.shared
       AND NEW.enabled IS NOT DISTINCT FROM OLD.enabled
    THEN
        RETURN NEW;
    END IF;

    WITH owner_grants AS (
        SELECT grants.principal_id, grants.role_id
        FROM public.broker_credentials bc
        JOIN public.secret_sources sources
          ON sources.source_type = 'token_broker'
         AND sources.broker_credential_id = bc.id
        JOIN public.grants
          ON grants.static_secret_id = sources.static_secret_id
          OR grants.gcp_auth_secret_id = sources.gcp_auth_secret_id
          OR grants.gcp_id_token_secret_id = sources.gcp_id_token_secret_id
          OR grants.aws_auth_secret_id = sources.aws_auth_secret_id
          OR grants.oauth_token_secret_id = sources.oauth_token_secret_id
          OR grants.pg_dsn_secret_id = sources.pg_dsn_secret_id
          OR grants.hmac_secret_id = sources.hmac_secret_id
          OR grants.ssh_key_secret_id = sources.ssh_key_secret_id
        WHERE bc.oauth_app_id = NEW.id
    )
    UPDATE public.principals
    SET sync_config_cache_version = sync_config_cache_version + 1
    WHERE id IN (SELECT principal_id FROM owner_grants WHERE principal_id IS NOT NULL)
       OR id IN (
           SELECT principal_roles.principal_id
           FROM public.principal_roles
           JOIN owner_grants ON owner_grants.role_id = principal_roles.role_id
       );

    RETURN NEW;
END;
$$;

CREATE TRIGGER trg_oauth_apps_sync_config_version
    AFTER UPDATE ON public.oauth_apps
    FOR EACH ROW
    EXECUTE FUNCTION public.trg_oauth_apps_bump_sync_config();
