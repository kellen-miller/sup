use super::{BrokerState, JobAuthorization};
use crate::runner::Cancellation;
use std::io::{self};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self};
use std::time::{Duration, Instant};

// One process owner reaps preflight, probe and keepalive children, including stopped groups.
pub(super) fn sudo_status(
    arguments: &[&str],
    authorization: Option<&JobAuthorization>,
    state: &Mutex<BrokerState>,
    stopped: &AtomicBool,
    cancellation: &Cancellation,
    timeout: Duration,
) -> bool {
    // Do not start a refresh after the last privileged registration has ended.
    let active = state.lock().unwrap_or_else(|e| e.into_inner());
    if stopped.load(Ordering::SeqCst)
        || cancellation.is_cancelled()
        || !active.jobs.values().any(|job| job.cancelled.is_none())
        || authorization.is_some_and(|authorization| {
            authorization
                .token
                .as_ref()
                .and_then(|token| active.jobs.get(token))
                .is_none_or(|job| job.cancelled.is_some())
        })
    {
        return false;
    }

    let mut command = Command::new("sudo");
    command
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env_remove("SUDO_ASKPASS")
        .process_group(0);
    if let Some(authorization) = authorization {
        authorization.configure(&mut command);
    }
    let Ok(child) = command.spawn() else {
        return false;
    };
    drop(active);
    drop(command);
    let pid = child.id() as i32;
    drop(child);
    cancellation.register(pid);
    let success = monitor_sudo(pid, authorization, state, stopped, cancellation, timeout);
    cancellation.unregister(pid);
    success
}

fn monitor_sudo(
    pid: i32,
    authorization: Option<&JobAuthorization>,
    state: &Mutex<BrokerState>,
    stopped: &AtomicBool,
    cancellation: &Cancellation,
    timeout: Duration,
) -> bool {
    let deadline = Instant::now() + timeout;
    let mut terminate_at = None;
    let mut success = false;
    let mut reaped = false;
    loop {
        let no_jobs = state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .jobs
            .is_empty();
        let cancelled = cancellation.is_cancelled()
            || stopped.load(Ordering::SeqCst)
            || no_jobs
            || authorization.is_some_and(|authorization| authorization.failure().is_some());
        if (cancelled || Instant::now() >= deadline) && terminate_at.is_none() {
            // SAFETY: `pid` is the process-group id assigned by `CommandExt::process_group(0)`.
            unsafe {
                libc::kill(-pid, libc::SIGCONT);
                libc::kill(-pid, libc::SIGTERM);
            }
            terminate_at = Some(Instant::now() + Duration::from_millis(100));
        }

        let mut status = 0;
        let waited = if reaped {
            0
        } else {
            // SAFETY: This function owns and reaps the child identified by `pid`.
            unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG | libc::WUNTRACED) }
        };
        if waited == pid {
            if libc::WIFEXITED(status) || libc::WIFSIGNALED(status) {
                reaped = true;
                success = terminate_at.is_none()
                    && libc::WIFEXITED(status)
                    && libc::WEXITSTATUS(status) == 0;
            } else if libc::WIFSTOPPED(status) {
                // SAFETY: Resume the stopped child group identified by the owned `pid`.
                unsafe {
                    libc::kill(-pid, libc::SIGCONT);
                    libc::kill(-pid, libc::SIGTERM);
                }
                terminate_at = Some(Instant::now() + Duration::from_millis(100));
            }
        } else if waited == -1 && io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD) {
            reaped = true;
        }

        if terminate_at.is_some_and(|at| Instant::now() >= at) {
            // SAFETY: `pid` remains the process-group id until the child is reaped.
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
            terminate_at = None;
            if reaped {
                break;
            }
        }

        if reaped && terminate_at.is_none() {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }

    success
}
