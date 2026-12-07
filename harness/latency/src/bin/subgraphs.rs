use std::env::var;
use std::sync::OnceLock;
use std::time::Duration;

use apollo_router_latency_harness::subgraphs::{accounts, inventory, products, reviews};
use async_graphql_axum::GraphQL;
use axum::extract::Request;
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::{get, post_service};
use axum::Router;
use tokio::net::TcpListener;

static BASE_DELAY_MS: OnceLock<u64> = OnceLock::new();

async fn delay_middleware(req: Request, next: Next) -> Response {
    let base_delay_ms = *BASE_DELAY_MS.get().unwrap_or(&0);
    if base_delay_ms != 0 && req.method() == axum::http::Method::POST {
        tokio::time::sleep(Duration::from_millis(base_delay_ms)).await;
    }

    next.run(req).await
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

    let app = Router::new()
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
        .route("/health", get(|| async { "OK" }))
        .route_layer(middleware::from_fn(delay_middleware));

    let addr = format!("{}:{}", host, port);
    println!(
        "Starting mock subgraphs server on http://{} (delay={}ms)",
        addr, base_delay_ms
    );

    axum::serve(TcpListener::bind(&addr).await.unwrap(), app)
        .await
        .unwrap();
}
