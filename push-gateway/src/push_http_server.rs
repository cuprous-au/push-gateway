use std::{
    io::{self},
    path::PathBuf,
};

use axum::{
    Router,
    body::Body,
    extract::{Path, State},
    http::StatusCode,
    routing::post,
};
use futures::StreamExt;
use log::info;
use moka::policy::EvictionPolicy;
use nom_openmetrics::{
    Family,
    parser::{eof_marker, family},
};
use serde::Deserialize;

use crate::metrics_cache::{FamiliesCache, FamiliesKey, FamiliesValue, MetricsCache, MetricsKey};

#[derive(Clone)]
struct RouteState {
    families_cache: FamiliesCache,
    max_metrics_per_family: u64,
}

async fn push_handler_with_job(
    State(state): State<RouteState>,
    Path(job): Path<String>,
    body: Body,
) -> StatusCode {
    push_handler(state, job, vec![], body).await
}

#[derive(Deserialize)]
struct JobWithLabels {
    job: String,
    labels: String,
}

async fn push_handler_with_job_and_labels(
    State(state): State<RouteState>,
    Path(path): Path<JobWithLabels>,
    body: Body,
) -> StatusCode {
    let labels = path
        .labels
        .split("/")
        .fold(
            (Vec::new(), None),
            |(mut labels, mut prev_key), path_item| {
                if let Some(key) = prev_key {
                    labels.push((key, path_item.to_string()));
                    prev_key = None;
                } else {
                    prev_key = Some(path_item.to_string());
                }
                (labels, prev_key)
            },
        )
        .0;
    push_handler(state, path.job, labels, body).await
}

async fn push_handler(
    state: RouteState,
    job: String,
    labels: Vec<(String, String)>,
    body: Body,
) -> StatusCode {
    let mut stream_body = body.into_data_stream();

    const DEFAULT_METRICS_FAMILY_CAPACITY: usize = 1024;
    let mut buf = Vec::with_capacity(DEFAULT_METRICS_FAMILY_CAPACITY);

    let family_key = FamiliesKey::new(job, labels);
    let mut family_value = FamiliesValue {
        descriptors: String::new(),
        metrics_cache: MetricsCache::builder()
            .max_capacity(state.max_metrics_per_family)
            .eviction_policy(EvictionPolicy::lru())
            .build(),
    };

    while let Some(bytes) = stream_body.next().await {
        let Ok(bytes) = bytes else {
            return StatusCode::BAD_REQUEST;
        };
        buf.extend_from_slice(&bytes);

        // The parser expects complete lines; leave a partial line for the next chunk.
        let Some(last_newline) = buf.iter().rposition(|&byte| byte == b'\n') else {
            continue;
        };
        let Ok(text) = std::str::from_utf8(&buf[..=last_newline]) else {
            return StatusCode::BAD_REQUEST;
        };
        let mut remaining = text;
        while let Ok((next, metric_family)) = family(remaining) {
            cache_metric_family(&mut family_value, remaining, metric_family);
            remaining = next;
        }
        if remaining.lines().any(|line| !line.starts_with("# ")) {
            return StatusCode::BAD_REQUEST;
        }
        buf.drain(..text.len() - remaining.len());
    }

    if !std::str::from_utf8(&buf).is_ok_and(|text| eof_marker(text).is_ok()) {
        return StatusCode::BAD_REQUEST;
    }

    if let Some(previous) = state.families_cache.get(&family_key) {
        for (key, value) in family_value.metrics_cache.iter() {
            previous.metrics_cache.insert((*key).clone(), value);
        }
        previous.metrics_cache.run_pending_tasks();
        family_value.metrics_cache = previous.metrics_cache;
    }

    state.families_cache.insert(family_key, family_value);
    state.families_cache.run_pending_tasks();

    StatusCode::OK
}

fn cache_metric_family(family_value: &mut FamiliesValue, text: &str, metric_family: Family) {
    for line in text.lines() {
        if line.starts_with('#') {
            family_value.descriptors.push_str(line);
            family_value.descriptors.push('\n');
        } else {
            break;
        }
    }

    for sample in metric_family.samples {
        let metric_key = MetricsKey::with_nom_name_and_labels(sample.name(), sample.labels());
        family_value
            .metrics_cache
            .insert(metric_key, sample.number());
    }

    family_value.metrics_cache.run_pending_tasks();
}

fn push_router(state: RouteState) -> Router {
    Router::new()
        .nest(
            "/metrics",
            Router::new().nest(
                "/job/{job}",
                Router::new()
                    .route("/{*labels}", post(push_handler_with_job_and_labels))
                    .route("/", post(push_handler_with_job)),
            ),
        )
        .with_state(state)
}

pub(crate) async fn task(
    push_http_path: PathBuf,
    families_cache: FamiliesCache,
    max_metrics_per_family: u64,
) -> Result<(), io::Error> {
    let router = push_router(RouteState {
        families_cache,
        max_metrics_per_family,
    });
    let listener = tokio::net::UnixListener::bind(&push_http_path)?;

    info!(
        "Push HTTP listening on {}",
        push_http_path.to_string_lossy()
    );
    axum::serve(listener, router).await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;

    use axum::http::{Request, header};
    use tower::ServiceExt;

    use super::*;

    fn post(body: Body) -> Request<Body> {
        Request::post("/metrics/job/some-job")
            .header(
                header::CONTENT_TYPE,
                "application/openmetrics-text; version=1.0.0; charset=utf-8",
            )
            .body(body)
            .unwrap()
    }

    #[tokio::test]
    async fn post_evse_metrics_split_across_body_chunks() {
        let payload = include_str!("../tests/fixtures/evse.openmetrics");
        let (first, rest) = payload.split_at(8 * 1024);
        let (rest, end) = rest.split_at(rest.len() - 3);
        let body = Body::from_stream(futures::stream::iter([
            Ok::<_, Infallible>(first),
            Ok(rest),
            Ok(end),
        ]));
        let families_cache = FamiliesCache::new(1);
        let response = push_router(RouteState {
            families_cache: families_cache.clone(),
            max_metrics_per_family: 1024,
        })
        .oneshot(post(body))
        .await
        .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let pushed = families_cache
            .get(&FamiliesKey::new("some-job".to_owned(), vec![]))
            .expect("pushed job should be cached");
        let expected_samples = payload
            .lines()
            .filter(|line| !line.starts_with('#'))
            .count();
        assert_eq!(
            pushed.metrics_cache.entry_count(),
            expected_samples as u64,
            "a successful push should cache every sample"
        );
    }

    #[tokio::test]
    async fn truncated_push_does_not_update_cached_metrics() {
        let families_cache = FamiliesCache::new(1);
        let router = push_router(RouteState {
            families_cache: families_cache.clone(),
            max_metrics_per_family: 10,
        });
        let response = router
            .clone()
            .oneshot(post(Body::from("sample 1\n# EOF\n")))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let response = router
            .oneshot(post(Body::from("sample 2\n# EO")))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let pushed = families_cache
            .get(&FamiliesKey::new("some-job".to_owned(), vec![]))
            .expect("previous push should still be cached");
        assert_eq!(
            pushed
                .metrics_cache
                .get(&MetricsKey::with_nom_name_and_labels("sample", &[])),
            Some(1.0)
        );
    }
}
