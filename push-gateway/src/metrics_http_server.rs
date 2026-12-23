use std::{
    io::{self},
    pin,
};

use async_stream::stream;
use axum::{
    Router,
    body::Body,
    extract::State,
    http::{StatusCode, header::CONTENT_TYPE},
    response::{IntoResponse, Response},
    routing::get,
};
use log::info;
use std::fmt::Write;
use tokio_stream::Stream;
use tower_http::compression::CompressionLayer;

use crate::metrics_cache::FamiliesCache;

#[derive(Clone)]
struct RouteState {
    families_cache: FamiliesCache,
}

async fn metrics_handler(State(state): State<RouteState>) -> impl IntoResponse {
    let stream_body: pin::Pin<Box<dyn Stream<Item = Result<String, io::Error>> + Send>> = Box::pin(
        stream! {
            for (families_k, families_v) in state.families_cache.iter() {
                yield Ok(families_v.descriptors);

                let mut job_labels = String::new();
                let _ = job_labels.write_fmt(format_args!("job=\"{}\"", families_k.job));
                for (label_k, label_v) in families_k.labels.iter() {
                    let _ = job_labels.write_fmt(format_args!(",{}=\"{}\"", label_k, label_v));
                }

                for (metrics_k, metric) in families_v.metrics_cache.iter() {
                    let mut metric_labelled_name = String::with_capacity(job_labels.len() + metrics_k.name.len());
                    let _ = metric_labelled_name.write_str(&metrics_k.name);
                    let _ = metric_labelled_name.write_char('{');
                    let _ = metric_labelled_name.write_str(&job_labels);
                    for (name, value) in &metrics_k.labels {
                        let _ = metric_labelled_name.write_fmt(format_args!(",{}=\"{}\"", name, value));
                    }
                    let _ = metric_labelled_name.write_char('}');

                    yield Ok(format!("{metric_labelled_name} {metric}\n"));
                }
            }

            yield Ok("# EOF\n".to_string());
        },
    );

    Response::builder()
        .status(StatusCode::OK)
        .header(
            CONTENT_TYPE,
            "application/openmetrics-text; version=1.0.0; charset=utf-8",
        )
        .body(Body::from_stream(stream_body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn metrics_router(families_cache: FamiliesCache) -> Router {
    Router::new()
        .route("/metrics", get(metrics_handler))
        .route_layer(CompressionLayer::new())
        .with_state(RouteState { families_cache })
}

pub(crate) async fn task(
    metrics_http_addr: std::net::SocketAddr,
    families_cache: FamiliesCache,
) -> Result<(), io::Error> {
    let router = metrics_router(families_cache);
    let listener = tokio::net::TcpListener::bind(metrics_http_addr).await?;

    info!("Metrics HTTP listening on {}", metrics_http_addr);
    axum::serve(listener, router).await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use axum::{
        body::to_bytes,
        http::{
            Request,
            header::{ACCEPT_ENCODING, CONTENT_ENCODING, VARY},
        },
    };
    use flate2::read::GzDecoder;
    use tower::ServiceExt;

    use super::*;
    use crate::metrics_cache::{FamiliesKey, FamiliesValue, MetricsCache, MetricsKey};

    #[tokio::test]
    async fn negotiates_gzip_for_metrics_scrapes() {
        let families_cache = FamiliesCache::new(1);
        let metrics_cache = MetricsCache::new(1);
        metrics_cache.insert(MetricsKey::with_nom_name_and_labels("sample", &[]), 1.0);
        metrics_cache.run_pending_tasks();
        families_cache.insert(
            FamiliesKey::new("test".into(), vec![]),
            FamiliesValue {
                descriptors: "# TYPE sample gauge\n".into(),
                metrics_cache,
            },
        );
        families_cache.run_pending_tasks();
        let router = metrics_router(families_cache);

        for (accept_encoding, gzip) in [
            (Some("gzip"), true),
            (None, false),
            (Some("gzip;q=0"), false),
        ] {
            let mut request = Request::get("/metrics");
            if let Some(value) = accept_encoding {
                request = request.header(ACCEPT_ENCODING, value);
            }
            let response = router
                .clone()
                .oneshot(request.body(Body::empty()).unwrap())
                .await
                .unwrap();

            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                response.headers()[CONTENT_TYPE],
                "application/openmetrics-text; version=1.0.0; charset=utf-8"
            );
            assert_eq!(response.headers()[VARY], "accept-encoding");
            assert_eq!(
                response
                    .headers()
                    .get(CONTENT_ENCODING)
                    .map(|v| v.to_str().unwrap()),
                gzip.then_some("gzip"),
            );

            let body = to_bytes(response.into_body(), 1024).await.unwrap();
            let expected = "# TYPE sample gauge\nsample{job=\"test\"} 1\n# EOF\n";
            if gzip {
                let mut decoded = String::new();
                GzDecoder::new(body.as_ref())
                    .read_to_string(&mut decoded)
                    .unwrap();
                assert_eq!(decoded, expected);
            } else {
                assert_eq!(body.as_ref(), expected.as_bytes());
            }
        }
    }
}
