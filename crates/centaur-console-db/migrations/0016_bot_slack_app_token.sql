-- Allow Console-managed Slack bots to connect via Socket Mode using an
-- encrypted App-Level Token (xapp-...) instead of (or alongside) a webhook
-- Signing Secret.
ALTER TABLE public.bots
    ADD COLUMN slack_app_token text,
    DROP CONSTRAINT bots_slack_identity_all_or_none,
    ADD CONSTRAINT bots_slack_identity_all_or_none CHECK (
        (slack_app_id IS NULL
            AND slack_bot_user_id IS NULL
            AND slack_bot_token IS NULL
            AND slack_signing_secret IS NULL
            AND slack_app_token IS NULL)
        OR
        (slack_app_id IS NOT NULL
            AND slack_bot_user_id IS NOT NULL
            AND slack_bot_token IS NOT NULL
            AND ((slack_signing_secret IS NOT NULL) <> (slack_app_token IS NOT NULL)))
    );
