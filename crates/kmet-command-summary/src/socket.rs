//! Unix socket paths, locks, and daemon process helpers.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::error::SummaryError;

/// Default socket path: `$XDG_RUNTIME_DIR/kmet/command-summary.sock`.
///
/// Without `XDG_RUNTIME_DIR`, use `$HOME/.run/kmet/command-summary.sock`, and
/// then the shared temp directory. The path never contains a process id, so
/// all Kmet processes of one user can share one daemon.
#[must_use]
pub fn default_socket_path() -> PathBuf {
    default_socket_path_from(
        std::env::var_os("XDG_RUNTIME_DIR").as_deref(),
        std::env::var_os("HOME").as_deref(),
        std::env::temp_dir(),
    )
}

fn default_socket_path_from(
    runtime: Option<&std::ffi::OsStr>,
    home: Option<&std::ffi::OsStr>,
    temp: PathBuf,
) -> PathBuf {
    let runtime = runtime.filter(|value| !value.is_empty());
    let home = home.filter(|value| !value.is_empty());
    let base = if let Some(runtime) = runtime {
        PathBuf::from(runtime)
    } else if let Some(home) = home {
        PathBuf::from(home).join(".run")
    } else {
        temp
    };
    base.join("kmet").join("command-summary.sock")
}

/// Candidate socket paths for one daemon identity: the shared path first, then
/// an identity-suffixed path when another daemon owns the shared path.
#[must_use]
pub fn candidate_socket_paths(base: &Path, identity_hash: &str) -> Vec<PathBuf> {
    let stem = base
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("command-summary");
    let suffix = identity_hash.chars().take(12).collect::<String>();
    let alternate = base.with_file_name(format!("{stem}-{suffix}.sock"));
    if alternate == base {
        vec![base.to_path_buf()]
    } else {
        vec![base.to_path_buf(), alternate]
    }
}

/// Check whether a live process listens on a socket.
#[must_use]
pub fn socket_is_live(path: &Path) -> bool {
    UnixStream::connect(path).is_ok()
}

/// Create a private directory with mode `0700`.
///
/// An existing directory keeps its permissions. Never tighten a shared
/// directory such as `/tmp` or `$XDG_RUNTIME_DIR`.
pub fn ensure_private_dir(path: &Path) -> Result<(), SummaryError> {
    if path.is_dir() {
        return Ok(());
    }
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true).mode(0o700);
    builder.create(path)?;
    Ok(())
}

/// Restrict a socket file to the current user.
pub fn restrict_socket(path: &Path) -> Result<(), SummaryError> {
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(())
}

/// Exclusive lifecycle lock held by a running daemon.
#[derive(Debug)]
pub struct DaemonLock {
    path: PathBuf,
    owned: bool,
}

impl DaemonLock {
    /// Acquire the lock. Fails when a live process owns it; stale locks are removed.
    pub fn acquire(socket_path: &Path) -> Result<Self, SummaryError> {
        let path = lock_path(socket_path);
        acquire_lock_file(&path, &format!("another daemon holds {}", path.display()))?;
        Ok(Self { path, owned: true })
    }

    /// Release the lock immediately.
    pub fn release(mut self) {
        self.remove();
    }

    fn remove(&mut self) {
        if self.owned {
            let _ = fs::remove_file(&self.path);
            self.owned = false;
        }
    }
}

impl Drop for DaemonLock {
    fn drop(&mut self) {
        self.remove();
    }
}

/// Startup critical-section lock used when a client launches the daemon.
#[derive(Debug)]
pub struct StartupLock {
    path: PathBuf,
}

impl StartupLock {
    /// Acquire the startup lock, removing a stale one.
    pub fn acquire(socket_path: &Path) -> Result<Self, SummaryError> {
        let path = socket_path.with_extension("start.lock");
        acquire_lock_file(&path, "daemon startup in progress")?;
        Ok(Self { path })
    }
}

impl Drop for StartupLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn acquire_lock_file(path: &Path, busy_message: &str) -> Result<(), SummaryError> {
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent)?;
    }
    for _ in 0..4 {
        if try_create_lock_file(path)? {
            return Ok(());
        }
        if lock_owner_alive(path) {
            return Err(SummaryError::Handshake(busy_message.to_owned()));
        }
        let _ = fs::remove_file(path);
    }
    Err(SummaryError::Handshake(format!(
        "could not acquire {}",
        path.display()
    )))
}

fn try_create_lock_file(path: &Path) -> Result<bool, SummaryError> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let parent = path
        .parent()
        .ok_or_else(|| SummaryError::Handshake("lock path has no parent".to_owned()))?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("lock");
    let count = COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp = parent.join(format!(".{name}.{}.{count}.tmp", std::process::id()));
    let created = (|| -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)?;
        writeln!(file, "{}", std::process::id())?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(error) = created {
        let _ = fs::remove_file(&temp);
        return Err(error.into());
    }
    let linked = match fs::hard_link(&temp, path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(error.into()),
    };
    let _ = fs::remove_file(&temp);
    linked
}

fn lock_path(socket_path: &Path) -> PathBuf {
    socket_path.with_extension("lock")
}

