-- Autonomous technology news discovery.
alter table public.stories
    add column if not exists region text not null default 'global'
        check (region in ('nigeria','africa','global')),
    add column if not exists topic_tags text[] not null default '{}',
    add column if not exists importance_score numeric(5,2)
        check (importance_score between 0 and 100),
    add column if not exists verification_status text not null default 'unverified'
        check (verification_status in ('unverified','developing','corroborated','disputed','false'));

create unique index if not exists idx_news_sources_name_unique
    on public.news_sources (lower(name));

create unique index if not exists idx_stories_canonical_url_unique
    on public.stories (canonical_url)
    where canonical_url is not null and canonical_url <> '';

create index if not exists idx_stories_discovery_queue
    on public.stories (status, discovered_at desc, importance_score desc);

create table if not exists public.atlas_discovery_state (
    key text primary key,
    last_run_at timestamptz,
    last_success_at timestamptz,
    last_error text,
    updated_at timestamptz not null default now()
);

insert into public.atlas_discovery_state (key)
values ('technology_news')
on conflict (key) do nothing;
