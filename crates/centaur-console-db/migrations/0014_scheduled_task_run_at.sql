-- A one-time run for a task without a cron schedule: the scheduler starts the
-- task once at this time. NULL for recurring and manual tasks.
ALTER TABLE public.scheduled_tasks ADD COLUMN run_at timestamp(6) without time zone;
