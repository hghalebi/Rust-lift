use axum::{routing::get, Router, extract::State};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

struct AppState {
    count: Mutex<i32>,
}

#[tokio::main]
async fn main() {
    let state = Arc::new(AppState { count: Mutex::new(0) });
    let app = Router::new()
        .route("/count", get(|State(state): State<Arc<AppState>>| async move {
            let mut count = state.count.lock().unwrap();
            *count += 1;
            format!("Count: {}", *count)
        }))
        .route("/health", get(|| async { "OK" }))
        .with_state(state);
        
    let port = std::env::var("PORT").unwrap_or_else(|_| "8080".to_string());
    let addr: SocketAddr = format!("0.0.0.0:{}", port).parse().unwrap();
    println!("Listening on {}", addr);
    let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
    axum::serve(listener, app).await.unwrap();
}
