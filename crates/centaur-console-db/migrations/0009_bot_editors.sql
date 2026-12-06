-- Non-admin Console users allowed to view and edit a bot's behavioral fields
-- (name, description, system_prompt, model, thinking_level) via Console or the
-- Code Mode connector.
CREATE TABLE public.bot_editors (
    id bigserial PRIMARY KEY,
    bot_id bigint NOT NULL REFERENCES public.bots(id) ON DELETE CASCADE,
    user_id bigint NOT NULL REFERENCES public.users(id) ON DELETE CASCADE,
    created_at timestamp(6) without time zone NOT NULL DEFAULT now(),
    UNIQUE (bot_id, user_id)
);

CREATE INDEX idx_bot_editors_user_id ON public.bot_editors (user_id);
