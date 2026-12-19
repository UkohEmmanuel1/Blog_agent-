-- Source-level article records let ATLAS cluster multiple reports into one story.
create table if not exists public.story_sources (
    id uuid primary key default gen_random_uuid(),
    story_id uuid not null references public.stories(id) on delete cascade,
    source_id uuid references public.news_sources(id) on delete set null,
    normalized_url text not null unique,
    original_url text not null,
    title text not null,
    published_at timestamptz,
    discovered_at timestamptz not null default now(),
    metadata jsonb not null default '{}'::jsonb
);
alter table public.story_sources add column if not exists region text not null default 'global' check (region in ('nigeria','africa','global'));

create index if not exists idx_story_sources_story on public.story_sources(story_id, discovered_at desc);
create index if not exists idx_story_sources_source on public.story_sources(source_id);

insert into public.story_sources (story_id, source_id, normalized_url, original_url, title, published_at, metadata)
select s.id, s.source_id, s.canonical_url, s.canonical_url, s.title, s.published_at,
       jsonb_build_object('backfilled', true)
from public.stories s
where s.canonical_url is not null and btrim(s.canonical_url) <> ''
on conflict (normalized_url) do nothing;

create table if not exists public.atlas_trend_snapshots (
    id uuid primary key default gen_random_uuid(),
    region text not null check (region in ('nigeria','africa','global')),
    topic text not null,
    story_count integer not null check (story_count >= 0),
    previous_story_count integer not null default 0 check (previous_story_count >= 0),
    trend_score numeric(7,2) not null default 0,
    window_started_at timestamptz not null,
    window_ended_at timestamptz not null,
    created_at timestamptz not null default now(),
    unique (region, topic, window_started_at, window_ended_at)
);
create index if not exists idx_atlas_trends_region_created
    on public.atlas_trend_snapshots(region, created_at desc);
