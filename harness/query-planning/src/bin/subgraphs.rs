use std::collections::HashMap;
use std::env::var;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use async_graphql_axum::GraphQL;
use axum::extract::{Query, Request};
use axum::http::header;
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::{get, post, post_service};
use axum::Router;
use query_planning_harness::subgraphs::{accounts, ecommerce, inventory, products, reviews};
use tokio::net::TcpListener;

struct Fetch {
    path: String,
    start: u128,
    end: u128,
}

static BASE_DELAY_MS: OnceLock<u64> = OnceLock::new();
static TRACING: AtomicBool = AtomicBool::new(false);
static TRACE_DELAY_MS: AtomicU64 = AtomicU64::new(0);
static TRACE: Mutex<Option<(Instant, Vec<Fetch>)>> = Mutex::new(None);

async fn trace_start(Query(params): Query<HashMap<String, String>>) -> &'static str {
    let delay_ms = params
        .get("delay_ms")
        .and_then(|d| d.parse().ok())
        .unwrap_or(0);
    *TRACE.lock().unwrap() = Some((Instant::now(), Vec::new()));
    TRACE_DELAY_MS.store(delay_ms, Ordering::SeqCst);
    TRACING.store(true, Ordering::SeqCst);
    "OK"
}

async fn trace_stop() -> ([(header::HeaderName, &'static str); 1], String) {
    TRACING.store(false, Ordering::SeqCst);
    TRACE_DELAY_MS.store(0, Ordering::SeqCst);
    let fetches = TRACE
        .lock()
        .unwrap()
        .take()
        .map(|(_, fetches)| fetches)
        .unwrap_or_default();
    let items: Vec<String> = fetches
        .iter()
        .map(|f| {
            format!(
                r#"{{"subgraph":"{}","start":{},"end":{}}}"#,
                f.path.trim_start_matches('/'),
                f.start,
                f.end
            )
        })
        .collect();
    (
        [(header::CONTENT_TYPE, "application/json")],
        format!("[{}]", items.join(",")),
    )
}

async fn delay_middleware(req: Request, next: Next) -> Response {
    let base_delay_ms = *BASE_DELAY_MS.get().unwrap_or(&0);
    if base_delay_ms != 0 && req.method() == axum::http::Method::POST {
        tokio::time::sleep(Duration::from_millis(base_delay_ms)).await;
    }

    if !TRACING.load(Ordering::Relaxed) || req.method() != axum::http::Method::POST {
        return next.run(req).await;
    }

    let received = Instant::now();
    let path = req.uri().path().to_string();
    let trace_delay_ms = TRACE_DELAY_MS.load(Ordering::Relaxed);
    if trace_delay_ms != 0 {
        tokio::time::sleep(Duration::from_millis(trace_delay_ms)).await;
    }
    let response = next.run(req).await;
    let finished = Instant::now();

    if let Some((started, fetches)) = TRACE.lock().unwrap().as_mut() {
        fetches.push(Fetch {
            path,
            start: received.saturating_duration_since(*started).as_micros(),
            end: finished.saturating_duration_since(*started).as_micros(),
        });
    }
    response
}

#[tokio::main]
async fn main() {
    let host = var("HOST").unwrap_or_else(|_| "127.0.0.1".to_owned());
    let port = var("PORT").unwrap_or_else(|_| "4200".to_owned());
    let base_delay_ms = var("SUBGRAPH_DELAY_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    let _ = BASE_DELAY_MS.set(base_delay_ms);

    let mut app = Router::new()
        .route(
            "/accounts",
            post_service(GraphQL::new(accounts::get_subgraph())),
        )
        .route(
            "/inventory",
            post_service(GraphQL::new(inventory::get_subgraph())),
        )
        .route(
            "/products",
            post_service(GraphQL::new(products::get_subgraph())),
        )
        .route(
            "/reviews",
            post_service(GraphQL::new(reviews::get_subgraph())),
        )
        .route("/health", get(|| async { "OK" }));

    let ecommerce = ecommerce::get_subgraphs();
    println!("Serving {} subgraphs under /ecommerce", ecommerce.len());
    for (name, schema) in ecommerce {
        app = app.route(
            &format!("/ecommerce/{}", name),
            post_service(GraphQL::new(schema)),
        );
    }

    let app = app
        .route_layer(middleware::from_fn(delay_middleware))
        .route("/_trace/start", post(trace_start))
        .route("/_trace/stop", post(trace_stop));

    let addr = format!("{}:{}", host, port);
    println!(
        "Starting mock subgraphs server on http://{} (delay={}ms)",
        addr, base_delay_ms
    );

    axum::serve(TcpListener::bind(&addr).await.unwrap(), app)
        .await
        .unwrap();
}
