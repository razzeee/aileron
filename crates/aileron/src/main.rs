mod app;
mod pages;

use aileronctl::MANAGER_APP_ID as APP_ID;

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::from_default_env()
                .add_directive("aileron=info".parse().unwrap()),
        )
        .init();

    app::run();
}
