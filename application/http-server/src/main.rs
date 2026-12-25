use axum::{
    routing::{get, post},
    Router,
};

use std::net::SocketAddr;

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    let app = Router::new()
        .route("/", get(root))
        .route("/on_publish", post(on_publish))
        .route("/on_unpublish", post(on_unpublish))
        .route("/on_play", post(on_play))
        .route("/on_stop", post(on_stop));

    let addr = SocketAddr::from(([127, 0, 0, 1], 3001));
    tracing::info!("http server listen on: {}", 3001);
    let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
    axum::serve(listener, app).await.unwrap();
}

// basic handler that responds with a static string
async fn root() -> &'static str {
    "Hello, World!"
}

async fn on_publish(body: String) {
    tracing::info!("on_publish body: {}", body);
}

async fn on_unpublish(body: String) {
    tracing::info!("on_unpublish body: {}", body);
}

async fn on_play(body: String) {
    tracing::info!("on_play body: {}", body);
}

async fn on_stop(body: String) {
    tracing::info!("on_stop body: {}", body);
}
