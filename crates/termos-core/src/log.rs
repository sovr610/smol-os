// SPDX-License-Identifier: GPL-3.0-or-later
//! Logging to a file. The desktop owns the terminal, so nothing may be
//! written to stdout or stderr while it runs (DECISIONS.md D-017).

use std::path::Path;

use tracing::Metadata;
use tracing_subscriber::filter::filter_fn;
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;
use tracing_subscriber::{EnvFilter, Layer as _};

/// Sends `tracing` output to `<dir>/<name>.log.<date>` (daily rotation,
/// three files kept): `server` for the daemon, `termos` for clients. The level comes from `TERMOS_LOG` (default `info`), using
/// `tracing` filter syntax, e.g. `TERMOS_LOG=termos_shell=debug`.
pub fn init_file_logging(
    dir: &Path,
    name: &str,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    std::fs::create_dir_all(dir)?;
    let appender = tracing_appender::rolling::Builder::new()
        .rotation(tracing_appender::rolling::Rotation::DAILY)
        .filename_prefix(format!("{name}.log"))
        .max_log_files(3)
        .build(dir)?;
    let filter = EnvFilter::try_from_env("TERMOS_LOG").unwrap_or_else(|_| EnvFilter::new("info"));
    let lines = tracing_subscriber::fmt::layer()
        .with_writer(appender)
        .with_ansi(false)
        .with_filter(filter_fn(may_be_logged));
    tracing_subscriber::registry()
        .with(filter)
        .with(lines)
        .try_init()?;
    Ok(())
}

/// Whether something may be written down, whatever `TERMOS_LOG` asks for.
///
/// The MCP library's lines are left out (D-161). At the lower levels they have
/// the codes and tokens of a sign-in in them, and in its errors is what a
/// server answered, which can be the token it was sent. What went wrong is in
/// TermOS's own words where it matters. So are those of the library for live
/// connections, which writes down every message: links, keys, pastes (D-184). A directive in `TERMOS_LOG` would be
/// more specific than any that forbids it there.
pub fn may_be_logged(about: &Metadata<'_>) -> bool {
    let of = |name: &str| {
        let rest = about.target().strip_prefix(name);
        rest.is_some_and(|r| r.is_empty() || r.starts_with("::"))
    };
    let secret = ["rmcp", "oauth2", "tungstenite", "tokio_tungstenite"];
    !secret.into_iter().any(of)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// In a process of its own: the log is the whole program's.
    #[test]
    fn nothing_of_rmcp_is_logged() {
        const INSIDE: &str = "TERMOS_TEST_LOG_DIR";
        if let Some(dir) = std::env::var_os(INSIDE) {
            init_file_logging(Path::new(&dir), "test").expect("a log");
            tracing::debug!(target: "rmcp::transport::auth", "canary code");
            tracing::trace!(target: "oauth2", "canary token");
            tracing::trace!(target: "tungstenite::protocol", "canary paste");
            tracing::error!(target: "rmcp::transport::worker", "canary answer");
            tracing::debug!(target: "termos_core", "TermOS speaks");
            tracing::debug!(target: "rmcpish", "another speaks");
            return;
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let me = std::env::current_exe().expect("this program");
        let name = "log::tests::nothing_of_rmcp_is_logged";
        let ran = std::process::Command::new(me)
            .args(["--exact", name])
            .env(INSIDE, dir.path())
            .env(
                "TERMOS_LOG",
                "trace,rmcp=trace,rmcp::transport::auth=debug,oauth2=trace",
            )
            .output()
            .expect("runs");
        assert!(ran.status.success(), "{ran:?}");
        let files = std::fs::read_dir(dir.path()).expect("the folder");
        let log: String = files
            .map(|f| std::fs::read_to_string(f.expect("a file").path()).expect("text"))
            .collect();
        for there in ["TermOS speaks", "another speaks"] {
            assert!(log.contains(there), "{there} in {log}");
        }
        assert!(!log.contains("canary"), "{log}");
    }
}
