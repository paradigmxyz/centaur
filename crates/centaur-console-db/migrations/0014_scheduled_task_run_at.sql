-- Optional one-shot execution time (UTC) for a scheduled task. Mutually
-- exclusive with `cron_expression`: once it runs, `next_run_at` clears to NULL
-- and it does not run again.
ALTER TABLE public.scheduled_tasks ADD COLUMN run_at timestamp(6) without time zone;
ALTER TABLE public.scheduled_tasks
    ADD CONSTRAINT scheduled_tasks_at_most_one_schedule
    CHECK (cron_expression IS NULL OR run_at IS NULL);
