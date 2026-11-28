use eqoxide_headless::{
    process::{Exit, Process, Status},
    profile::Profile,
    runtime,
};
use futures_util::FutureExt;
use std::panic::AssertUnwindSafe;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() {
    let process = Process::default();
    let exit = AssertUnwindSafe(async {
        if let Err(error) = process.start_watchdog() {
            eprintln!("cannot start headless watchdog: {error}");
            return Exit::new(Status::InternalError, None);
        }
        tracing_subscriber::fmt()
            .with_env_filter(EnvFilter::builder().with_default_directive(tracing::Level::INFO.into()).from_env_lossy())
            .with_writer(std::io::stderr)
            .init();
        launch(&process).await
    })
    .catch_unwind()
    .await
    .unwrap_or_else(|_| Exit::new(Status::InternalError, None));
    process.finish(exit);
}

async fn launch(process: &Process) -> Exit {
    let args: Vec<_> = std::env::args_os().collect();
    if args.len() != 3 || args[1] != "--profile" {
        eprintln!("Usage: eqoxide-headless --profile /absolute/private-profile.json");
        return Exit::new(Status::UsageError, None);
    }
    match Profile::load(std::path::Path::new(&args[2])) {
        Ok(profile) => runtime::run(profile, process).await,
        Err(error) => {
            tracing::error!("{error}");
            Exit::new(Status::ProfileError, None)
        }
    }
}
