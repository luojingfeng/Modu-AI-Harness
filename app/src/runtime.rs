//! Local server bootstrap. Call `ensure_server` on a worker, never the UI thread.
use std::path::{Path, PathBuf};

fn home() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
}

pub fn default_endpoint() -> String {
    #[cfg(unix)]
    {
        home()
            // Isolate the paged-history service from earlier desktop builds;
            // never stop an old server that may still own running tasks.
            .join(".modu/desktop/server-history-v1.sock")
            .to_string_lossy()
            .into_owned()
    }
    #[cfg(windows)]
    {
        r"\\.\pipe\modu-desktop-history-v1".into()
    }
}

fn select_workspace(cwd: &Path, executable: &Path, home: &Path) -> PathBuf {
    if cwd.is_dir() && cwd.parent().is_some() && cwd != home {
        return cwd.to_path_buf();
    }
    for ancestor in executable.ancestors() {
        if ancestor.join("crates/server/Cargo.toml").is_file() {
            return ancestor.to_path_buf();
        }
    }
    home.to_path_buf()
}

pub fn default_workspace() -> String {
    select_workspace(
        &std::env::current_dir().unwrap_or_default(),
        &std::env::current_exe().unwrap_or_default(),
        &home(),
    )
    .to_string_lossy()
    .into_owned()
}

fn server_file_name() -> &'static str {
    if cfg!(windows) {
        "modu-server.exe"
    } else {
        "modu-server"
    }
}

/// `modu-server --job-protocol` prints `binary_version`. That is the harness
/// release, distinct from the desktop app version.
pub fn parse_harness_version(stdout: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(stdout.trim()).ok()?;
    let version = value.get("binary_version")?.as_str()?.trim();
    let plain = version
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '+');
    if version.is_empty() || !plain {
        return None;
    }
    Some(version.to_string())
}

/// Ask the server binary this app would launch. `--job-protocol` prints and
/// exits before it binds a socket, so it does not disturb a live service.
pub fn read_harness_version(server: &Path) -> Option<String> {
    let mut command = std::process::Command::new(server);
    command
        .arg("--job-protocol")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    let output = command.output().ok()?;
    if !output.status.success() {
        return None;
    }
    parse_harness_version(&String::from_utf8_lossy(&output.stdout))
}

pub fn bundled_harness_version() -> Option<String> {
    let executable = std::env::current_exe().ok()?;
    let override_path = std::env::var_os("MODU_SERVER_BINARY").map(PathBuf::from);
    let server = resolve_server_binary(&executable, override_path.as_deref())?;
    read_harness_version(&server)
}

/// Prefer an explicit override, then the binary shipped beside the app, then a
/// local workspace build. The installed bundle must not depend on a dev tree.
pub fn resolve_server_binary(executable: &Path, override_path: Option<&Path>) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(path) = override_path {
        candidates.push(path.to_path_buf());
    }
    candidates.push(executable.with_file_name(server_file_name()));
    for ancestor in executable.ancestors().take(8) {
        candidates.push(ancestor.join("target/release").join(server_file_name()));
        candidates.push(ancestor.join("target/debug").join(server_file_name()));
    }
    candidates.into_iter().find(|path| path.is_file())
}

#[cfg(unix)]
enum EndpointOccupancy {
    Absent,
    Live,
    /// Socket inode left behind after the listener exited. Nothing is accepting.
    StaleSocket,
    /// Regular file or another unexpected inode. Never delete it.
    Foreign,
}

#[cfg(unix)]
fn classify_endpoint(endpoint: &Path) -> Result<EndpointOccupancy, String> {
    use std::os::unix::{fs::FileTypeExt, net::UnixStream};
    match UnixStream::connect(endpoint) {
        Ok(_) => Ok(EndpointOccupancy::Live),
        Err(error) => match endpoint.symlink_metadata() {
            Err(missing) if missing.kind() == std::io::ErrorKind::NotFound => {
                Ok(EndpointOccupancy::Absent)
            }
            Err(other) => Err(format!("无法检查服务端点：{other}")),
            Ok(meta) => {
                let stale = meta.file_type().is_socket()
                    && error.kind() == std::io::ErrorKind::ConnectionRefused;
                Ok(if stale {
                    EndpointOccupancy::StaleSocket
                } else {
                    EndpointOccupancy::Foreign
                })
            }
        },
    }
}

