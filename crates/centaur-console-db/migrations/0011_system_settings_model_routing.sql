-- Custom LLM-classified model routing rules for new nanocode threads, edited
-- on the Console's System Settings page. NULL means unconfigured.
ALTER TABLE public.system_settings ADD COLUMN model_routing jsonb;
