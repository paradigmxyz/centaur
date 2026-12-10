-- Role profiles, dynamic default roles, and canonical Slack channel principals.

CREATE TABLE public.role_settings (
    role_id bigint PRIMARY KEY REFERENCES public.roles(id) ON DELETE CASCADE,
    description text,
    harness text,
    model text,
    reasoning_effort text,
    repos jsonb NOT NULL DEFAULT '[]'::jsonb,
    updated_by_id bigint REFERENCES public.users(id) ON DELETE SET NULL,
    created_at timestamp(6) without time zone NOT NULL DEFAULT now(),
    updated_at timestamp(6) without time zone NOT NULL DEFAULT now(),
    CONSTRAINT role_settings_repos_is_array CHECK (jsonb_typeof(repos) = 'array')
);

CREATE TABLE public.role_skills (
    id bigserial PRIMARY KEY,
    role_id bigint NOT NULL REFERENCES public.roles(id) ON DELETE CASCADE,
    skill_id bigint NOT NULL REFERENCES public.skills(id) ON DELETE CASCADE,
    created_by_id bigint REFERENCES public.users(id) ON DELETE SET NULL,
    created_at timestamp(6) without time zone NOT NULL DEFAULT now(),
    UNIQUE (role_id, skill_id)
);

CREATE INDEX idx_role_skills_skill_id ON public.role_skills (skill_id);

-- Append-only history; `role_id` carries no FK so history outlives deletion.
CREATE TABLE public.role_revisions (
    id bigserial PRIMARY KEY,
    role_id bigint NOT NULL,
    actor_user_id bigint REFERENCES public.users(id) ON DELETE SET NULL,
    action text NOT NULL,
    detail jsonb NOT NULL DEFAULT '{}'::jsonb,
    created_at timestamp(6) without time zone NOT NULL DEFAULT now()
);

CREATE INDEX idx_role_revisions_role_id ON public.role_revisions (role_id, id DESC);

-- Role-owned skills stay out of the global catalog and return to their author
-- as ordinary private skills if the role is deleted.
ALTER TABLE public.skills
    ADD COLUMN role_id bigint REFERENCES public.roles(id) ON DELETE SET NULL;

CREATE INDEX idx_skills_role_id ON public.skills (role_id) WHERE role_id IS NOT NULL;

-- Keep the combined release's schema names while preserving memberships
-- created by the Teams release.
ALTER TABLE public.teams
    ADD CONSTRAINT teams_slug_key UNIQUE USING INDEX idx_teams_slug;

ALTER INDEX public.idx_teams_lower_name RENAME TO idx_teams_normalized_name;

ALTER TABLE public.team_members RENAME COLUMN added_by_id TO created_by_id;

ALTER TABLE public.team_members
    RENAME CONSTRAINT team_members_added_by_id_fkey TO team_members_created_by_id_fkey;

ALTER TABLE public.team_members
    ADD CONSTRAINT team_members_team_id_user_id_key UNIQUE USING INDEX idx_team_members_team_user,
    ADD COLUMN updated_at timestamp(6) without time zone;

UPDATE public.team_members SET updated_at = created_at;

ALTER TABLE public.team_members
    ALTER COLUMN updated_at SET DEFAULT now(),
    ALTER COLUMN updated_at SET NOT NULL;

-- Canonical Slack channel principals: one `slack_channel` row per channel id.
CREATE UNIQUE INDEX idx_principals_slack_channel_id
    ON public.principals (slack_channel_id)
    WHERE kind = 'slack_channel' AND NULLIF(trim(slack_channel_id), '') IS NOT NULL;

-- Effective roles per principal: explicit assignments plus dynamic default roles.
CREATE VIEW public.effective_principal_roles AS
SELECT principal_id, role_id FROM public.principal_roles
UNION
SELECT p.id AS principal_id, r.id AS role_id
FROM public.principals p
CROSS JOIN public.roles r
WHERE r.assign_by_default;

-- Extend 0010 sync-config cache triggers so mutations affecting a dynamic
-- `assign_by_default` role invalidate every principal's cached sync config.
CREATE OR REPLACE FUNCTION public.bump_sync_config_all_principals()
RETURNS void
LANGUAGE plpgsql
AS $$
DECLARE
    affected bigint[];
BEGIN
    SELECT array_agg(id ORDER BY id) INTO affected FROM public.principals;
    PERFORM public.bump_sync_config_principals(affected);
END;
$$;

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
    IF EXISTS (
        SELECT 1 FROM public.roles
        WHERE id = ANY(COALESCE(p_role_ids, ARRAY[]::bigint[]))
          AND assign_by_default
    ) THEN
        PERFORM public.bump_sync_config_all_principals();
        RETURN;
    END IF;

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

