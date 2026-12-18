//! Optional Herdr pane integration. Reports agent state in the background and
//! does nothing outside a Herdr pane or when disabled in settings.

use std::{
    path::PathBuf,
    process::{Command, Stdio},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const SOURCE: &str = "kmet";
const AGENT: &str = "kmet";
const COMMAND_TIMEOUT: Duration = Duration::from_millis(500);
static LAST_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum State {
    Idle,
    Working,
}

impl State {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Working => "working",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Target {
    bin: PathBuf,
    pane: String,
}

struct Shared {
    mailbox: Mutex<Mailbox>,
    wake: Condvar,
}

#[derive(Default)]
struct Mailbox {
    pending: Option<State>,
    release: bool,
}

pub(crate) struct Herdr {
    shared: Option<Arc<Shared>>,
    worker: Option<JoinHandle<()>>,
}

impl Herdr {
    pub(crate) fn start(enabled: bool) -> Self {
        let Some(target) = target_from(enabled, |key| std::env::var(key).ok()) else {
            return Self {
                shared: None,
                worker: None,
            };
        };
        let shared = Arc::new(Shared {
            mailbox: Mutex::new(Mailbox::default()),
            wake: Condvar::new(),
        });
        let worker_shared = Arc::clone(&shared);
        let worker = thread::Builder::new()
            .name("kmet-herdr".to_string())
            .spawn(move || run_worker(&worker_shared, &target))
            .ok();
        Self {
            shared: Some(shared),
            worker,
        }
    }

    pub(crate) fn report(&self, state: State) {
        let Some(shared) = &self.shared else {
            return;
        };
        {
            let mut mailbox = lock(&shared.mailbox);
            if mailbox.release {
                return;
            }
            mailbox.pending = Some(state);
        }
        shared.wake.notify_one();
    }

    pub(crate) fn release(&mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        if let Some(shared) = self.shared.take() {
            {
                let mut mailbox = lock(&shared.mailbox);
                mailbox.pending = None;
                mailbox.release = true;
            }
            shared.wake.notify_all();
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for Herdr {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn target_from<F>(enabled: bool, env: F) -> Option<Target>
where
    F: Fn(&str) -> Option<String>,
{
    if !enabled || env("HERDR_ENV").as_deref() != Some("1") {
        return None;
    }
    let bin = env("HERDR_BIN_PATH").filter(|value| !value.is_empty())?;
    let pane = env("HERDR_PANE_ID").filter(|value| !value.is_empty())?;
    let _socket = env("HERDR_SOCKET_PATH").filter(|value| !value.is_empty())?;
    Some(Target {
        bin: PathBuf::from(bin),
        pane,
    })
}

fn run_worker(shared: &Arc<Shared>, target: &Target) {
    loop {
        let action = {
            let mut mailbox = lock(&shared.mailbox);
            loop {
                if mailbox.release {
                    break Action::Release;
                }
                if let Some(state) = mailbox.pending.take() {
                    break Action::State(state);
                }
                mailbox = match shared.wake.wait(mailbox) {
                    Ok(guard) => guard,
                    Err(poisoned) => poisoned.into_inner(),
                };
            }
        };
        match action {
            Action::State(state) => send_report(target, state),
            Action::Release => {
                send_release(target);
                return;
            }
        }
    }
}

enum Action {
    State(State),
    Release,
}

fn next_seq() -> u64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
        });
    let mut last = LAST_SEQ.load(Ordering::Relaxed);
    loop {
        let next = now.max(last.saturating_add(1));
        match LAST_SEQ.compare_exchange_weak(last, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return next,
            Err(actual) => last = actual,
        }
    }
}

fn report_command(target: &Target, state: State) -> Command {
    let mut command = Command::new(&target.bin);
    command
        .arg("pane")
        .arg("report-agent")
        .arg(&target.pane)
        .arg("--source")
        .arg(SOURCE)
        .arg("--agent")
        .arg(AGENT)
        .arg("--state")
        .arg(state.as_str())
        .arg("--seq")
        .arg(next_seq().to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

fn release_command(target: &Target) -> Command {
    let mut command = Command::new(&target.bin);
    command
        .arg("pane")
        .arg("release-agent")
        .arg(&target.pane)
        .arg("--source")
        .arg(SOURCE)
        .arg("--agent")
        .arg(AGENT)
        .arg("--seq")
        .arg(next_seq().to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

fn send_report(target: &Target, state: State) {
    run_with_timeout(report_command(target, state));
}

fn send_release(target: &Target) {
    run_with_timeout(release_command(target));
}

fn run_with_timeout(mut command: Command) {
    let Ok(mut child) = command.spawn() else {
        return;
    };
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) if started.elapsed() < COMMAND_TIMEOUT => {
                thread::sleep(Duration::from_millis(10));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_or_outside_herdr_does_nothing() {
        let inside = |key: &str| match key {
            "HERDR_ENV" => Some("1".to_string()),
            "HERDR_BIN_PATH" => Some("/usr/bin/herdr".to_string()),
            "HERDR_PANE_ID" => Some("pane-1".to_string()),
            "HERDR_SOCKET_PATH" => Some("/tmp/herdr.sock".to_string()),
            _ => None,
        };
        assert!(target_from(false, inside).is_none());
        assert!(
            target_from(true, |key| if key == "HERDR_ENV" {
                Some("0".to_string())
            } else {
                None
            })
            .is_none()
        );
    }

    #[test]
    fn inside_herdr_uses_the_pane_and_binary() {
        let env = |key: &str| match key {
            "HERDR_ENV" => Some("1".to_string()),
            "HERDR_BIN_PATH" => Some("/usr/bin/herdr".to_string()),
            "HERDR_PANE_ID" => Some("pane-1".to_string()),
            "HERDR_SOCKET_PATH" => Some("/tmp/herdr.sock".to_string()),
            _ => None,
        };
        let target = target_from(true, env);
        assert_eq!(
            target,
            Some(Target {
                bin: PathBuf::from("/usr/bin/herdr"),
                pane: "pane-1".to_string(),
            })
        );
    }

    #[test]
    fn sequence_numbers_increase() {
        let first = next_seq();
        let second = next_seq();
        assert!(second > first);
    }
}
