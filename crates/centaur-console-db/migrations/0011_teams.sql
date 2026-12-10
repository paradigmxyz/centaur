CREATE TABLE public.teams (
    id bigserial PRIMARY KEY,
    slug text NOT NULL CHECK (slug ~ '^[a-z0-9][a-z0-9-]{0,62}$'),
    name text NOT NULL,
    description text,
    created_by_id bigint REFERENCES public.users(id) ON DELETE SET NULL,
    created_at timestamp(6) without time zone NOT NULL DEFAULT now(),
    updated_at timestamp(6) without time zone NOT NULL DEFAULT now()
);

CREATE UNIQUE INDEX idx_teams_slug ON public.teams (slug);
CREATE UNIQUE INDEX idx_teams_lower_name ON public.teams (lower(trim(name)));

CREATE TABLE public.team_members (
    id bigserial PRIMARY KEY,
    team_id bigint NOT NULL REFERENCES public.teams(id) ON DELETE CASCADE,
    user_id bigint NOT NULL REFERENCES public.users(id) ON DELETE CASCADE,
    added_by_id bigint REFERENCES public.users(id) ON DELETE SET NULL,
    created_at timestamp(6) without time zone NOT NULL DEFAULT now()
);

CREATE UNIQUE INDEX idx_team_members_team_user ON public.team_members (team_id, user_id);
CREATE INDEX idx_team_members_user_id ON public.team_members (user_id);

ALTER TABLE public.roles
    ADD COLUMN team_id bigint REFERENCES public.teams(id) ON DELETE RESTRICT,
    ADD CONSTRAINT roles_team_not_default CHECK (NOT (assign_by_default AND team_id IS NOT NULL));

CREATE INDEX idx_roles_team_id ON public.roles (team_id) WHERE team_id IS NOT NULL;
