use axum::{routing::get, Json, Router};
use serde::Serialize;
use std::net::SocketAddr;

#[derive(Serialize)]
struct Message {
    status: String,
    value: i32,
}

#[tokio::main]
async fn main() {
    let app = Router::new()
        .route("/json", get(|| async {
            Json(Message {
                status: "ok".to_string(),
                value: 42,
            })
        }))
        .route("/health", get(|| async { "OK" }));
    let port = std::env::var("PORT").unwrap_or_else(|_| "8080".to_string());
    let addr: SocketAddr = format!("0.0.0.0:{}", port).parse().unwrap();
    println!("Listening on {}", addr);
    let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
    axum::serve(listener, app).await.unwrap();
}
