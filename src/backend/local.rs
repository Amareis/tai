use async_trait::async_trait;
use std::path::PathBuf;
use tracing::{debug, warn};

use super::{Backend, CmdOutput};

pub struct LocalBackend {
    cwd: PathBuf,
}

impl Default for LocalBackend {
    fn default() -> Self {
        Self {
            cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        }
    }
}

impl LocalBackend {
    #[must_use]
    pub fn new(cwd: PathBuf) -> Self {
        Self { cwd }
    }
}

#[async_trait]
impl Backend for LocalBackend {
    async fn run(&self, title: &str, command: &str) -> CmdOutput {
        debug!("run: executing '{title}': {command}");
        let full_script = format!("set -e -o pipefail;\n{{\n{command}\n}} 2>&1\n");
        let cwd = self.cwd.clone();
        let timeout_secs: u64 = std::env::var("TAI_CMD_TIMEOUT_SEC")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(240);

        // kill_on_drop гарантирует убийство процесса при срабатывании tokio::time::timeout.
        let child = tokio::process::Command::new("bash")
            .arg("-c")
            .arg(&full_script)
            .current_dir(&cwd)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn();

        let child = match child {
            Ok(c) => c,
            Err(e) => {
                return CmdOutput {
                    exit_code: 1,
                    stdout: format!("EXECUTION ERROR: {e}"),
                };
            }
        };

        let out_res = tokio::time::timeout(
            std::time::Duration::from_secs(timeout_secs),
            child.wait_with_output(),
        )
        .await;

        match out_res {
            Ok(Ok(output)) => {
                let exit_code = output.status.code().unwrap_or(1);
                let stdout = String::from_utf8_lossy(&output.stdout).to_string();
                let out = CmdOutput { exit_code, stdout };
                debug!("run: '{title}' done, exit={}", out.exit_code);
                out
            }
            Ok(Err(e)) => CmdOutput {
                exit_code: 1,
                stdout: format!("EXECUTION ERROR: {e}"),
            },
            Err(_) => {
                warn!("run: '{title}' timed out after {timeout_secs}s");
                CmdOutput {
                    exit_code: 124,
                    stdout: format!(
                        "COMMAND TIMED OUT after {timeout_secs}s and was killed. Split work into smaller commands or run checks with explicit non-interactive flags and internal timeouts."
                    ),
                }
            }
        }
    }
}
