//! Wait until a freshly booted guest has finished booting and its disks
//! are idle, so a snapshot taken right after does not catch a disk
//! request in flight (see [`crate::disk_queues`]).

use crate::config::Config;
use crate::error::{Error, Result};
use std::io::{Read, Seek, SeekFrom};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Runs in the guest: waits for boot to finish, flushes dirty data to
/// disk, then waits until no disk has a request in flight. Prints the
/// boot outcome (`running`, or `degraded` when some unit failed: boot is
/// over either way).
const GUEST_SCRIPT: &str = "sudo -n sh -c '\
state=$(systemctl is-system-running --wait); sync; \
while grep -qv \"^ *0 *0$\" /sys/block/vd*/inflight; do sleep 0.05; done; \
echo \"$state\"'";

/// How long a template guest gets to finish booting with idle disks.
const IDLE_TIMEOUT: Duration = Duration::from_secs(120);

/// Wait, over SSH, until the guest at `host` has finished booting, has
/// written its dirty data to disk and has no disk request in flight.
/// Fails after [`IDLE_TIMEOUT`].
pub fn wait_idle(config: &Config, host: &str) -> Result<()> {
    retry_until_idle(
        || crate::ssh::guest_command(config, host, GUEST_SCRIPT),
        IDLE_TIMEOUT,
    )
    .map_err(|e| Error::Other(format!("guest at {host}: {e}")))
}

/// Run `attempt()` until one exits 0 printing `running` or `degraded`,
/// retrying every 200 ms. Kills an attempt still running at `timeout` and
/// fails then, with the last attempt's output.
fn retry_until_idle(attempt: impl Fn() -> Command, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        // Output goes to files, not pipes: a killed attempt's children
        // could hold a pipe open and block the read.
        let mut out = tempfile::tempfile()?;
        let mut child = attempt()
            .stdin(Stdio::null())
            .stdout(out.try_clone()?)
            .stderr(out.try_clone()?)
            .spawn()?;
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break Some(status);
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        let mut text = String::new();
        out.seek(SeekFrom::Start(0))?;
        out.read_to_string(&mut text)?;
        let text = text.trim();
        let over = matches!(text.lines().last(), Some("running" | "degraded"));
        if status.is_some_and(|s| s.success()) && over {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(Error::Other(format!(
                "guest did not finish booting with idle disks within {}s; last check said: {text}",
                timeout.as_secs()
            )));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str) -> Command {
        let mut c = Command::new("sh");
        c.arg("-c").arg(script);
        c
    }

    #[test]
    fn retries_until_the_guest_reports_boot_over_and_idle_disks() {
        let dir = tempfile::tempdir().unwrap();
        let tries = dir.path().join("tries");
        // Fails twice (sshd up before the user exists), then boot is over.
        let script = format!(
            "echo x >> {t}; [ $(wc -l < {t}) -ge 3 ] && echo degraded",
            t = tries.display()
        );
        retry_until_idle(|| sh(&script), Duration::from_secs(10)).unwrap();
        assert_eq!(std::fs::read_to_string(&tries).unwrap().lines().count(), 3);
    }

    #[test]
    fn gives_up_at_the_deadline_on_a_guest_that_never_settles() {
        let t0 = Instant::now();
        let err = retry_until_idle(|| sh("echo starting; sleep 30"), Duration::from_millis(500))
            .unwrap_err()
            .to_string();
        assert!(t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());
        assert!(err.contains("starting"), "{err}");
    }
}
