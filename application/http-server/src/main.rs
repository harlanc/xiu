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
    let addr = SocketAddr::from(([127, 0, 0, 1], 3001));
    tracing::info!("http server listen on: {}", 3001);
    let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
    serve(listener).await;
}

async fn serve(listener: tokio::net::TcpListener) {
    let app = Router::new()
        .route("/", get(root))
        .route("/on_publish", post(on_publish))
        .route("/on_unpublish", post(on_unpublish))
        .route("/on_play", post(on_play))
        .route("/on_stop", post(on_stop));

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

#[cfg(test)]
mod tests {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        time::{timeout, Duration},
    };

    #[tokio::test]
    async fn webhook_server_accepts_event_posts_and_rejects_wrong_methods() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(super::serve(listener));
        let exercise = async {
            for (method, path, status) in [
                ("GET", "/", 200),
                ("POST", "/on_publish", 200),
                ("POST", "/on_unpublish", 200),
                ("POST", "/on_play", 200),
                ("POST", "/on_stop", 200),
                ("GET", "/on_stop", 405),
                ("POST", "/unknown", 404),
            ] {
                let mut socket = TcpStream::connect(addr).await.unwrap();
                let body = if method == "POST" {
                    r#"{"stream":"cam"}"#
                } else {
                    ""
                };
                let request = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",body.len());
                socket.write_all(request.as_bytes()).await.unwrap();
                let mut response = String::new();
                socket.read_to_string(&mut response).await.unwrap();
                assert!(
                    response.starts_with(&format!("HTTP/1.1 {status} ")),
                    "{response}"
                );
                if path == "/" {
                    assert!(response.ends_with("Hello, World!"));
                }
            }
        };
        timeout(Duration::from_secs(5), exercise).await.unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
    }
}
