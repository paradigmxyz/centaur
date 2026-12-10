CREATE TABLE public.user_surface_links (
    id bigserial PRIMARY KEY,
    user_id bigint NOT NULL REFERENCES public.users(id) ON DELETE CASCADE,
    provider varchar NOT NULL CHECK (provider = lower(btrim(provider)) AND provider <> ''),
    subject varchar NOT NULL CHECK (subject = btrim(subject) AND subject <> ''),
    team_id varchar,
    email varchar,
    source varchar NOT NULL CHECK (source IN ('verified_email_match', 'manual_link', 'admin_link')),
    created_at timestamp(6) without time zone NOT NULL,
    updated_at timestamp(6) without time zone NOT NULL,
    CHECK (provider <> 'slack' OR (team_id IS NOT NULL AND team_id = btrim(team_id) AND team_id <> '')),
    UNIQUE (provider, subject),
    UNIQUE (user_id, provider)
);

-- The (user_id, provider) unique index also serves owner lookups by user_id.
-- Login reads user_identities directly. These views describe Slack actors only.
CREATE VIEW public.slack_user_identities AS
    SELECT user_id, upper(btrim(subject)) AS subject, upper(btrim(team_id)) AS team_id
    FROM public.user_identities WHERE provider = 'slack'
    UNION
    SELECT user_id, upper(subject), upper(team_id)
    FROM public.user_surface_links WHERE provider = 'slack';

CREATE VIEW public.unambiguous_slack_user_identities AS
    SELECT identity.user_id, identity.subject, identity.team_id
    FROM public.slack_user_identities identity
    JOIN public.users u ON u.id = identity.user_id
    WHERE identity.subject ~ '^[UW][A-Z0-9]{8,}$'
      AND u.status = 'active' AND u.email <> 'system@centaur.invalid'
      AND identity.team_id ~ '^[TE][A-Z0-9]{8,}$'
      AND NOT EXISTS (
          SELECT 1 FROM public.slack_user_identities other
          WHERE other.user_id = identity.user_id
            AND other.subject !~ '^\s*$' AND other.team_id !~ '^\s*$'
            AND (other.subject, other.team_id) IS DISTINCT FROM (identity.subject, identity.team_id)
      )
      AND NOT EXISTS (
          SELECT 1 FROM public.slack_user_identities other
          WHERE other.subject = identity.subject AND other.user_id <> identity.user_id
      );

CREATE FUNCTION public.linked_slack_console_user(slack_subject varchar, slack_team varchar)
RETURNS bigint LANGUAGE sql STABLE AS $$
    SELECT identity.user_id
    FROM public.unambiguous_slack_user_identities identity
    WHERE identity.subject = upper(btrim(slack_subject)) AND identity.team_id = upper(btrim(slack_team))
      AND EXISTS (SELECT 1 FROM public.slack_bot_channels WHERE team_id = identity.team_id)
      AND EXISTS (
          SELECT 1 FROM public.user_identities sso
          WHERE sso.user_id = identity.user_id AND sso.email_verified
            AND sso.provider IN ('okta', 'google', 'slack')
      );
$$;

-- Preserve established home-workspace DMs whose recorded email still has
-- unique verified SSO evidence. Conflicting candidates are left unlinked.
WITH candidates AS (
    SELECT DISTINCT u.id AS user_id, p.slack_user_id AS subject, p.slack_team_id AS team_id,
           lower(btrim(p.slack_email)) AS email
    FROM public.principals p
    JOIN public.users u ON u.id = p.console_user_id
    WHERE p.kind = 'slack_dm' AND u.status = 'active' AND u.email <> 'system@centaur.invalid'
      AND p.slack_user_id ~ '^[UW][A-Z0-9]{8,}$' AND p.slack_team_id ~ '^[TE][A-Z0-9]{8,}$'
      AND btrim(p.slack_email) <> ''
      AND EXISTS (SELECT 1 FROM public.slack_bot_channels WHERE team_id = p.slack_team_id)
      AND EXISTS (
          SELECT 1 FROM public.user_identities sso
          WHERE sso.user_id = u.id AND sso.email_verified AND sso.provider IN ('okta', 'google', 'slack')
            AND lower(btrim(sso.email)) = lower(btrim(p.slack_email))
      )
      AND NOT EXISTS (
          SELECT 1 FROM public.user_identities sso JOIN public.users other ON other.id = sso.user_id
          WHERE other.id <> u.id AND other.status = 'active' AND other.email <> 'system@centaur.invalid'
            AND sso.email_verified AND sso.provider IN ('okta', 'google', 'slack')
            AND lower(btrim(sso.email)) = lower(btrim(p.slack_email))
      )
      AND NOT EXISTS (
          SELECT 1 FROM public.slack_user_identities existing
          WHERE existing.user_id = u.id OR existing.subject = p.slack_user_id
      )
), unique_candidates AS (
    SELECT *, count(*) OVER (PARTITION BY user_id) AS user_count,
              count(*) OVER (PARTITION BY subject) AS subject_count
    FROM candidates
)
INSERT INTO public.user_surface_links (user_id, provider, subject, team_id, email, source, created_at, updated_at)
SELECT user_id, 'slack', subject, team_id, email, 'verified_email_match', now(), now()
FROM unique_candidates WHERE user_count = 1 AND subject_count = 1;

