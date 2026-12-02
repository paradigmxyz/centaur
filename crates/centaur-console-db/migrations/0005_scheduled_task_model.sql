-- The model and reasoning level a scheduled task's agent turn requests. NULL
-- leaves the deployment's harness default in place.
ALTER TABLE public.scheduled_tasks ADD COLUMN model character varying;
ALTER TABLE public.scheduled_tasks ADD COLUMN reasoning character varying;
