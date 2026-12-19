//! Autonomous technology-news discovery, story clustering, and regional trend snapshots.
use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::{collections::HashSet, env, time::Duration};
use tracing::{info, warn};
use uuid::Uuid;

const GDELT_URL: &str = "https://api.gdeltproject.org/api/v2/doc/doc";

#[derive(Debug, Deserialize)]
struct GdeltResponse { #[serde(default)] articles: Vec<GdeltArticle> }

#[derive(Debug, Deserialize)]
struct GdeltArticle {
    url: String,
    title: String,
    #[serde(default)] seendate: String,
    #[serde(default)] domain: String,
    #[serde(default)] sourcecountry: String,
    #[serde(default)] language: String,
}

pub async fn run_forever(pool: PgPool) {
    let interval_minutes = env::var("ATLAS_DISCOVERY_INTERVAL_MINUTES")
        .ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(15).clamp(5, 1440);
    let enabled = env::var("ATLAS_AUTONOMOUS_DISCOVERY")
        .map(|v| v.eq_ignore_ascii_case("true") || v == "1").unwrap_or(false);
    if !enabled {
        info!("autonomous discovery disabled; set ATLAS_AUTONOMOUS_DISCOVERY=true to enable");
        return;
    }
    info!(interval_minutes, "ATLAS autonomous discovery started");
    loop {
        if let Err(error) = discover_once(&pool).await {
            warn!(%error, "autonomous discovery cycle failed");
            let _ = sqlx::query("update public.atlas_discovery_state set last_run_at=now(), last_error=$2, updated_at=now() where key='technology_news'")
                .bind(error.to_string()).execute(&pool).await;
        }
        tokio::time::sleep(Duration::from_secs(interval_minutes * 60)).await;
    }
}

async fn discover_once(pool: &PgPool) -> Result<()> {
    let client = reqwest::Client::builder().timeout(Duration::from_secs(30))
        .user_agent("ATLAS-News-Discovery/1.0 (technology journalism)").build()?;
    let searches = [
        ("nigeria", "sourcecountry:NG"),
        ("africa", "(sourcecountry:ZA OR sourcecountry:KE OR sourcecountry:GH OR sourcecountry:EG OR sourcecountry:NG OR sourcecountry:RW OR sourcecountry:SN OR sourcecountry:TZ)"),
        ("global", ""),
    ];
    let mut inserted = 0usize;
    let mut attached = 0usize;
    for (region, geography) in searches {
        let query = format!(r#"{geography} (technology OR "artificial intelligence" OR startup OR fintech OR cybersecurity OR software OR semiconductor OR robotics)"#);
        let response = client.get(GDELT_URL)
            .query(&[("query", query.as_str()), ("mode", "ArtList"), ("format", "json"),
                     ("maxrecords", "75"), ("sort", "DateDesc"), ("timespan", "24h")])
            .send().await?.error_for_status()?;
        let payload: GdeltResponse = response.json().await.context("GDELT returned an unexpected response")?;
        for article in payload.articles {
            if article.url.trim().is_empty() || article.title.trim().is_empty() { continue; }
            let Some(normalized_url) = normalize_url(&article.url) else { continue; };
            let domain = if article.domain.trim().is_empty() { "unknown-source" } else { article.domain.trim() };
            let source_id = register_source(pool, domain, region).await?;
            let tags = classify_topics(&article.title);
            let score = importance_score(&article.title, region);
            let raw = json!({"provider":"gdelt","domain":article.domain,"source_country":article.sourcecountry,
                             "language":article.language,"seen_date":article.seendate});
            let existing = find_similar_story(pool, &article.title, region).await?;
            let story_id = match existing {
                Some(id) => {
                    sqlx::query("update public.stories set importance_score=greatest(coalesce(importance_score,0),$2::numeric), topic_tags=(select array_agg(distinct tag) from unnest(topic_tags || $3::text[]) tag), updated_at=now() where id=$1")
                        .bind(id).bind(score).bind(&tags).execute(pool).await?;
                    attached += 1;
                    id
                }
                None => {
                    let id = sqlx::query_scalar::<_, Uuid>(
                        "insert into public.stories (source_id,external_id,canonical_url,title,region,topic_tags,importance_score,raw_payload) values ($1,$2,$2,$3,$4,$5,$6,$7) on conflict do nothing returning id"
                    ).bind(source_id).bind(&normalized_url).bind(&article.title).bind(region)
                     .bind(&tags).bind(score).bind(&raw).fetch_optional(pool).await?;
                    match id {
                        Some(id) => { inserted += 1; id }
                        None => continue,
                    }
                }
            };
            let stored = sqlx::query(
                "insert into public.story_sources (story_id,source_id,normalized_url,original_url,title,metadata,region) values ($1,$2,$3,$4,$5,$6,$7) on conflict (normalized_url) do nothing"
            ).bind(story_id).bind(source_id).bind(&normalized_url).bind(&article.url)
             .bind(&article.title).bind(&raw).bind(region).execute(pool).await?;
            if stored.rows_affected() > 0 && !story_has_research(pool, story_id).await? {
                queue_research(pool, story_id, region, &article.title, score).await?;
            }
        }
    }
    refresh_trends(pool).await?;
    sqlx::query("update public.atlas_discovery_state set last_run_at=now(), last_success_at=now(), last_error=null, updated_at=now() where key='technology_news'")
        .execute(pool).await?;
    info!(inserted, attached, "discovery and clustering cycle completed");
    Ok(())
}

async fn register_source(pool: &PgPool, domain: &str, region: &str) -> Result<Uuid> {
    let url = format!("https://{}", domain.trim().trim_start_matches("www."));
    let id = sqlx::query_scalar::<_, Uuid>(
        "insert into public.news_sources (name,source_type,url,config) values ($1,'website',$2,$3) on conflict ((lower(name))) do update set url=coalesce(public.news_sources.url,excluded.url), updated_at=now() returning id"
    ).bind(domain.to_lowercase()).bind(url)
     .bind(json!({"discovery_provider":"gdelt","last_seen_region":region}))
     .fetch_one(pool).await.context("could not register source domain")?;
    Ok(id)
}

async fn find_similar_story(pool: &PgPool, title: &str, region: &str) -> Result<Option<Uuid>> {
    let candidates = sqlx::query_as::<_, (Uuid, String)>(
        "select id,title from public.stories where discovered_at >= now()-interval '72 hours' and (region=$1 or region='global' or ($1='africa' and region='nigeria') or $1='global') order by discovered_at desc limit 250"
    ).bind(region).fetch_all(pool).await?;
    let mut best: Option<(Uuid, f64)> = None;
    for (id, candidate_title) in candidates {
        let score = title_similarity(title, &candidate_title);
        if score >= 0.62 && best.map(|(_, current)| score > current).unwrap_or(true) {
            best = Some((id, score));
        }
    }
    Ok(best.map(|(id, _)| id))
}

async fn story_has_research(pool: &PgPool, story_id: Uuid) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "select exists(select 1 from public.agent_runs where task_type='content.research' and input->>'story_id'=$1 and status in ('queued','running','succeeded'))"
    ).bind(story_id.to_string()).fetch_one(pool).await?)
}

