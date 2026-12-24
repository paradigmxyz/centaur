ALTER TABLE public.broker_credentials
    ADD COLUMN IF NOT EXISTS private_key text;
