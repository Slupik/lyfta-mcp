//! Public `GET /healthz`: liveness and deployed version, shared by all apps on the VPS.
//! It never calls Lyfta; `status` reflects the last real API call made by a tool.

use std::{
    sync::{
        OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{
    http::header::{CACHE_CONTROL, CONTENT_TYPE},
    response::IntoResponse,
};
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};

const SERVICE: &str = "lyfta-mcp";
/// A Lyfta failure older than this no longer marks the service as degraded.
const DEGRADED_FOR_SECS: u64 = 15 * 60;

struct Startup {
    started_at: String,
    deployed_at: Option<String>,
}

static STARTUP: OnceLock<Startup> = OnceLock::new();
/// Unix seconds of the last failed Lyfta call (network, 5xx, 401/403); 0 = last call was fine.
static LAST_FAILURE: AtomicU64 = AtomicU64::new(0);

/// Records process start and binary mtime; call once at startup.
pub fn init() {
    STARTUP.get_or_init(|| Startup {
        started_at: rfc3339(SystemTime::now()),
        // `vps-deploy` replaces the binary with `install`, so its mtime is the deploy time.
        deployed_at: std::fs::metadata("/proc/self/exe")
            .or_else(|_| std::env::current_exe().and_then(std::fs::metadata))
            .and_then(|meta| meta.modified())
            .ok()
            .map(rfc3339),
    });
}

/// The Lyfta API was unreachable, failed (5xx) or refused the key.
pub fn lyfta_failed() {
    LAST_FAILURE.store(unix_now().max(1), Ordering::Relaxed);
}

/// The Lyfta API answered without a server or auth error.
pub fn lyfta_answered() {
    LAST_FAILURE.store(0, Ordering::Relaxed);
}

pub async fn handler() -> impl IntoResponse {
    (
        [
            (CONTENT_TYPE, "application/json"),
            (CACHE_CONTROL, "no-store"),
        ],
        body().to_string(),
    )
}

fn body() -> Value {
    init();
    let startup = STARTUP.get().expect("initialised above");
    json!({
        "status": status(LAST_FAILURE.load(Ordering::Relaxed), unix_now()),
        "service": SERVICE,
        "commit": option_env!("BUILD_COMMIT").unwrap_or("unknown"),
        "build_time": option_env!("BUILD_TIME"),
        "deployed_at": startup.deployed_at,
        "started_at": startup.started_at,
    })
}

fn status(last_failure: u64, now: u64) -> &'static str {
    if last_failure != 0 && now.saturating_sub(last_failure) < DEGRADED_FOR_SECS {
        "degraded"
    } else {
        "ok"
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

fn rfc3339(time: SystemTime) -> String {
    DateTime::<Utc>::from(time).to_rfc3339_opts(SecondsFormat::Secs, true)
}

#[cfg(test)]
mod tests {
    use axum::{body::to_bytes, http::StatusCode};

    use super::*;

    #[tokio::test]
    async fn healthz_returns_the_shared_json_shape() {
        let response = handler().await.into_response();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[CONTENT_TYPE], "application/json");
        assert_eq!(response.headers()[CACHE_CONTROL], "no-store");
        let body: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
        let object = body.as_object().unwrap();
        let mut keys: Vec<_> = object.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "build_time",
                "commit",
                "deployed_at",
                "service",
                "started_at",
                "status"
            ]
        );
        assert!(matches!(body["status"].as_str(), Some("ok" | "degraded")));
        assert_eq!(body["service"], "lyfta-mcp");
        assert!(body["commit"].is_string());
        assert!(body["build_time"].is_string() || body["build_time"].is_null());
        for field in ["started_at", "deployed_at"] {
            let text = body[field].as_str().unwrap();
            assert!(text.ends_with('Z'), "{field}: {text}");
            DateTime::parse_from_rfc3339(text).unwrap();
        }
    }

    #[test]
    fn recent_lyfta_failure_degrades_status() {
        let now = 1_000_000;
        assert_eq!(status(0, now), "ok");
        assert_eq!(status(now - 60, now), "degraded");
        assert_eq!(status(now - DEGRADED_FOR_SECS, now), "ok");
    }
}
