-- Whether a skill's name and description are listed in agents' system
-- prompts. Unlisted skills stay readable and searchable on demand. A person
-- lists a skill in the Console; nothing is listed by default.
ALTER TABLE public.skills ADD COLUMN listed_in_prompt boolean DEFAULT false NOT NULL;
