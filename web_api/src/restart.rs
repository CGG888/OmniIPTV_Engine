//! In-place engine restart behind `POST /api/admin/restart`.
//!
//! Settings that are only read at startup (bind address, TLS paths, logging
//! rotation limits, …) need a process restart. The settings page saves them and
//! then calls this endpoint, so the operator never has to leave the console to
//! reach the LuCI page or a shell.
//!
//! Strategy, in order:
//!
//! 1. OpenWrt package: `/etc/init.d/omniiptv-engine` (procd) owns the process,
//!    so `… restart` is authoritative — it stops us and starts a fresh one.
//! 2. Everywhere else: the fresh process re-executes the same binary with the
//!    same argv, which keeps systemd/launchd behaviour intact (the unit still
//!    sees one process, just a different pid).
//!
//! The replacing shell is detached (`stdio` null, own wait) and sleeps long
//! enough that the old process has released the listening socket before the new
//! one binds it. The old process then exits on its own.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};

/// procd init script installed by the OpenWrt packages.
pub const INIT_SCRIPT: &str = "/etc/init.d/omniiptv-engine";

/// Seconds the replacing shell waits before acting. Larger than `EXIT_AFTER_MS`
/// so the old process has dropped the listening socket by then.
const REPLACE_DELAY_SECS: u64 = 2;
/// How long the old process keeps serving after scheduling its replacement.
const EXIT_AFTER_MS: u64 = 1500;

static SCHEDULED: AtomicBool = AtomicBool::new(false);

/// Shell command line that performs the restart. Pure (no environment access) so
/// the choice between the init script and re-exec is unit-testable.
pub fn restart_plan(exe: &Path, args: &[String], init_present: bool) -> String {
    if init_present {
        return format!("{INIT_SCRIPT} restart");
    }
    let mut line = shell_quote(&exe.to_string_lossy());
    for arg in args {
        line.push(' ');
        line.push_str(&shell_quote(arg));
    }
    line
}

fn shell_quote(value: &str) -> String {
    let simple = !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-:=+@%,.".contains(c));
    if simple {
        value.to_string()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

/// Spawn the detached replacement. Failure is logged, never fatal: the caller
/// still reports "restarting" so the UI can poll `/api/health`.
pub fn spawn(plan: &str) -> bool {
    let shell = format!("sleep {REPLACE_DELAY_SECS}; exec {plan}");
    match Command::new("/bin/sh")
        .arg("-c")
        .arg(&shell)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(_child) => true,
        Err(e) => {
            tracing::error!("failed to spawn the restart shell: {e}");
            false
        }
    }
}

/// `true` the first time only: a second click while a restart is in flight must
/// not queue another one.
pub fn claim() -> bool {
    !SCHEDULED.swap(true, Ordering::SeqCst)
}

/// Schedule the restart and end this process afterwards. Returns the plan that
/// was used, plus whether the init script path was taken.
pub fn schedule() -> (String, bool, bool) {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("omniiptv-engine"));
    let args: Vec<String> = std::env::args().skip(1).collect();
    let init_present = Path::new(INIT_SCRIPT).exists();
    let plan = restart_plan(&exe, &args, init_present);
    let spawned = spawn(&plan);
    tokio::spawn(async {
        tokio::time::sleep(std::time::Duration::from_millis(EXIT_AFTER_MS)).await;
        tracing::info!("restart requested through the console; handing over to the supervisor");
        std::process::exit(0);
    });
    (plan, init_present, spawned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_script_wins_when_present() {
        let plan = restart_plan(Path::new("/usr/local/bin/omniiptv-engine"), &[], true);
        assert_eq!(plan, "/etc/init.d/omniiptv-engine restart");
    }

    #[test]
    fn reexec_keeps_argv_and_quotes_spaces() {
        let args = vec![
            "--config".to_string(),
            "/etc/omniiptv/config.toml".to_string(),
            "--title".to_string(),
            "IPTV 网关".to_string(),
        ];
        let plan = restart_plan(Path::new("/opt/omni engine/omniiptv-engine"), &args, false);
        assert_eq!(
            plan,
            "'/opt/omni engine/omniiptv-engine' --config /etc/omniiptv/config.toml --title 'IPTV 网关'"
        );
    }

    #[test]
    fn plan_is_shell_parseable() {
        let plan = restart_plan(Path::new("/usr/local/bin/omniiptv-engine"), &[], false);
        assert_eq!(plan, "/usr/local/bin/omniiptv-engine");
        assert!(!plan.contains('\n'));
    }
}