async fn queue_research(pool: &PgPool, story_id: Uuid, region: &str, title: &str, score: f64) -> Result<()> {
    let mut tx = pool.begin().await?;
    let exists: bool = sqlx::query_scalar(
        "select exists(select 1 from public.agent_runs where task_type='content.research' and input->>'story_id'=$1 and status in ('queued','running','succeeded'))"
    ).bind(story_id.to_string()).fetch_one(&mut *tx).await?;
    if !exists {
        let run_id = Uuid::new_v4();
        let input = json!({"story_id":story_id,"discovery":"autonomous","region":region,"importance_score":score});
        sqlx::query("insert into public.agent_runs (id,task_type,status,input) values ($1,'content.research','queued',$2)")
            .bind(run_id).bind(&input).execute(&mut *tx).await?;
        let payload = json!({"outbox_id":Uuid::new_v4(),"agent_run_id":run_id,"task_type":"content.research","input":input});
        sqlx::query("insert into public.job_outbox (topic,aggregate_id,payload) values ('agent.run',$1,$2)")
            .bind(run_id).bind(payload).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    info!(%story_id, %title, score, "story research queued");
    Ok(())
}

async fn refresh_trends(pool: &PgPool) -> Result<()> {
    sqlx::query(
        r#"with current_counts as (
             select ss.region, t.topic, count(distinct ss.story_id)::int as current_count
             from public.story_sources ss
             join public.stories s on s.id=ss.story_id
             cross join lateral unnest(s.topic_tags) as t(topic)
             where ss.discovered_at >= now()-interval '24 hours'
             group by ss.region, t.topic
           ), previous_counts as (
             select ss.region, t.topic, count(distinct ss.story_id)::int as previous_count
             from public.story_sources ss
             join public.stories s on s.id=ss.story_id
             cross join lateral unnest(s.topic_tags) as t(topic)
             where ss.discovered_at >= now()-interval '48 hours'
               and ss.discovered_at < now()-interval '24 hours'
             group by ss.region, t.topic
           )
           insert into public.atlas_trend_snapshots
             (region,topic,story_count,previous_story_count,trend_score,window_started_at,window_ended_at)
           select c.region,c.topic,c.current_count,coalesce(p.previous_count,0),
             (c.current_count * 10.0 + greatest(c.current_count-coalesce(p.previous_count,0),0) * 5.0),
             date_trunc('hour',now())-interval '24 hours',date_trunc('hour',now())
           from current_counts c left join previous_counts p using(region,topic)
           on conflict (region,topic,window_started_at,window_ended_at)
           do update set story_count=excluded.story_count,
             previous_story_count=excluded.previous_story_count,trend_score=excluded.trend_score,
             created_at=now()"#
    ).execute(pool).await?;
    Ok(())
}

