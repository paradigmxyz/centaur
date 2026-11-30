-- Named Slack bots backed by Centaur brain + Code Mode, each with its own
-- prompt, dedicated principal, Slack app credentials (encrypted at rest), and
-- role-based invocation policy.
CREATE TABLE public.bots (
    id bigserial PRIMARY KEY,
    slug text NOT NULL UNIQUE,
    name text NOT NULL,
    description text,
    principal_id bigint NOT NULL UNIQUE REFERENCES public.principals(id) ON DELETE RESTRICT,
    system_prompt text,
    access_mode text NOT NULL DEFAULT 'roles',
    slack_app_id text NOT NULL,
    slack_bot_user_id text NOT NULL,
    slack_bot_token text NOT NULL,
    slack_signing_secret text NOT NULL,
    enabled boolean NOT NULL DEFAULT true,
    created_by_id bigint REFERENCES public.users(id) ON DELETE SET NULL,
    created_at timestamp(6) without time zone NOT NULL DEFAULT now(),
    updated_at timestamp(6) without time zone NOT NULL DEFAULT now(),
    CONSTRAINT bots_access_mode_check CHECK (access_mode IN ('everyone', 'roles'))
);

CREATE TABLE public.bot_allowed_roles (
    id bigserial PRIMARY KEY,
    bot_id bigint NOT NULL REFERENCES public.bots(id) ON DELETE CASCADE,
    role_id bigint NOT NULL REFERENCES public.roles(id) ON DELETE CASCADE,
    created_at timestamp(6) without time zone NOT NULL DEFAULT now(),
    UNIQUE (bot_id, role_id)
);

CREATE INDEX idx_bot_allowed_roles_role_id ON public.bot_allowed_roles (role_id);
