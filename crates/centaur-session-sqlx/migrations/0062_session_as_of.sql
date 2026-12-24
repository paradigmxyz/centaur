alter table sessions
    add column if not exists as_of text;
