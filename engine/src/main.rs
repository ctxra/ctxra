use ctxra_engine::cli::{run_cli, CliIo};

#[tokio::main]
async fn main() {
    // Opt-in diagnostics (`RUST_LOG=ctxra_engine=debug ctxra proxy`); silent by default.
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .try_init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    let io = CliIo::from_env();
    let code = run_cli(&args, &io).await;
    std::process::exit(code);
}
