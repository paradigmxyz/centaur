create schema if not exists watch;

-- Durable session subscriptions keyed per (principal, resource_key, role).
create table if not exists watch.session_watches (
    id text primary key default ('wat_' || replace(gen_random_uuid()::text, '-', '')),
    principal text not null,
    resource_key text not null,
    role text not null,
    thread_key text not null,
    requester_id text,
    status text not null default 'active'
        check (status in ('active', 'paused', 'released', 'expired')),
    head_sha text,
    pending_kinds text[] not null default '{}',
    expire_on_dispatch boolean not null default false,
    not_before timestamptz,
    fallback_at timestamptz not null,
    expires_at timestamptz not null,
    created_at timestamptz not null default now(),
    updated_at timestamptz not null default now()
);

create unique index if not exists session_watches_active_owner_idx
    on watch.session_watches (principal, resource_key, role)
    where status in ('active', 'paused');

create index if not exists session_watches_active_resource_idx
    on watch.session_watches (resource_key)
    where status = 'active';

create index if not exists session_watches_active_head_sha_idx
    on watch.session_watches (head_sha)
    where status = 'active' and head_sha is not null;

create index if not exists session_watches_active_thread_idx
    on watch.session_watches (principal, thread_key)
    where status in ('active', 'paused');

create index if not exists session_watches_due_idx
    on watch.session_watches (not_before, fallback_at)
    where status = 'active';

-- Durable single-flight dispatch records & channel delivery handoff pointers.
-- Snapshots session identity + frozen prepared input so retries survive deploys
-- and reply delivery survives mid-turn Watch release.
create table if not exists watch.watch_dispatches (
    id text primary key default ('wd_' || replace(gen_random_uuid()::text, '-', '')),
    watch_id text not null references watch.session_watches(id) on delete cascade,
    thread_key text not null,
    principal text not null,
    requester_id text,
    resource_key text not null,
    role text not null,
    kinds text[] not null,
    terminal boolean not null default false,
    prepared_input jsonb,
    execution_id text,
    phase text not null default 'prepared'
        check (phase in ('prepared', 'submitted', 'completed', 'failed', 'delivered')),
    attempts integer not null default 0,
    next_try_at timestamptz not null default now(),
    lease_token text,
    lease_until timestamptz,
    last_error text,
    provider_message_id text,
    delivery_lease_until timestamptz,
    delivered_at timestamptz,
    created_at timestamptz not null default now(),
    updated_at timestamptz not null default now()
);

create unique index if not exists watch_dispatches_one_inflight_per_watch_idx
    on watch.watch_dispatches (watch_id)
    where phase in ('prepared', 'submitted');

create index if not exists watch_dispatches_worker_due_idx
    on watch.watch_dispatches (next_try_at, lease_until)
    where phase in ('prepared', 'submitted');

create index if not exists watch_dispatches_bot_handoff_idx
    on watch.watch_dispatches (delivery_lease_until, created_at)
    where execution_id is not null and delivered_at is null and phase in ('submitted', 'completed');
