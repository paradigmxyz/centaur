-- Whether a skill's name and description are listed in an agent's system
-- prompt. Unlisted skills stay readable and searchable on demand.
ALTER TABLE public.skills ADD COLUMN listed_in_prompt boolean DEFAULT true NOT NULL;
