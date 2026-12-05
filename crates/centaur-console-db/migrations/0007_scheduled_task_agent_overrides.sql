-- The harness, model, and reasoning level a scheduled task's agent turn
-- requests. NULL leaves the deployment default in place.
ALTER TABLE public.scheduled_tasks ADD COLUMN harness character varying;
ALTER TABLE public.scheduled_tasks ADD COLUMN model character varying;
ALTER TABLE public.scheduled_tasks ADD COLUMN reasoning character varying;
