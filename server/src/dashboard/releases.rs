//! Public GitHub release metadata only. Never forward a console request or credentials.
use super::*;
use serde::Deserialize;
use std::time::Instant;
use tokio::sync::Mutex;

type Version = [u64; 3];

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
}

fn parse(tag: &str) -> Option<Version> {
    let mut parts = tag.strip_prefix('v').unwrap_or(tag).split('.');
    let mut version = [0; 3];
    for value in &mut version {
        let part = parts.next()?;
        if !part.bytes().all(|b| b.is_ascii_digit()) || (part.len() > 1 && part.starts_with('0')) {
            return None;
        }
        *value = part.parse().ok()?;
    }
    parts.next().is_none().then_some(version)
}

fn newest(releases: &[Release], current: Version) -> Option<Version> {
    releases
        .iter()
        .filter(|r| !r.draft && !r.prerelease && r.tag_name.starts_with('v'))
        .filter_map(|r| parse(&r.tag_name))
        .filter(|v| v[0] == current[0])
        .max()
}

async fn fetch(current: Version) -> Result<Option<Version>> {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .user_agent("rfrp-release-check")
        .https_only(true)
        .build()?;
    let mut best = None;
    for page in 1..=5 {
        let url = format!(
            "https://api.github.com/repos/HuChengSheng/rfrp/releases?per_page=100&page={page}"
        );
        let mut res = client.get(url).send().await?.error_for_status()?;
        let mut body = Vec::new();
        while let Some(chunk) = res.chunk().await? {
            anyhow::ensure!(
                body.len() + chunk.len() <= 8 * 1024 * 1024,
                "release list too large"
            );
            body.extend_from_slice(&chunk);
        }
        let releases: Vec<Release> = serde_json::from_slice(&body)?;
        best = best.max(newest(&releases, current));
        if releases.len() < 100 {
            return Ok(best);
        }
    }
    // An incomplete result must not produce a false "up to date" badge.
    Ok(None)
}

static CACHE: Mutex<Option<(Instant, Value)>> = Mutex::const_new(None);

pub(super) async fn status() -> Reply {
    let mut cache = CACHE.lock().await;
    if let Some((until, result)) = cache.as_ref() {
        if *until > Instant::now() {
            return reply(StatusCode::OK, result.to_string().into());
        }
    }
    let current = parse(env!("CARGO_PKG_VERSION"));
    let latest = match current {
        Some(v) => timeout(Duration::from_secs(7), fetch(v))
            .await
            .ok()
            .and_then(Result::ok)
            .flatten(),
        None => None,
    };
    let state = match (current, latest) {
        (Some(a), Some(b)) if b > a => "update",
        (Some(a), Some(b)) if a == b => "current",
        _ => "unknown",
    };
    let data = json!({"state":state, "latest":latest.map(|[a,b,c]| format!("{a}.{b}.{c}"))});
    let ttl = if latest.is_some() { 6 * 3600 } else { 900 };
    *cache = Some((Instant::now() + Duration::from_secs(ttl), data.clone()));
    reply(StatusCode::OK, data.to_string().into())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn selects_published_stable_tags_by_numeric_series() {
        let mut rows: Vec<_> = [
            "v0.1.9",
            "v0.1.10",
            "v0.1.11-rc.1",
            "v1.0.0",
            "v1.1.0",
            "v0.1.14",
            "v0.1.15",
            "v0.01.19",
            "2.0.0",
            "v0.1.90/path",
        ]
        .iter()
        .map(|tag| Release {
            tag_name: tag.to_string(),
            draft: false,
            prerelease: false,
        })
        .collect();
        rows[5].draft = true;
        rows[6].prerelease = true;
        assert_eq!(newest(&rows, [0, 1, 1]), Some([0, 1, 10]));
        rows.push(Release {
            tag_name: "v0.2.0".into(),
            draft: false,
            prerelease: false,
        });
        assert_eq!(newest(&rows, [0, 1, 1]), Some([0, 2, 0]));
        assert_eq!(newest(&rows, [1, 0, 1]), Some([1, 1, 0]));
        assert_eq!(newest(&rows, [2, 0, 0]), None);
    }
}
