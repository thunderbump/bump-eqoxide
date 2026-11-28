use eqoxide_headless::{
    process::{Exit, Process, Status},
    profile::Profile,
    runtime,
};
use std::panic::{self, AssertUnwindSafe};
use tracing_subscriber::EnvFilter;

fn main() {
    let process = Process::default();
    // Keep the host runtime alive until process exit, including on the panic path.
    let mut runtime = None;
    let exit = panic::catch_unwind(AssertUnwindSafe(|| {
        if let Err(error) = process.start_watchdog() {
            eprintln!("cannot start headless watchdog: {error}");
            return Exit::new(Status::InternalError, None);
        }
        tracing_subscriber::fmt()
            .with_env_filter(EnvFilter::builder().with_default_directive(tracing::Level::INFO.into()).from_env_lossy())
            .with_writer(std::io::stderr)
            .init();
        match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
            Ok(host_runtime) => runtime.insert(host_runtime).block_on(launch(&process)),
            Err(error) => {
                tracing::error!("cannot start headless runtime: {error}");
                Exit::new(Status::InternalError, None)
            }
        }
    }))
    .unwrap_or_else(|_| Exit::new(Status::InternalError, None));
    process.finish(exit);
}

async fn launch(process: &Process) -> Exit {
    #[cfg(test)]
    if std::env::var_os("EQOXIDE_TEST_LAUNCH_PANIC").is_some() {
        panic!("test launch panic");
    }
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


#[cfg(test)]
mod tests {
    #[test]
    fn launch_panic_exits_through_the_shared_guard() {
        const CHILD: &str = "EQOXIDE_TEST_LAUNCH_PANIC";
        if std::env::var_os(CHILD).is_some() {
            super::main();
            unreachable!("the entry point must exit");
        }

        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "tests::launch_panic_exits_through_the_shared_guard", "--nocapture", "--quiet"])
            .env(CHILD, "1")
            .output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let stdout = std::str::from_utf8(&output.stdout).unwrap();
        let mut lines = stdout.lines().filter_map(|line| line.strip_prefix("EQOXIDE_EXIT "));
        let record: serde_json::Value = serde_json::from_str(lines.next().expect("EXIT record")).unwrap();
        assert_eq!(record["status"], "internal_error");
        assert!(lines.next().is_none());
    }
}