CREATE OR REPLACE FUNCTION public.bump_sync_config_for_secrets(
    p_grant_column text,
    p_secret_ids bigint[]
)
RETURNS void
LANGUAGE plpgsql
AS $$
DECLARE
    p_ids bigint[];
    r_ids bigint[];
BEGIN
    IF p_secret_ids IS NULL OR array_length(p_secret_ids, 1) IS NULL THEN
        RETURN;
    END IF;

    EXECUTE format(
        'SELECT array_agg(DISTINCT principal_id) FILTER (WHERE principal_id IS NOT NULL),
                array_agg(DISTINCT role_id) FILTER (WHERE role_id IS NOT NULL)
         FROM public.grants WHERE %I = ANY($1)',
        p_grant_column
    )
    INTO p_ids, r_ids
    USING p_secret_ids;

    PERFORM public.bump_sync_config_for_grantees(p_ids, r_ids);
END;
$$;

CREATE OR REPLACE FUNCTION public.bump_sync_config_for_broker_credentials(
    p_credential_ids bigint[]
)
RETURNS void
LANGUAGE plpgsql
AS $$
DECLARE
    p_ids bigint[];
    r_ids bigint[];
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
    SELECT array_agg(DISTINCT principal_id) FILTER (WHERE principal_id IS NOT NULL),
           array_agg(DISTINCT role_id) FILTER (WHERE role_id IS NOT NULL)
    INTO p_ids, r_ids
    FROM owner_grants;

    PERFORM public.bump_sync_config_for_grantees(p_ids, r_ids);
END;
$$;

-- Route 0010's secret_sources & request_rules triggers through
-- `bump_sync_config_for_grantees` so default-role grants are covered too.
CREATE OR REPLACE FUNCTION public.trg_secret_sources_insert_sync_config()
RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE p_ids bigint[]; r_ids bigint[];
BEGIN
    SELECT array_agg(DISTINCT g.principal_id) FILTER (WHERE g.principal_id IS NOT NULL),
           array_agg(DISTINCT g.role_id) FILTER (WHERE g.role_id IS NOT NULL)
    INTO p_ids, r_ids
    FROM public.grants g
    WHERE g.static_secret_id IN (SELECT static_secret_id FROM new_rows WHERE static_secret_id IS NOT NULL)
       OR g.gcp_auth_secret_id IN (SELECT gcp_auth_secret_id FROM new_rows WHERE gcp_auth_secret_id IS NOT NULL)
       OR g.gcp_id_token_secret_id IN (SELECT gcp_id_token_secret_id FROM new_rows WHERE gcp_id_token_secret_id IS NOT NULL)
       OR g.aws_auth_secret_id IN (SELECT aws_auth_secret_id FROM new_rows WHERE aws_auth_secret_id IS NOT NULL)
       OR g.oauth_token_secret_id IN (SELECT oauth_token_secret_id FROM new_rows WHERE oauth_token_secret_id IS NOT NULL)
       OR g.pg_dsn_secret_id IN (SELECT pg_dsn_secret_id FROM new_rows WHERE pg_dsn_secret_id IS NOT NULL)
       OR g.hmac_secret_id IN (SELECT hmac_secret_id FROM new_rows WHERE hmac_secret_id IS NOT NULL)
       OR g.ssh_key_secret_id IN (SELECT ssh_key_secret_id FROM new_rows WHERE ssh_key_secret_id IS NOT NULL);
    PERFORM public.bump_sync_config_for_grantees(p_ids, r_ids);
    RETURN NULL;
END;
$$;

CREATE OR REPLACE FUNCTION public.trg_secret_sources_delete_sync_config()
RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE p_ids bigint[]; r_ids bigint[];
BEGIN
    SELECT array_agg(DISTINCT g.principal_id) FILTER (WHERE g.principal_id IS NOT NULL),
           array_agg(DISTINCT g.role_id) FILTER (WHERE g.role_id IS NOT NULL)
    INTO p_ids, r_ids
    FROM public.grants g
    WHERE g.static_secret_id IN (SELECT static_secret_id FROM old_rows WHERE static_secret_id IS NOT NULL)
       OR g.gcp_auth_secret_id IN (SELECT gcp_auth_secret_id FROM old_rows WHERE gcp_auth_secret_id IS NOT NULL)
       OR g.gcp_id_token_secret_id IN (SELECT gcp_id_token_secret_id FROM old_rows WHERE gcp_id_token_secret_id IS NOT NULL)
       OR g.aws_auth_secret_id IN (SELECT aws_auth_secret_id FROM old_rows WHERE aws_auth_secret_id IS NOT NULL)
       OR g.oauth_token_secret_id IN (SELECT oauth_token_secret_id FROM old_rows WHERE oauth_token_secret_id IS NOT NULL)
       OR g.pg_dsn_secret_id IN (SELECT pg_dsn_secret_id FROM old_rows WHERE pg_dsn_secret_id IS NOT NULL)
       OR g.hmac_secret_id IN (SELECT hmac_secret_id FROM old_rows WHERE hmac_secret_id IS NOT NULL)
       OR g.ssh_key_secret_id IN (SELECT ssh_key_secret_id FROM old_rows WHERE ssh_key_secret_id IS NOT NULL);
    PERFORM public.bump_sync_config_for_grantees(p_ids, r_ids);
    RETURN NULL;
