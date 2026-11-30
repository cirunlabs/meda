//! Wall clock of a VM restored from a snapshot.
//!
//! cloud-hypervisor puts the guest's clocks (KVM clock and TSC) back as
//! they were at the pause, so a restored guest wakes up believing it is
//! still the moment the snapshot was taken, however long ago that was.
//! Its NTP client also wakes up believing it is synchronized and its next
//! poll can be far off, so nothing corrects the clock on its own.
//!
//! Advancing those counters on the host instead moves the guest's
//! *monotonic* time forward without the guest being told; in testing that
//! made restored guests log RCU stalls and sometimes never answer again.
//! So the wall clock is stepped from inside the guest, the way NTP or a
//! guest agent would: `date -s` sets only `CLOCK_REALTIME` (monotonic time
//! is untouched) and marks the kernel clock unsynchronized until NTP next
//! confirms it.

use crate::config::Config;
use crate::error::{Error, Result};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// How long a restored guest gets to accept the clock step.
const STEP_TIMEOUT: Duration = Duration::from_secs(60);

/// Runs in the guest: says it is ready, then sets the clock to the
/// `date -s` argument it reads next. meda sends the time only once the
/// session is up, so SSH connection setup does not make the guest late.
const GUEST_SCRIPT: &str = "sudo -n sh -c 'echo ready; read t; date -u -s \"$t\" >/dev/null'";

/// Step the wall clock of the freshly restored guest reachable at `host`
/// to the host's, over SSH as meda's `cirun` user with meda's key. Retries
/// until the guest's sshd answers; fails after [`STEP_TIMEOUT`].
pub fn step(config: &Config, host: &str) -> Result<()> {
    let key = config.ssh_dir().join("id_ed25519");
    let deadline = Instant::now() + STEP_TIMEOUT;
    loop {
        let mut ssh = Command::new("ssh");
        ssh.arg("-i").arg(&key);
        for opt in [
            "IdentitiesOnly=yes",
            "BatchMode=yes",
            "StrictHostKeyChecking=no",
            "UserKnownHostsFile=/dev/null",
            "LogLevel=ERROR",
            "ConnectTimeout=2",
            "ServerAliveInterval=2",
            "ServerAliveCountMax=2",
        ] {
            ssh.args(["-o", opt]);
        }
        ssh.arg(format!("cirun@{host}")).arg(GUEST_SCRIPT);
        match send_time(ssh) {
            Ok(()) => return Ok(()),
            Err(e) if Instant::now() >= deadline => {
                return Err(Error::Other(format!(
                    "could not set the clock of the guest at {host}: {e}"
                )))
            }
            Err(_) => std::thread::sleep(Duration::from_millis(200)),
        }
    }
}

/// Run `cmd` (a session running [`GUEST_SCRIPT`]); once it prints
/// `ready`, write it the current time.
fn send_time(mut cmd: Command) -> Result<()> {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut line = String::new();
    BufReader::new(child.stdout.take().expect("piped stdout")).read_line(&mut line)?;
    if line.trim() == "ready" {
        let mut stdin = child.stdin.take().expect("piped stdin");
        writeln!(stdin, "{}", date_arg(SystemTime::now()))?;
    }
    let out = child.wait_with_output()?;
    if line.trim() == "ready" && out.status.success() {
        return Ok(());
    }
    Err(Error::CommandFailed(format!(
        "{} {}",
        out.status,
        String::from_utf8_lossy(&out.stderr).trim()
    )))
}

/// `t` as the `@SECONDS.NANOSECONDS` argument `date -s` takes.
fn date_arg(t: SystemTime) -> String {
    let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    format!("@{}.{:09}", d.as_secs(), d.subsec_nanos())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn date_arg_keeps_leading_zeros_of_the_fraction() {
        let t = UNIX_EPOCH + Duration::new(1_700_000_000, 5_000_000);
        assert_eq!(date_arg(t), "@1700000000.005000000");
    }

    // The time is sent after the guest says it is ready, not when the
    // session is started, so a slow session start does not make it stale.
    #[test]
    fn send_time_sends_the_time_once_the_guest_is_ready() {
        let dir = tempfile::tempdir().unwrap();
        let got = dir.path().join("t");
        let mut guest = Command::new("sh");
        guest.arg("-c").arg(format!(
            "sleep 1; echo ready; read t; echo \"$t\" > {}",
            got.display()
        ));

        send_time(guest).unwrap();
        let after = SystemTime::now();

        let sent = std::fs::read_to_string(&got).unwrap();
        let secs: f64 = sent.trim().trim_start_matches('@').parse().unwrap();
        let after = after.duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
        assert!(after - secs < 0.5, "sent {sent:?}, {after} at return");
    }

    #[test]
    fn send_time_fails_when_the_guest_does_not_take_it() {
        let mut refuses = Command::new("sh");
        refuses
            .arg("-c")
            .arg("echo 'sudo: a password is required' >&2; exit 1");
        let err = send_time(refuses).unwrap_err().to_string();
        assert!(err.contains("password is required"), "{err}");

        let mut fails_after_ready = Command::new("sh");
        fails_after_ready
            .arg("-c")
            .arg("echo ready; read t; exit 1");
        assert!(send_time(fails_after_ready).is_err());
    }

    // A VM restored any other way would come up with the snapshot's time.
    #[test]
    fn only_snapshot_restore_restores_and_it_sets_the_clock() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut restorers = Vec::new();
        let mut dirs = vec![src.clone()];
        while let Some(d) = dirs.pop() {
            for entry in std::fs::read_dir(&d).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    dirs.push(path);
                } else if path.extension().is_some_and(|e| e == "rs")
                    && !path.ends_with("guest_clock.rs")
                    && std::fs::read_to_string(&path)
                        .unwrap()
                        .contains("\"--restore\"")
                {
                    restorers.push(path);
                }
            }
        }
        assert_eq!(
            restorers,
            [src.join("snapshot.rs")],
            "only snapshot::restore may start cloud-hypervisor --restore"
        );
        let body = std::fs::read_to_string(src.join("snapshot.rs")).unwrap();
        let restore = &body[body.find("pub async fn restore(").unwrap()..];
        let restore = &restore[..restore.find("\n}\n").unwrap()];
        let spawn = restore.find("\"--restore\"").unwrap();
        let step = restore
            .find("crate::guest_clock::step(")
            .expect("snapshot::restore must set the guest clock");
        assert!(step > spawn, "set the clock after starting the VM");
    }
}
