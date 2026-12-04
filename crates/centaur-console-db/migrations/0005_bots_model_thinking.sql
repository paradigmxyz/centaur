-- Optional pinned model and thinking level for named Slack bots.
-- NULL means inherit the brain's default model / thinking level.
ALTER TABLE public.bots
    ADD COLUMN model text,
    ADD COLUMN thinking_level text,
    ADD CONSTRAINT bots_thinking_level_check
        CHECK (thinking_level IS NULL OR thinking_level IN ('none', 'low', 'medium', 'high', 'xhigh', 'max', 'ultra'));
