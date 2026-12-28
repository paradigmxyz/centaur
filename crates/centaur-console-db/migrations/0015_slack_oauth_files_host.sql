-- Backfill files.slack.com onto existing Slack OAuth wrapping secrets so
-- iron-proxy injects the user token on Slack file downloads as well as API calls.
INSERT INTO public.request_rules (
    static_secret_id,
    host,
    http_methods,
    paths,
    "position",
    created_at,
    updated_at
)
SELECT
    ss.id,
    'files.slack.com',
    '[]'::jsonb,
    '[]'::jsonb,
    COALESCE((SELECT MAX(r."position") + 1 FROM public.request_rules r WHERE r.static_secret_id = ss.id), 0),
    now(),
    now()
FROM public.static_secrets ss
JOIN public.broker_credentials bc ON bc.id = ss.broker_credential_id
JOIN public.oauth_apps oa ON oa.id = bc.oauth_app_id
WHERE oa.provider = 'slack'
  AND NOT EXISTS (
      SELECT 1
      FROM public.request_rules r
      WHERE r.static_secret_id = ss.id
        AND r.host = 'files.slack.com'
  );