fn normalize_url(input: &str) -> Option<String> {
    let trimmed = input.trim();
    let (scheme, rest) = trimmed.split_once("://")?;
    if !matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https") { return None; }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = rest[..authority_end].to_ascii_lowercase();
    if authority.is_empty() || authority.contains('@') { return None; }
    let host = authority.strip_prefix("www.").unwrap_or(&authority);
    let mut path_and_query = &rest[authority_end..];
    if let Some((path, _)) = path_and_query.split_once('#') { path_and_query = path; }
    let (path, query) = path_and_query.split_once('?').unwrap_or((path_and_query, ""));
    let path = if path.is_empty() { "/" } else { path.trim_end_matches('/') };
    let mut kept = query.split('&').filter(|part| !part.is_empty() && {
        let key = part.split('=').next().unwrap_or("").to_ascii_lowercase();
        !key.starts_with("utm_") && !matches!(key.as_str(), "fbclid"|"gclid"|"mc_cid"|"mc_eid"|"ref"|"source")
    }).collect::<Vec<_>>();
    kept.sort_unstable();
    let query = if kept.is_empty() { String::new() } else { format!("?{}",kept.join("&")) };
    let scheme = if scheme.eq_ignore_ascii_case("http") { "https" } else { "https" };
    Some(format!("{scheme}://{host}{path}{query}"))
}

fn title_similarity(a: &str, b: &str) -> f64 {
    let left = title_tokens(a);
    let right = title_tokens(b);
    if left.is_empty() || right.is_empty() { return 0.0; }
    let intersection = left.intersection(&right).count() as f64;
    intersection / (left.len() + right.len() - intersection) as f64
}

fn title_tokens(value: &str) -> HashSet<String> {
    let stop = ["the","a","an","and","or","for","to","of","in","on","at","with","by","from","as","is","are","after","amid"];
    value.to_lowercase().split(|c: char| !c.is_alphanumeric())
        .filter(|word| word.len() > 2 && !stop.contains(word))
        .map(str::to_owned).collect()
}

fn classify_topics(title: &str) -> Vec<String> {
    let value = title.to_lowercase();
    let mut tags = Vec::new();
    for (tag, terms) in [
        ("artificial-intelligence", &["ai","artificial intelligence","machine learning"][..]),
        ("startups", &["startup","funding","venture capital","raises","seed round"][..]),
        ("fintech", &["fintech","payment","banking","digital currency"][..]),
        ("cybersecurity", &["cyber","hack","ransomware","data breach"][..]),
        ("software", &["software","developer","open source","programming"][..]),
        ("hardware", &["chip","semiconductor","processor","robotics"][..]),
        ("telecommunications", &["telecom","5g","broadband","mobile network"][..]),
    ] {
        if terms.iter().any(|term| value.contains(term)) { tags.push(tag.to_owned()); }
    }
    if tags.is_empty() { tags.push("technology".to_owned()); }
    tags
}

fn importance_score(title: &str, region: &str) -> f64 {
    let value = title.to_lowercase();
    let signals = ["launches","acquires","funding","raises","billion","million","regulation","breach","outage","artificial intelligence","chip"];
    let signal = signals.iter().filter(|term| value.contains(**term)).count() as f64;
    let regional_weight = match region { "nigeria" => 8.0, "africa" => 5.0, _ => 0.0 };
    (35.0 + signal * 8.0 + regional_weight).min(85.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn normalizes_tracking_parameters_and_fragments() {
        assert_eq!(normalize_url("HTTP://WWW.Example.com/news/?utm_source=x&b=2&a=1#top").as_deref(),
                   Some("https://example.com/news?a=1&b=2"));
    }
    #[test]
    fn rejects_non_http_urls() { assert!(normalize_url("javascript:alert(1)").is_none()); }
    #[test]
    fn clusters_reworded_reports_with_shared_entities() {
        assert!(title_similarity("Nigerian startup raises $5m to expand AI payments",
                                 "AI payments startup in Nigeria secures $5m funding") >= 0.62);
    }
    #[test]
    fn unrelated_titles_do_not_cluster() {
        assert!(title_similarity("Apple unveils new laptop", "Kenya launches national broadband plan") < 0.62);
    }
    #[test]
    fn classifies_ai_and_fintech_topics() {
        let tags=classify_topics("Nigerian fintech startup launches AI payment platform");
        assert!(tags.contains(&"artificial-intelligence".to_owned()));
        assert!(tags.contains(&"fintech".to_owned()));
        assert!(tags.contains(&"startups".to_owned()));
    }
    #[test]
    fn score_is_bounded() {
        assert!((0.0..=100.0).contains(&importance_score("Major AI startup raises billion dollar funding","nigeria")));
    }
}