END;
$$;

CREATE OR REPLACE FUNCTION public.trg_secret_sources_update_sync_config()
RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE p_ids bigint[]; r_ids bigint[];
BEGIN
    WITH touched AS (
        SELECT static_secret_id, gcp_auth_secret_id, gcp_id_token_secret_id, aws_auth_secret_id,
               oauth_token_secret_id, pg_dsn_secret_id, hmac_secret_id, ssh_key_secret_id FROM old_rows
        UNION ALL
        SELECT static_secret_id, gcp_auth_secret_id, gcp_id_token_secret_id, aws_auth_secret_id,
               oauth_token_secret_id, pg_dsn_secret_id, hmac_secret_id, ssh_key_secret_id FROM new_rows
    )
    SELECT array_agg(DISTINCT g.principal_id) FILTER (WHERE g.principal_id IS NOT NULL),
           array_agg(DISTINCT g.role_id) FILTER (WHERE g.role_id IS NOT NULL)
    INTO p_ids, r_ids
    FROM public.grants g
    WHERE g.static_secret_id IN (SELECT static_secret_id FROM touched WHERE static_secret_id IS NOT NULL)
       OR g.gcp_auth_secret_id IN (SELECT gcp_auth_secret_id FROM touched WHERE gcp_auth_secret_id IS NOT NULL)
       OR g.gcp_id_token_secret_id IN (SELECT gcp_id_token_secret_id FROM touched WHERE gcp_id_token_secret_id IS NOT NULL)
       OR g.aws_auth_secret_id IN (SELECT aws_auth_secret_id FROM touched WHERE aws_auth_secret_id IS NOT NULL)
       OR g.oauth_token_secret_id IN (SELECT oauth_token_secret_id FROM touched WHERE oauth_token_secret_id IS NOT NULL)
       OR g.pg_dsn_secret_id IN (SELECT pg_dsn_secret_id FROM touched WHERE pg_dsn_secret_id IS NOT NULL)
       OR g.hmac_secret_id IN (SELECT hmac_secret_id FROM touched WHERE hmac_secret_id IS NOT NULL)
       OR g.ssh_key_secret_id IN (SELECT ssh_key_secret_id FROM touched WHERE ssh_key_secret_id IS NOT NULL);
    PERFORM public.bump_sync_config_for_grantees(p_ids, r_ids);
    RETURN NULL;
END;
$$;

CREATE OR REPLACE FUNCTION public.trg_request_rules_insert_sync_config()
RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE p_ids bigint[]; r_ids bigint[];
BEGIN
    SELECT array_agg(DISTINCT g.principal_id) FILTER (WHERE g.principal_id IS NOT NULL),
           array_agg(DISTINCT g.role_id) FILTER (WHERE g.role_id IS NOT NULL)
    INTO p_ids, r_ids
    FROM public.grants g
    WHERE g.static_secret_id IN (SELECT static_secret_id FROM new_rows WHERE static_secret_id IS NOT NULL)
       OR g.gcp_auth_secret_id IN (SELECT gcp_auth_secret_id FROM new_rows WHERE gcp_auth_secret_id IS NOT NULL)
       OR g.gcp_id_token_secret_id IN (SELECT gcp_id_token_secret_id FROM new_rows WHERE gcp_id_token_secret_id IS NOT NULL)
       OR g.aws_auth_secret_id IN (SELECT aws_auth_secret_id FROM new_rows WHERE aws_auth_secret_id IS NOT NULL)
       OR g.oauth_token_secret_id IN (SELECT oauth_token_secret_id FROM new_rows WHERE oauth_token_secret_id IS NOT NULL)
       OR g.hmac_secret_id IN (SELECT hmac_secret_id FROM new_rows WHERE hmac_secret_id IS NOT NULL);
    PERFORM public.bump_sync_config_for_grantees(p_ids, r_ids);
    RETURN NULL;
END;
$$;