#[cfg(unix)]
fn foreign_endpoint_message() -> String {
    "服务端端点已存在但不可连接；请检查原服务进程，未覆盖或删除该端点。".into()
}

/// Remove a dead socket inode only. A live listener or a non-socket file stays.
#[cfg(unix)]
fn reclaim_stale_socket(endpoint: &Path) -> Result<(), String> {
    match classify_endpoint(endpoint)? {
        EndpointOccupancy::StaleSocket => match classify_endpoint(endpoint)? {
            EndpointOccupancy::StaleSocket => std::fs::remove_file(endpoint)
                .map_err(|error| format!("无法清理失效套接字：{error}")),
            EndpointOccupancy::Live | EndpointOccupancy::Absent => Ok(()),
            EndpointOccupancy::Foreign => Err(foreign_endpoint_message()),
        },
        EndpointOccupancy::Foreign => Err(foreign_endpoint_message()),
        EndpointOccupancy::Live | EndpointOccupancy::Absent => Ok(()),
    }
}

#[cfg(unix)]
struct StartupLock {
    path: PathBuf,
    file: std::fs::File,
    created: bool,
}

#[cfg(unix)]
impl Drop for StartupLock {
    fn drop(&mut self) {
        use std::os::unix::fs::MetadataExt;
        let _ = self.file.unlock();
        if !self.created {
            return;
        }
        // Only remove the inode we created, never an unknown replacement.
        if let (Ok(owned), Ok(current)) = (self.file.metadata(), self.path.symlink_metadata())
            && owned.dev() == current.dev()
            && owned.ino() == current.ino()
        {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(unix)]
fn acquire_startup(
    socket: &Path,
    timeout: std::time::Duration,
) -> Result<Option<StartupLock>, String> {
    use std::{
        fs::TryLockError,
        os::unix::{fs::OpenOptionsExt, net::UnixStream},
        time::{Duration, Instant},
    };
    let path = socket.with_extension("startup.lock");
    let deadline = Instant::now() + timeout;
    loop {
        if UnixStream::connect(socket).is_ok() {
            return Ok(None);
        }
        let created = path.symlink_metadata().is_err();
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            // Keep any stale lock-file content; only the advisory lock matters.
            .truncate(false)
            .mode(0o600)
            .open(&path)
        {
            Ok(file) => match file.try_lock() {
                Ok(()) => {
                    return Ok(Some(StartupLock {
                        path,
                        file,
                        created,
                    }));
                }
                Err(TryLockError::WouldBlock) => {}
                Err(TryLockError::Error(error)) => {
                    return Err(format!("无法获取服务启动锁：{error}"));
                }
            },
            Err(error) => return Err(format!("无法获取服务启动锁：{error}")),
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "等待服务启动超时；启动锁仍被占用，请检查原启动进程：{}",
                path.display()
            ));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(unix)]
pub fn ensure_server(endpoint: &str) -> Result<(), String> {
    use std::{
        fs,
        os::unix::{
            fs::{OpenOptionsExt, PermissionsExt},
            net::UnixStream,
            process::CommandExt,
        },
        process::{Command, Stdio},
        time::{Duration, Instant},
    };
    const STARTUP_TIMEOUT: Duration = Duration::from_secs(20);
    let socket = Path::new(endpoint);
    match classify_endpoint(socket)? {
        EndpointOccupancy::Live => return Ok(()),
        EndpointOccupancy::Foreign => return Err(foreign_endpoint_message()),
        EndpointOccupancy::Absent | EndpointOccupancy::StaleSocket => {}
    }
    if !socket.is_absolute() {
        return Err("服务端端点必须为绝对路径".into());
    }
    let parent = socket.parent().ok_or("无效端点")?;
    if !parent.exists() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700))
            .map_err(|e| e.to_string())?;
    }
    let Some(startup_lock) = acquire_startup(socket, STARTUP_TIMEOUT)? else {
        return Ok(());
    };
    // Another launcher may have finished between the first probe and the lock.
    match classify_endpoint(socket)? {
        EndpointOccupancy::Live => return Ok(()),
        EndpointOccupancy::Foreign => return Err(foreign_endpoint_message()),
        EndpointOccupancy::StaleSocket => reclaim_stale_socket(socket)?,
        EndpointOccupancy::Absent => {}
    }
    if matches!(classify_endpoint(socket)?, EndpointOccupancy::Live) {
        return Ok(());
    }
    if socket.symlink_metadata().is_ok() {
        return Err(foreign_endpoint_message());
    }
    let executable = std::env::current_exe().map_err(|e| e.to_string())?;
    let override_path = std::env::var_os("MODU_SERVER_BINARY").map(PathBuf::from);
    let server = resolve_server_binary(&executable, override_path.as_deref())
        .ok_or("缺少 modu-server：请重新安装完整应用，包内需要带有同版本服务。")?;
    // 日志仅包含服务器启动元信息，不导出模型配置或认证凭据。
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_nanos();
    let log_path = parent.join(format!("desktop-server-{}-{stamp}.log", std::process::id()));
    let log = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&log_path)
        .map_err(|e| e.to_string())?;
    let mut command = Command::new(&server);
    command
        .args(["serve", endpoint, "--approvals=ask"])
        .current_dir(home())
        .stdin(Stdio::null())
        .stdout(log.try_clone().map_err(|e| e.to_string())?)
        .stderr(log)
        // Leave the GUI process group so closing the app does not signal the service.
        .process_group(0);
    let mut child = command
        .spawn()
        .map_err(|e| format!("启动服务失败（{}）：{e}", server.display()))?;
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    loop {
        if UnixStream::connect(endpoint).is_ok() {
            // 回收子进程退出状态，不绑定应用窗口生命周期。
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            return Ok(());
        }
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            if UnixStream::connect(endpoint).is_ok() {
                return Ok(());
            }
            return Err(format!(
                "服务启动失败 ({status})，程序：{}，诊断：{}",
                server.display(),
                log_path.display()
            ));
        }
        if Instant::now() >= deadline {
            std::thread::spawn(move || {
                let _ = child.wait();
                // A slow server may still be starting; keep ownership until it exits.
                drop(startup_lock);
            });
            return Err(format!(
                "服务启动超时，程序：{}，诊断：{}",
                server.display(),
                log_path.display()
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(windows)]
pub fn ensure_server(endpoint: &str) -> Result<(), String> {
    use std::{
        os::windows::process::CommandExt,
        process::{Command, Stdio},
        time::{Duration, Instant},
    };
    use tokio::net::windows::named_pipe::ClientOptions;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const STARTUP_TIMEOUT: Duration = Duration::from_secs(20);

    let probe_runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let pipe_available = |endpoint: &str| -> bool {
        probe_runtime.block_on(async { ClientOptions::new().open(endpoint).is_ok() })
    };

    if pipe_available(endpoint) {
        return Ok(());
    }
    if !endpoint.starts_with(r"\\.\pipe\") {
        return Err("Windows 服务端点必须为命名管道（\\\\.\\pipe\\...）".into());
    }

    let executable = std::env::current_exe().map_err(|e| e.to_string())?;
    let override_path = std::env::var_os("MODU_SERVER_BINARY").map(PathBuf::from);
    let server = resolve_server_binary(&executable, override_path.as_deref())
        .ok_or("缺少 modu-server.exe：请重新安装完整应用，包内需要带有同版本服务。")?;

    let log_dir = home().join(".modu").join("desktop");
    std::fs::create_dir_all(&log_dir).map_err(|e| e.to_string())?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_nanos();
    let log_path = log_dir.join(format!("desktop-server-{}-{stamp}.log", std::process::id()));
    let log = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&log_path)
        .map_err(|e| e.to_string())?;

    let mut command = Command::new(&server);
    command
        .args(["serve", endpoint, "--approvals=ask"])
        .current_dir(home())
        // Harness config/skills/sessions resolve from HOME on every platform.
        .env("HOME", home())
        .stdin(Stdio::null())
        .stdout(Stdio::from(log.try_clone().map_err(|e| e.to_string())?))
        .stderr(Stdio::from(log))
        .creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    let mut child = command
        .spawn()
        .map_err(|e| format!("启动服务失败（{}）：{e}", server.display()))?;

    let deadline = Instant::now() + STARTUP_TIMEOUT;
    loop {
        if pipe_available(endpoint) {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            return Ok(());
        }
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            if pipe_available(endpoint) {
                return Ok(());
            }
            return Err(format!(
                "服务启动失败 ({status})，程序：{}，诊断：{}",
                server.display(),
                log_path.display()
            ));
        }
        if Instant::now() >= deadline {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            return Err(format!(
                "服务启动超时，程序：{}，诊断：{}",
                server.display(),
                log_path.display()
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[cfg(unix)]
    fn startup_lock_is_exclusive_and_releases_when_the_owner_exits() {
        use std::os::unix::fs::PermissionsExt;
        use std::time::Duration;
        let socket = std::env::temp_dir().join(format!("modu-lock-{}", std::process::id()));
        let _ = std::fs::remove_file(socket.with_extension("startup.lock"));
        let lock = acquire_startup(&socket, Duration::from_millis(20))
            .unwrap()
            .unwrap();
        assert!(acquire_startup(&socket, Duration::from_millis(20)).is_err());
        let lock_path = socket.with_extension("startup.lock");
        assert!(lock_path.exists());
        assert_eq!(
            std::fs::metadata(&lock_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        drop(lock);
        assert!(!lock_path.exists());
    }
    #[test]
    #[cfg(unix)]
    fn dead_lock_file_can_be_taken_without_erasing_unknown_content() {
        let socket = std::env::temp_dir().join(format!("modu-lock-dead-{}", std::process::id()));
        let path = socket.with_extension("startup.lock");
        let _ = std::fs::remove_file(&path);
        std::fs::write(&path, "unknown owner").unwrap();
        let lock = acquire_startup(&socket, std::time::Duration::from_millis(50))
            .unwrap()
            .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "unknown owner");
        assert!(acquire_startup(&socket, std::time::Duration::from_millis(20)).is_err());
        drop(lock);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "unknown owner");
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    #[cfg(unix)]
    fn startup_guard_leaves_replaced_lock_untouched() {
        let socket =
            std::env::temp_dir().join(format!("modu-lock-replaced-{}", std::process::id()));
        let _ = std::fs::remove_file(socket.with_extension("startup.lock"));
        let lock = acquire_startup(&socket, std::time::Duration::from_millis(20))
            .unwrap()
            .unwrap();
        let path = socket.with_extension("startup.lock");
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, "replacement").unwrap();
        drop(lock);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "replacement");
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    #[cfg(unix)]
    fn concurrent_waiter_reuses_server_when_owner_finishes_starting() {
        use std::{os::unix::net::UnixListener, time::Duration};
        let socket = std::env::temp_dir().join(format!("modu-lock-ready-{}", std::process::id()));
        let _ = std::fs::remove_file(socket.with_extension("startup.lock"));
        let _ = std::fs::remove_file(&socket);
        let lock = acquire_startup(&socket, Duration::from_millis(20))
            .unwrap()
            .unwrap();
        let waiting_path = socket.clone();
        let waiter = std::thread::spawn(move || {
            acquire_startup(&waiting_path, Duration::from_secs(1))
                .unwrap()
                .is_none()
        });
        std::thread::sleep(Duration::from_millis(30));
        let listener = UnixListener::bind(&socket).unwrap();
        assert!(waiter.join().unwrap());
        drop(lock);
        drop(listener);
        let _ = std::fs::remove_file(&socket);
    }
    #[test]
    fn finder_root_is_not_a_workspace() {
        assert_eq!(
            select_workspace(
                Path::new("/"),
                Path::new("/Applications/Modu.app/Contents/MacOS/modu-app"),
                Path::new("/Users/test")
            ),
            PathBuf::from("/Users/test")
        );
    }
    #[test]
    fn explicit_launch_directory_wins() {
        assert_eq!(
            select_workspace(
                Path::new("/tmp"),
                Path::new("/Applications/Modu.app/Contents/MacOS/modu-app"),
                Path::new("/Users/test")
            ),
            PathBuf::from("/tmp")
        );
    }
    #[test]
    #[cfg(unix)]
    fn refuses_unknown_existing_endpoint() {
        let path = std::env::temp_dir().join(format!("modu-runtime-test-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        std::fs::write(&path, "do not delete").unwrap();
        assert!(ensure_server(path.to_str().unwrap()).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "do not delete");
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    #[cfg(unix)]
    fn reuses_running_server_without_modifying_socket() {
        use std::os::unix::{fs::MetadataExt, net::UnixListener};
        let path = std::env::temp_dir().join(format!("modu-runtime-live-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).unwrap();
        let inode = std::fs::metadata(&path).unwrap().ino();
        assert!(ensure_server(path.to_str().unwrap()).is_ok());
        assert_eq!(std::fs::metadata(&path).unwrap().ino(), inode);
        drop(listener);
        let _ = std::fs::remove_file(path);
    }
    #[test]
    #[cfg(unix)]
    fn stale_socket_is_reclaimed_and_regular_file_is_not() {
        use std::os::unix::net::UnixListener;
        let path = std::env::temp_dir().join(format!("modu-stale-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).unwrap();
        drop(listener);
        assert!(path.exists(), "listener drop should leave the socket inode");
        assert!(matches!(
            classify_endpoint(&path).unwrap(),
            EndpointOccupancy::StaleSocket
        ));
        reclaim_stale_socket(&path).unwrap();
        assert!(!path.exists());

        std::fs::write(&path, "do not delete").unwrap();
        assert!(matches!(
            classify_endpoint(&path).unwrap(),
            EndpointOccupancy::Foreign
        ));
        assert!(reclaim_stale_socket(&path).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "do not delete");
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    #[cfg(unix)]
    fn ensure_server_replaces_a_stale_socket_with_the_bundled_server() {
        use std::{os::unix::net::UnixListener, process::Command, time::Duration};
        let Some(server) = resolve_server_binary(&std::env::current_exe().unwrap(), None) else {
            eprintln!("skip: modu-server binary is not built");
            return;
        };
        let path = std::env::temp_dir().join(format!(
            "modu-ensure-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let lock_path = path.with_extension("startup.lock");
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&lock_path);
        let listener = UnixListener::bind(&path).unwrap();
        drop(listener);
        assert!(path.exists());
        let result = ensure_server(path.to_str().unwrap());
        let connected = std::os::unix::net::UnixStream::connect(&path).is_ok();
        let pids = Command::new("lsof")
            .args(["-t", "--"])
            .arg(&path)
            .output()
            .map(|output| String::from_utf8_lossy(&output.stdout).to_string())
            .unwrap_or_default();
        for pid in pids.split_whitespace() {
            let _ = Command::new("kill").arg(pid).status();
        }
        std::thread::sleep(Duration::from_millis(200));
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&lock_path);
        assert!(
            result.is_ok() && connected,
            "server {} did not replace the stale socket: {result:?} connected={connected}",
            server.display()
        );
    }
    #[test]
    fn harness_version_is_the_server_binary_version() {
        assert_eq!(
            parse_harness_version(
                r#"{"protocol":"modu-job","version":1,"binary_version":"0.4.4","images":true}"#
            )
            .as_deref(),
            Some("0.4.4")
        );
        assert!(parse_harness_version("not json").is_none());
        assert!(parse_harness_version(r#"{"version":1}"#).is_none());
        assert!(parse_harness_version(r#"{"binary_version":""}"#).is_none());
        assert!(parse_harness_version(r#"{"binary_version":"1.0 arrow"}"#).is_none());
    }
    #[test]
    fn bundled_sibling_wins_over_a_workspace_build() {
        let root = std::env::temp_dir().join(format!("modu-bin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let exe_dir = root.join("Modu.app/Contents/MacOS");
        std::fs::create_dir_all(root.join("target/release")).unwrap();
        std::fs::create_dir_all(&exe_dir).unwrap();
        let sibling = exe_dir.join(server_file_name());
        let workspace = root.join("target/release").join(server_file_name());
        std::fs::write(&sibling, "bundle").unwrap();
        std::fs::write(&workspace, "workspace").unwrap();
        let found = resolve_server_binary(&exe_dir.join("modu-app"), None).unwrap();
        assert_eq!(found, sibling);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn override_then_sibling_then_workspace_release() {
        let root = std::env::temp_dir().join(format!("modu-bin-order-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let exe_dir = root.join("app");
        std::fs::create_dir_all(root.join("target/release")).unwrap();
        std::fs::create_dir_all(root.join("target/debug")).unwrap();
        std::fs::create_dir_all(&exe_dir).unwrap();
        let release = root.join("target/release").join(server_file_name());
        let debug = root.join("target/debug").join(server_file_name());
        let sibling = exe_dir.join(server_file_name());
        let custom = root.join("custom-server");
        std::fs::write(&release, "release").unwrap();
        std::fs::write(&debug, "debug").unwrap();
        let executable = exe_dir.join("modu-app");
        assert_eq!(resolve_server_binary(&executable, None).unwrap(), release);
        std::fs::write(&sibling, "bundle").unwrap();
        assert_eq!(resolve_server_binary(&executable, None).unwrap(), sibling);
        std::fs::write(&custom, "custom").unwrap();
        assert_eq!(
            resolve_server_binary(&executable, Some(&custom)).unwrap(),
            custom
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}
