use eqoxide_headless::{
    process::{Exit, Status},
    profile::Profile,
    runtime,
};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::builder().with_default_directive(tracing::Level::INFO.into()).from_env_lossy())
        .with_writer(std::io::stderr)
        .init();
    let exit = launch().await;
    exit.print();
    std::process::exit(exit.status.code());
}

async fn launch() -> Exit {
    let args: Vec<_> = std::env::args_os().collect();
    if args.len() != 3 || args[1] != "--profile" {
        eprintln!("Usage: eqoxide-headless --profile /absolute/private-profile.json");
        return Exit::new(Status::UsageError, None);
    }
    match Profile::load(std::path::Path::new(&args[2])) {
        Ok(profile) => runtime::run(profile).await,
        Err(error) => {
            tracing::error!("{error}");
            Exit::new(Status::ProfileError, None)
        }
    }
}
