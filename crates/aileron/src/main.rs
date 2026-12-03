mod app;
mod pages;

const APP_ID: &str = "io.github.razzeee.aileron";

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::from_default_env()
                .add_directive("aileron=info".parse().unwrap()),
        )
        .init();

    app::run();
}
