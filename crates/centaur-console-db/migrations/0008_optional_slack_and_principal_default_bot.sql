-- Allow bots without a dedicated Slack app identity or dedicated principal
-- (persona-style bots that can be assigned as a principal's default bot for
-- nanocode sessions).
ALTER TABLE public.bots
    ALTER COLUMN principal_id DROP NOT NULL,
    ALTER COLUMN slack_app_id DROP NOT NULL,
    ALTER COLUMN slack_bot_user_id DROP NOT NULL,
    ALTER COLUMN slack_bot_token DROP NOT NULL,
    ALTER COLUMN slack_signing_secret DROP NOT NULL,
    ADD CONSTRAINT bots_slack_identity_all_or_none CHECK (
        (slack_app_id IS NULL
            AND slack_bot_user_id IS NULL
            AND slack_bot_token IS NULL
            AND slack_signing_secret IS NULL)
        OR
        (slack_app_id IS NOT NULL
            AND slack_bot_user_id IS NOT NULL
            AND slack_bot_token IS NOT NULL
            AND slack_signing_secret IS NOT NULL)
    ),
    ADD CONSTRAINT bots_slack_requires_principal CHECK (
        slack_app_id IS NULL OR principal_id IS NOT NULL
    );

-- Optional default bot for nanocode sessions running under this principal.
-- Sessions keep this principal's permissions and secrets; the bot supplies
-- system prompt, model, and thinking level overrides.
ALTER TABLE public.principals
    ADD COLUMN default_bot_id bigint REFERENCES public.bots(id) ON DELETE SET NULL;

CREATE INDEX idx_principals_default_bot_id
    ON public.principals (default_bot_id)
    WHERE default_bot_id IS NOT NULL;