CREATE OR REPLACE FUNCTION public.trg_request_rules_delete_sync_config()
RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE p_ids bigint[]; r_ids bigint[];
BEGIN
    SELECT array_agg(DISTINCT g.principal_id) FILTER (WHERE g.principal_id IS NOT NULL),
           array_agg(DISTINCT g.role_id) FILTER (WHERE g.role_id IS NOT NULL)
    INTO p_ids, r_ids
    FROM public.grants g
    WHERE g.static_secret_id IN (SELECT static_secret_id FROM old_rows WHERE static_secret_id IS NOT NULL)
       OR g.gcp_auth_secret_id IN (SELECT gcp_auth_secret_id FROM old_rows WHERE gcp_auth_secret_id IS NOT NULL)
       OR g.gcp_id_token_secret_id IN (SELECT gcp_id_token_secret_id FROM old_rows WHERE gcp_id_token_secret_id IS NOT NULL)
       OR g.aws_auth_secret_id IN (SELECT aws_auth_secret_id FROM old_rows WHERE aws_auth_secret_id IS NOT NULL)
       OR g.oauth_token_secret_id IN (SELECT oauth_token_secret_id FROM old_rows WHERE oauth_token_secret_id IS NOT NULL)
       OR g.hmac_secret_id IN (SELECT hmac_secret_id FROM old_rows WHERE hmac_secret_id IS NOT NULL);
    PERFORM public.bump_sync_config_for_grantees(p_ids, r_ids);
    RETURN NULL;
END;
$$;

CREATE OR REPLACE FUNCTION public.trg_request_rules_update_sync_config()
RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE p_ids bigint[]; r_ids bigint[];
BEGIN
    WITH touched AS (
        SELECT static_secret_id, gcp_auth_secret_id, gcp_id_token_secret_id,
               aws_auth_secret_id, oauth_token_secret_id, hmac_secret_id FROM old_rows
        UNION ALL
        SELECT static_secret_id, gcp_auth_secret_id, gcp_id_token_secret_id,
               aws_auth_secret_id, oauth_token_secret_id, hmac_secret_id FROM new_rows
    )
    SELECT array_agg(DISTINCT g.principal_id) FILTER (WHERE g.principal_id IS NOT NULL),
           array_agg(DISTINCT g.role_id) FILTER (WHERE g.role_id IS NOT NULL)
    INTO p_ids, r_ids
    FROM public.grants g
    WHERE g.static_secret_id IN (SELECT static_secret_id FROM touched WHERE static_secret_id IS NOT NULL)
       OR g.gcp_auth_secret_id IN (SELECT gcp_auth_secret_id FROM touched WHERE gcp_auth_secret_id IS NOT NULL)
       OR g.gcp_id_token_secret_id IN (SELECT gcp_id_token_secret_id FROM touched WHERE gcp_id_token_secret_id IS NOT NULL)
       OR g.aws_auth_secret_id IN (SELECT aws_auth_secret_id FROM touched WHERE aws_auth_secret_id IS NOT NULL)
       OR g.oauth_token_secret_id IN (SELECT oauth_token_secret_id FROM touched WHERE oauth_token_secret_id IS NOT NULL)
       OR g.hmac_secret_id IN (SELECT hmac_secret_id FROM touched WHERE hmac_secret_id IS NOT NULL);
    PERFORM public.bump_sync_config_for_grantees(p_ids, r_ids);
    RETURN NULL;
END;
$$;

CREATE OR REPLACE FUNCTION public.trg_roles_assign_by_default_update()
RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF EXISTS (
        SELECT 1 FROM new_rows n JOIN old_rows o ON o.id = n.id
        WHERE n.assign_by_default IS DISTINCT FROM o.assign_by_default
    ) THEN
        PERFORM public.bump_sync_config_all_principals();
    END IF;
    RETURN NULL;
END;
$$;

-- PostgreSQL forbids column lists with transition tables; filter inside the trigger function.
CREATE TRIGGER trg_roles_assign_by_default_update
AFTER UPDATE ON public.roles
REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows
FOR EACH STATEMENT
EXECUTE FUNCTION public.trg_roles_assign_by_default_update();

CREATE OR REPLACE FUNCTION public.trg_roles_assign_by_default_delete()
RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF EXISTS (SELECT 1 FROM old_rows WHERE assign_by_default) THEN
        PERFORM public.bump_sync_config_all_principals();
    END IF;
    RETURN NULL;
END;
$$;

CREATE TRIGGER trg_roles_assign_by_default_delete
AFTER DELETE ON public.roles
REFERENCING OLD TABLE AS old_rows
FOR EACH STATEMENT
EXECUTE FUNCTION public.trg_roles_assign_by_default_delete();
