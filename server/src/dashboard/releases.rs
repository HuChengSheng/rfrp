//! Public GitHub release metadata only. Never forward a console request or credentials.
use super::*;
use serde::Deserialize;
use tokio::{sync::Mutex, time::Instant};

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

const AUTO: Duration = Duration::from_secs(15 * 60);
const RETRY: Duration = Duration::from_secs(5 * 60);

#[derive(Clone, Copy)]
struct Check {
    at: Instant,
    latest: Option<Version>,
}

impl Check {
    fn interval(self) -> Duration {
        if self.latest.is_some() { AUTO } else { RETRY }
    }

    fn data(self, current: Option<Version>) -> Value {
        let state = match (current, self.latest) {
            (Some(a), Some(b)) if b > a => "update",
            (Some(a), Some(b)) if a == b => "current",
            _ => "unknown",
        };
        // A newly opened tab only waits out the remaining gateway cache lifetime.
        json!({
            "state": state,
            "latest": self.latest.map(|[a,b,c]| format!("{a}.{b}.{c}")),
            "check_in_ms": self.interval().saturating_sub(self.at.elapsed()).as_millis(),
        })
    }
}

static CACHE: Mutex<Option<Check>> = Mutex::const_new(None);

async fn check(
    cache: &Mutex<Option<Check>>,
    refresh: bool,
    lookup: impl std::future::Future<Output = Option<Version>>,
) -> Check {
    let requested = Instant::now();
    let mut cache = cache.lock().await;
    if let Some(entry) = *cache {
        // Manual checks bypass the cache but share a lookup that finished while waiting.
        if entry.at > requested || (!refresh && entry.at.elapsed() < entry.interval()) {
            return entry;
        }
    }
    let latest = timeout(Duration::from_secs(7), lookup).await.ok().flatten();
    let entry = Check { at: Instant::now(), latest };
    *cache = Some(entry);
    entry
}

pub(super) async fn status(refresh: bool) -> Reply {
    let current = parse(env!("CARGO_PKG_VERSION"));
    let entry = check(&CACHE, refresh, async {
        fetch(current?).await.ok().flatten()
    }).await;
    let data = entry.data(current);
    reply(StatusCode::OK, data.to_string().into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn manual_refresh_bypasses_the_cache_and_shares_the_result() {
        let cache = Mutex::new(None);
        let current = Some([0, 3, 0]);
        let next = Some([0, 3, 1]);
        let first = check(&cache, false, async { current }).await;
        assert_eq!(first.data(current)["state"], "current");
        tokio::time::advance(Duration::from_secs(60)).await;
        let cached = check(&cache, false, async { panic!("too soon") }).await;
        assert_eq!(cached.data(current)["check_in_ms"], 840_000);
        let (updated, other) = tokio::join!(
            biased;
            check(&cache, true, async {
                tokio::time::sleep(Duration::from_millis(10)).await;
                next
            }),
            check(&cache, true, async { panic!("duplicate lookup") }),
        );
        assert_eq!(updated.data(current)["state"], "update");
        assert_eq!(other.data(current)["latest"], "0.3.1");
        let cached = check(&cache, false, async { panic!("not cached") }).await;
        assert_eq!(cached.latest, next);
    }

    #[tokio::test(start_paused = true)]
    async fn automatic_expiry_and_retry_do_not_report_stale_success() {
        let cache = Mutex::new(None);
        let current = Some([0, 3, 0]);
        check(&cache, false, async { current }).await;
        tokio::time::advance(AUTO).await;
        let failed = check(&cache, false, std::future::pending()).await;
        assert_eq!(failed.data(current)["state"], "unknown");
        assert_eq!(failed.data(current)["check_in_ms"], 300_000);
        tokio::time::advance(RETRY).await;
        let updated = check(&cache, false, async { Some([0, 3, 1]) }).await;
        assert_eq!(updated.data(current)["state"], "update");
    }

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