-- An empty bot inventory cannot establish which teams are home workspaces.
UPDATE public.principals
SET console_user_id = NULL, updated_at = now()
WHERE kind = 'slack_dm' AND console_user_id IS NOT NULL
  AND EXISTS (SELECT 1 FROM public.slack_bot_channels)
  AND console_user_id IS DISTINCT FROM public.linked_slack_console_user(slack_user_id, slack_team_id);

-- Distinguish automatically reconciled OAuth grants that depend on the live
-- Slack actor from independent email, provider-subject, and explicit grants.
ALTER TABLE public.grants
    ADD COLUMN requires_slack_actor_link boolean NOT NULL DEFAULT false;

CREATE FUNCTION public.bump_slack_identity_sync_config(user_ids bigint[], subjects varchar[])
RETURNS void LANGUAGE sql AS $$
    WITH affected AS (
        SELECT subject FROM public.slack_user_identities WHERE user_id = ANY(user_ids)
        UNION
        SELECT unnest(subjects)
    )
    SELECT public.bump_sync_config_principals(array_agg(p.id))
    FROM public.principals p
    WHERE p.console_user_id = ANY(user_ids)
       OR upper(btrim(p.slack_user_id)) IN (SELECT upper(btrim(subject)) FROM affected);
$$;

CREATE FUNCTION public.trg_slack_identity_insert_sync_config()
RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM public.bump_slack_identity_sync_config(array_agg(user_id), array_agg(subject))
    FROM new_rows WHERE provider IN ('slack', 'okta', 'google');
    RETURN NULL;
END;
$$;

CREATE FUNCTION public.trg_slack_identity_update_sync_config()
RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM public.bump_slack_identity_sync_config(array_agg(user_id), array_agg(subject))
    FROM (
        SELECT user_id, subject FROM old_rows WHERE provider IN ('slack', 'okta', 'google')
        UNION
        SELECT user_id, subject FROM new_rows WHERE provider IN ('slack', 'okta', 'google')
    ) affected;
    RETURN NULL;
END;
$$;

CREATE FUNCTION public.trg_slack_identity_delete_sync_config()
RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM public.bump_slack_identity_sync_config(array_agg(user_id), array_agg(subject))
    FROM old_rows WHERE provider IN ('slack', 'okta', 'google');
    RETURN NULL;
END;
$$;

CREATE TRIGGER trg_surface_links_insert_sync_config
AFTER INSERT ON public.user_surface_links
REFERENCING NEW TABLE AS new_rows
FOR EACH STATEMENT EXECUTE FUNCTION public.trg_slack_identity_insert_sync_config();

CREATE TRIGGER trg_surface_links_update_sync_config
AFTER UPDATE ON public.user_surface_links
REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows
FOR EACH STATEMENT EXECUTE FUNCTION public.trg_slack_identity_update_sync_config();

CREATE TRIGGER trg_surface_links_delete_sync_config
AFTER DELETE ON public.user_surface_links
REFERENCING OLD TABLE AS old_rows
FOR EACH STATEMENT EXECUTE FUNCTION public.trg_slack_identity_delete_sync_config();

CREATE TRIGGER trg_login_identities_insert_sync_config
AFTER INSERT ON public.user_identities
REFERENCING NEW TABLE AS new_rows
FOR EACH STATEMENT EXECUTE FUNCTION public.trg_slack_identity_insert_sync_config();

CREATE TRIGGER trg_login_identities_update_sync_config
AFTER UPDATE ON public.user_identities
REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows
FOR EACH STATEMENT EXECUTE FUNCTION public.trg_slack_identity_update_sync_config();

CREATE TRIGGER trg_login_identities_delete_sync_config
AFTER DELETE ON public.user_identities
REFERENCING OLD TABLE AS old_rows
FOR EACH STATEMENT EXECUTE FUNCTION public.trg_slack_identity_delete_sync_config();

CREATE FUNCTION public.revoke_deleted_slack_surface_links()
RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    DELETE FROM public.grants g
    USING public.principals p, public.static_secrets ss, public.broker_credentials bc, old_rows link
    WHERE link.provider = 'slack' AND p.kind = 'slack_dm'
      AND upper(btrim(p.slack_user_id)) = upper(link.subject)
      AND upper(btrim(p.slack_team_id)) = upper(link.team_id)
      AND g.principal_id = p.id AND g.requires_slack_actor_link
      AND ss.id = g.static_secret_id AND bc.id = ss.broker_credential_id AND bc.created_by_id = link.user_id
      AND link.user_id IS DISTINCT FROM public.linked_slack_console_user(p.slack_user_id, p.slack_team_id);

    UPDATE public.principals p
    SET console_user_id = NULL, updated_at = now()
    FROM old_rows link
    WHERE link.provider = 'slack' AND p.kind = 'slack_dm' AND p.console_user_id = link.user_id
      AND upper(btrim(p.slack_user_id)) = upper(link.subject)
      AND upper(btrim(p.slack_team_id)) = upper(link.team_id)
      AND link.user_id IS DISTINCT FROM public.linked_slack_console_user(p.slack_user_id, p.slack_team_id);
    RETURN NULL;
END;
$$;

CREATE TRIGGER trg_surface_links_delete_revoke
AFTER DELETE ON public.user_surface_links
REFERENCING OLD TABLE AS old_rows
FOR EACH STATEMENT EXECUTE FUNCTION public.revoke_deleted_slack_surface_links();
