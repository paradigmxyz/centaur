-- Backfill GET files.slack.com onto canonical owner-only Slack OAuth wrapping
-- secrets so iron-proxy injects the user token on Slack file downloads without
-- touching shared apps or operator-customized rules.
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
    '["GET"]'::jsonb,
    '[]'::jsonb,
    COALESCE((SELECT MAX(r."position") + 1 FROM public.request_rules r WHERE r.static_secret_id = ss.id), 0),
    now(),
    now()
FROM public.static_secrets ss
JOIN public.broker_credentials bc ON bc.id = ss.broker_credential_id
JOIN public.oauth_apps oa ON oa.id = bc.oauth_app_id
WHERE oa.provider = 'slack'
  AND oa.owner_only = true
  AND EXISTS (
      SELECT 1
      FROM public.request_rules r
      WHERE r.static_secret_id = ss.id
        AND r.host = 'slack.com'
        AND r.http_methods = '[]'::jsonb
        AND r.paths = '[]'::jsonb
  )
  AND NOT EXISTS (
      SELECT 1
      FROM public.request_rules r
      WHERE r.static_secret_id = ss.id
        AND NOT (
            r.host = 'slack.com'
            AND r.http_methods = '[]'::jsonb
            AND r.paths = '[]'::jsonb
        )
  );
