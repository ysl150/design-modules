use design_modules::{AppState, Config, router};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "design_modules=info,tower_http=info".into()))
        .init();

    let config = match Config::from_env() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("design-modules: {e}");
            std::process::exit(2);
        }
    };
    let addr = format!("0.0.0.0:{}", std::env::var("PORT").unwrap_or_else(|_| "8080".into()));
    tracing::info!(%addr, base = %config.base_url, routes = ?config.routes, "forwarding to Xano");

    let listener = tokio::net::TcpListener::bind(&addr).await.expect("bind");
    axum::serve(listener, router(AppState::new(config)))
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
        .expect("server");
}
