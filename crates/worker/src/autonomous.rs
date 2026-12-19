//! Autonomous technology-news discovery using the GDELT DOC 2.0 API.
//! This module only discovers and queues candidate stories; it never marks a claim verified.
use anyhow::{Context, Result};
use chrono::{DateTime, NaiveDateTime, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::{env, time::Duration};
use tracing::{info, warn};
use uuid::Uuid;

const GDELT_URL: &str = "https://api.gdeltproject.org/api/v2/doc/doc";

#[derive(Debug, Deserialize)]
struct GdeltResponse {
    #[serde(default)]
    articles: Vec<GdeltArticle>,
}

#[derive(Debug, Deserialize)]
struct GdeltArticle {
    url: String,
    title: String,
    #[serde(default)]
    seendate: String,
    #[serde(default)]
    domain: String,
    #[serde(default)]
    sourcecountry: String,
    #[serde(default)]
    language: String,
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
    info!(interval_minutes, "ATLAS autonomous technology discovery started");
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
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .user_agent("ATLAS-News-Discovery/1.0 (technology journalism)")
        .build()?;
    let searches = [
        ("nigeria", "sourcecountry:NG"),
        ("africa", "(sourcecountry:ZA OR sourcecountry:KE OR sourcecountry:GH OR sourcecountry:EG OR sourcecountry:NG OR sourcecountry:RW OR sourcecountry:SN OR sourcecountry:TZ)"),
        ("global", ""),
    ];
    let mut inserted = 0usize;
    for (region, geography) in searches {
        let query = format!("{geography} (technology OR "artificial intelligence" OR startup OR fintech OR cybersecurity OR software OR semiconductor OR robotics)");
        let response = client.get(GDELT_URL)
            .query(&[("query", query.as_str()), ("mode", "ArtList"), ("format", "json"),
                     ("maxrecords", "75"), ("sort", "DateDesc"), ("timespan", "24h")])
            .send().await?.error_for_status()?;
        let payload: GdeltResponse = response.json().await
            .context("GDELT returned an unexpected response")?;
        for article in payload.articles {
            if article.url.trim().is_empty() || article.title.trim().is_empty() { continue; }
            let domain = if article.domain.trim().is_empty() { "unknown-source" } else { article.domain.trim() };
            let existing_source: Option<Uuid> = sqlx::query_scalar(
                "select id from public.news_sources where lower(name)=lower($1) order by created_at limit 1"
            ).bind(domain).fetch_optional(pool).await?;
            let source_id = match existing_source {
                Some(id) => id,
                None => sqlx::query_scalar::<_, Uuid>(
                    "insert into public.news_sources (name,source_type,url,config) values ($1,'api',$2,$3) returning id"
                ).bind(domain).bind(format!("https://{domain}"))
                 .bind(json!({"provider":"gdelt","region":region}))
                 .fetch_one(pool).await.context("could not create discovery source")?,
            };

            let published_at = parse_gdelt_date(&article.seendate);
            let tags = classify_topics(&article.title);
            let score = importance_score(&article.title, region);
            let raw = json!({"provider":"gdelt","domain":article.domain,"source_country":article.sourcecountry,
                             "language":article.language,"seen_date":article.seendate});
            let story_id = sqlx::query_scalar::<_, Uuid>(
                r#"insert into public.stories
                   (source_id,external_id,canonical_url,title,published_at,region,topic_tags,importance_score,raw_payload)
                   values ($1,$2,$2,$3,$4,$5,$6,$7::text::numeric,$8)
                   on conflict do nothing returning id"#
            ).bind(source_id).bind(&article.url).bind(&article.title).bind(published_at)
             .bind(region).bind(&tags).bind(score.to_string()).bind(raw).fetch_optional(pool).await?;
            if let Some(story_id) = story_id {
                queue_research(pool, story_id, region, &article.title, score).await?;
                inserted += 1;
            }
        }
    }
    sqlx::query("update public.atlas_discovery_state set last_run_at=now(), last_success_at=now(), last_error=null, updated_at=now() where key='technology_news'")
        .execute(pool).await?;
    info!(inserted, "autonomous discovery cycle completed");
    Ok(())
}

async fn queue_research(pool: &PgPool, story_id: Uuid, region: &str, title: &str, score: f64) -> Result<()> {
    // Avoid duplicate active research runs for the same story.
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
        sqlx::query("insert into public.job_outbox (topic,aggregate_id,payload) values ('agent.run', $1, $2)")
            .bind(run_id).bind(payload).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    info!(%story_id, %title, score, "new technology story discovered and queued for research");
    Ok(())
}

fn parse_gdelt_date(value: &str) -> Option<DateTime<Utc>> {
    NaiveDateTime::parse_from_str(value, "%Y%m%dT%H%M%SZ").ok()
        .map(|date| date.and_utc())
}

fn classify_topics(title: &str) -> Vec<String> {
    let value = title.to_lowercase();
    let mut tags = Vec::new();
    for (tag, terms) in [
        ("artificial-intelligence", &["ai", "artificial intelligence", "machine learning"][..]),
        ("startups", &["startup", "funding", "venture capital", "raises", "seed round"][..]),
        ("fintech", &["fintech", "payment", "banking", "digital currency"][..]),
        ("cybersecurity", &["cyber", "hack", "ransomware", "data breach"][..]),
        ("software", &["software", "developer", "open source", "programming"][..]),
        ("hardware", &["chip", "semiconductor", "processor", "robotics"][..]),
        ("telecommunications", &["telecom", "5g", "broadband", "mobile network"][..]),
    ] {
        if terms.iter().any(|term| value.contains(term)) { tags.push(tag.to_owned()); }
    }
    if tags.is_empty() { tags.push("technology".to_owned()); }
    tags
}

fn importance_score(title: &str, region: &str) -> f64 {
    let value = title.to_lowercase();
    let high_impact = ["launches", "acquires", "funding", "raises", "billion", "million",
                       "regulation", "breach", "outage", "artificial intelligence", "chip"];
    let signal = high_impact.iter().filter(|term| value.contains(**term)).count() as f64;
    let regional_weight = match region { "nigeria" => 8.0, "africa" => 5.0, _ => 0.0 };
    (35.0 + signal * 8.0 + regional_weight).min(85.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn classifies_ai_and_fintech_topics() {
        let tags = classify_topics("Nigerian fintech startup launches AI payment platform");
        assert!(tags.contains(&"artificial-intelligence".to_owned()));
        assert!(tags.contains(&"fintech".to_owned()));
        assert!(tags.contains(&"startups".to_owned()));
    }
    #[test]
    fn score_is_bounded() {
        let score = importance_score("Major AI startup raises billion dollar funding", "nigeria");
        assert!((0.0..=100.0).contains(&score));
    }
    #[test]
    fn parses_gdelt_timestamp() {
        assert!(parse_gdelt_date("20261219T071500Z").is_some());
        assert!(parse_gdelt_date("invalid").is_none());
    }
}