fn lock_owner_alive(path: &Path) -> bool {
    let Ok(contents) = fs::read_to_string(path) else {
        return false;
    };
    let Ok(pid) = contents.trim().parse::<u32>() else {
        return false;
    };
    Path::new("/proc").join(pid.to_string()).exists()
}

/// Remove a stale socket file. Only call while holding the daemon lock.
pub fn remove_stale_socket(path: &Path) -> Result<(), SummaryError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Command used to start the shared summary daemon.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DaemonCommand {
    /// Executable to launch.
    pub program: PathBuf,
    /// Leading arguments passed before daemon options.
    pub args: Vec<std::ffi::OsString>,
}

/// Resolve the command that starts the shared summary daemon.
///
/// `configured` is the optional `[command_summary].daemon_command` override.
/// `KMET_COMMAND_SUMMARYD` takes precedence when set. By default this
/// re-executes the current Kmet executable as `kmet summaryd`.
pub fn daemon_command(configured: Option<&[String]>) -> Result<DaemonCommand, SummaryError> {
    let override_path = std::env::var_os("KMET_COMMAND_SUMMARYD");
    let current_exe = std::env::current_exe().ok();
    daemon_command_from(override_path.as_deref(), configured, current_exe)
}

fn daemon_command_from(
    override_path: Option<&std::ffi::OsStr>,
    configured: Option<&[String]>,
    current_exe: Option<PathBuf>,
) -> Result<DaemonCommand, SummaryError> {
    if let Some(path) = override_path.filter(|path| !path.is_empty()) {
        return Ok(DaemonCommand {
            program: PathBuf::from(path),
            args: Vec::new(),
        });
    }
    if let Some(command) = configured {
        let Some(program) = command.first().filter(|program| !program.trim().is_empty()) else {
            return Err(SummaryError::Unavailable(
                "daemon_command must not be empty".to_owned(),
            ));
        };
        return Ok(DaemonCommand {
            program: PathBuf::from(program),
            args: command
                .iter()
                .skip(1)
                .map(std::ffi::OsString::from)
                .collect(),
        });
    }
    let program = current_exe.ok_or_else(|| {
        SummaryError::Unavailable(
            "cannot resolve the kmet executable for `kmet summaryd`".to_owned(),
        )
    })?;
    Ok(DaemonCommand {
        program,
        args: vec![std::ffi::OsString::from("summaryd")],
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn default_socket_path_is_shared_without_process_id() {
        let runtime = PathBuf::from("/run/user/1000/kmet/command-summary.sock");
        assert_eq!(
            default_socket_path_from(Some("/run/user/1000".as_ref()), None, PathBuf::from("/tmp")),
            runtime
        );
        let home =
            default_socket_path_from(None, Some("/home/alice".as_ref()), PathBuf::from("/tmp"));
        assert_eq!(
            home,
            PathBuf::from("/home/alice/.run/kmet/command-summary.sock")
        );
        let empty =
            default_socket_path_from(Some("".as_ref()), Some("".as_ref()), PathBuf::from("/tmp"));
        assert_eq!(empty, PathBuf::from("/tmp/kmet/command-summary.sock"));
        let temp = default_socket_path_from(None, None, PathBuf::from("/tmp"));
        assert_eq!(temp, PathBuf::from("/tmp/kmet/command-summary.sock"));
        let text = temp.to_string_lossy().to_string();
        assert!(!text.contains(&std::process::id().to_string()));
    }

    #[test]
    fn daemon_command_reexecutes_kmet_as_summaryd() {
        let command =
            daemon_command_from(None, None, Some(PathBuf::from("/usr/bin/kmet"))).unwrap();
        assert_eq!(command.program, PathBuf::from("/usr/bin/kmet"));
        assert_eq!(command.args, vec![std::ffi::OsString::from("summaryd")]);

        let configured = [
            "/opt/kmet".to_owned(),
            "summaryd".to_owned(),
            "--config".to_owned(),
        ];
        let configured_cmd = daemon_command_from(
            None,
            Some(&configured),
            Some(PathBuf::from("/usr/bin/kmet")),
        )
        .unwrap();
        assert_eq!(configured_cmd.program, PathBuf::from("/opt/kmet"));
        assert_eq!(
            configured_cmd.args,
            vec![
                std::ffi::OsString::from("summaryd"),
                std::ffi::OsString::from("--config")
            ]
        );

        let override_cmd = daemon_command_from(
            Some("/usr/bin/custom-summaryd".as_ref()),
            Some(&configured),
            None,
        )
        .unwrap();
        assert_eq!(
            override_cmd.program,
            PathBuf::from("/usr/bin/custom-summaryd")
        );
        assert_eq!(override_cmd.args, Vec::<std::ffi::OsString>::new());

        assert!(daemon_command_from(None, None, None).is_err());
        assert!(
            daemon_command_from(None, Some(&[]), Some(PathBuf::from("/usr/bin/kmet"))).is_err()
        );
    }

    #[test]
    fn existing_directory_permissions_are_not_changed() {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755)).unwrap();
        ensure_private_dir(dir.path()).unwrap();
        let mode = fs::metadata(dir.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);
    }
}
