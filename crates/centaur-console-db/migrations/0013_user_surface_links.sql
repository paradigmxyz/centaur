CREATE TABLE public.user_surface_links (
    id bigserial PRIMARY KEY,
    user_id bigint NOT NULL REFERENCES public.users(id) ON DELETE CASCADE,
    provider varchar NOT NULL,
    subject varchar NOT NULL,
    team_id varchar,
    email varchar,
    source varchar NOT NULL CHECK (source IN ('verified_email_match', 'manual_link', 'admin_link')),
    created_at timestamp(6) without time zone NOT NULL,
    updated_at timestamp(6) without time zone NOT NULL,
    UNIQUE (provider, subject),
    UNIQUE (user_id, provider)
);

-- The (user_id, provider) unique index also serves owner lookups by user_id.
-- Login reads user_identities directly. These views describe Slack actors only.
CREATE VIEW public.slack_user_identities AS
    SELECT user_id, subject, team_id FROM public.user_identities WHERE provider = 'slack'
    UNION
    SELECT user_id, subject, team_id FROM public.user_surface_links WHERE provider = 'slack';

CREATE VIEW public.unambiguous_slack_user_identities AS
    SELECT identity.user_id, identity.subject, identity.team_id
    FROM public.slack_user_identities identity
    WHERE identity.subject ~ '^([UW][A-Z0-9]{8,}|USLACK)$'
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
    JOIN public.users u ON u.id = identity.user_id
    WHERE identity.subject = slack_subject AND identity.team_id = slack_team
      AND u.status = 'active' AND u.email <> 'system@centaur.invalid'
      AND EXISTS (SELECT 1 FROM public.slack_bot_channels WHERE team_id = slack_team)
      AND EXISTS (
          SELECT 1 FROM public.user_identities sso
          WHERE sso.user_id = u.id AND sso.email_verified
            AND sso.provider IN ('okta', 'google', 'slack')
      );
$$;

-- Retire principal links inferred from an email without a verified Slack actor.
WITH cleared AS (
    UPDATE public.principals
    SET console_user_id = NULL, updated_at = now()
    WHERE kind = 'slack_dm' AND console_user_id IS NOT NULL
      AND console_user_id IS DISTINCT FROM public.linked_slack_console_user(slack_user_id, slack_team_id)
    RETURNING id
)
SELECT public.bump_sync_config_principals(array_agg(id)) FROM cleared;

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
       OR p.slack_user_id IN (SELECT subject FROM affected);
$$;

CREATE FUNCTION public.trg_slack_identity_insert_sync_config()
RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM public.bump_slack_identity_sync_config(array_agg(user_id), array_agg(subject))
    FROM new_rows WHERE provider = 'slack';
    RETURN NULL;
END;
$$;

CREATE FUNCTION public.trg_slack_identity_update_sync_config()
RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM public.bump_slack_identity_sync_config(array_agg(user_id), array_agg(subject))
    FROM (
        SELECT user_id, subject FROM old_rows WHERE provider = 'slack'
        UNION
        SELECT user_id, subject FROM new_rows WHERE provider = 'slack'
    ) affected;
    RETURN NULL;
END;
$$;

CREATE FUNCTION public.trg_slack_identity_delete_sync_config()
RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM public.bump_slack_identity_sync_config(array_agg(user_id), array_agg(subject))
    FROM old_rows WHERE provider = 'slack';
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
