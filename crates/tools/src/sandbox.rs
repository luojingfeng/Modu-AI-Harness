//! OS-level file boundary for commands.
//!
//! # Relation to the permission layer
//!
//! The permission layer ([`modu_core::Permissions`]) decides at the **string
//! level** whether a command should run; this module restricts at the
//! **kernel level** what it can touch once it is running. They fail in
//! different ways:
//!
//! - The permission layer can be bypassed (whatever sits inside
//!   `sh -c "$(curl x)"` cannot be judged locally)
//! - The sandbox cannot (a kernel denial is a denial)
//!
//! Production deployments therefore need both, not a choice of one.
//!
//! # Why dangerous workspaces must be refused
//!
//! The sandbox shape is "root filesystem read-only, workspace read-write".
//! If the workspace is `/` or `$HOME`, that read-write bind re-opens the
//! whole system — **it looks sandboxed, and has no boundary**. A
//! misconfiguration that does not error is more dangerous than an obvious
//! lack of sandbox, so this refuses outright.

use std::path::{Path, PathBuf};

/// How the sandbox is applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Kernel-level boundary via bubblewrap (Linux).
    Bwrap,
    /// Kernel-level boundary via Seatbelt `sandbox-exec` (macOS).
    Seatbelt,
    /// No sandbox tool is available; commands will run **unisolated**.
    None,
}

/// A sandbox configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sandbox {
    workspace: PathBuf,
    /// Extra paths allowed for reading (skill directories, template libraries, …).
    read_paths: Vec<PathBuf>,
    mode: Mode,
}

/// Why a sandbox configuration was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SandboxError {
    /// The workspace is too broad; binding it is the same as having no boundary.
    UnsafeScope(PathBuf),
    /// Strict sandboxing (`MODU_SANDBOX=1`) was requested, but this host has no
    /// supported kernel isolation backend (`bwrap` on Linux, `sandbox-exec` on macOS).
    Unavailable,
}

impl std::fmt::Display for SandboxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SandboxError::UnsafeScope(p) => write!(
                f,
                "refusing to sandbox {}: workspace cannot be the filesystem root, /tmp, or a home directory — \
                 binding a directory that broad as writable is the same as having no boundary, and a misconfigured \
                 sandbox is more dangerous than none. Set the working directory to a specific project directory.",
                p.display()
            ),
            SandboxError::Unavailable => write!(
                f,
                "MODU_SANDBOX=1 requested kernel isolation, but neither bubblewrap (Linux) nor sandbox-exec (macOS) is available on this host"
            ),
        }
    }
}

impl std::error::Error for SandboxError {}

impl Sandbox {
    /// Build a sandbox configuration. `workspace` must be a specific directory.
    pub fn new(
        workspace: impl Into<PathBuf>,
        read_paths: Vec<PathBuf>,
    ) -> Result<Self, SandboxError> {
        let workspace = workspace.into();
        if is_unsafe_scope(&workspace) {
            return Err(SandboxError::UnsafeScope(workspace));
        }
        Ok(Self {
            workspace,
            read_paths,
            mode: detect_mode(),
        })
    }

    /// Build a sandbox configuration that fails closed (`SandboxError::Unavailable`)
    /// when no kernel isolation backend exists on this host.
    pub fn new_strict(
        workspace: impl Into<PathBuf>,
        read_paths: Vec<PathBuf>,
    ) -> Result<Self, SandboxError> {
        let sandbox = Self::new(workspace, read_paths)?;
        if sandbox.mode == Mode::None {
            return Err(SandboxError::Unavailable);
        }
        Ok(sandbox)
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    /// Build the argv that will actually be executed.
    ///
    /// With no sandbox available this **returns the command unchanged** and
    /// does not pretend otherwise — callers must be able to report "this run
    /// was unisolated" rather than assume it was not.
    pub fn wrap(&self, command: &[String]) -> Vec<String> {
        if command.is_empty() {
            return command.to_vec();
        }
        match self.mode {
            Mode::None => command.to_vec(),
            Mode::Bwrap => self.wrap_bwrap(command),
            Mode::Seatbelt => self.wrap_seatbelt(command),
        }
    }

    fn wrap_bwrap(&self, command: &[String]) -> Vec<String> {
        let mut out: Vec<String> = vec![
            "bwrap".into(),
            // Mount the whole root read-only: interpreters, dynlibs, fonts stay, but cannot be written
            "--ro-bind".into(),
            "/".into(),
            "/".into(),
            // The workspace is the only place this process can write
            "--bind".into(),
            self.workspace.display().to_string(),
            self.workspace.display().to_string(),
        ];
        for p in &self.read_paths {
            // Read-only bind of skill dirs and other external deps: the model can read, not write
            out.push("--ro-bind".into());
            out.push(p.display().to_string());
            out.push(p.display().to_string());
        }
        // Mask sensitive credential directories with empty tmpfs when they sit
        // outside the workspace and explicit read paths.
        for secret in sensitive_credential_dirs() {
            if secret.is_dir()
                && !self.workspace.starts_with(&secret)
                && !secret.starts_with(&self.workspace)
                && !self.read_paths.iter().any(|r| secret.starts_with(r))
            {
                out.push("--tmpfs".into());
                out.push(secret.display().to_string());
            }
        }
        out.extend([
            "--dev".into(),
            "/dev".into(),
            "--proc".into(),
            "/proc".into(),
            // Share an empty /tmp with the host: tools like QCAD need to write temp files
            "--tmpfs".into(),
            "/tmp".into(),
            "--unshare-pid".into(),
            // Children die with the parent, so nothing in the sandbox outlives the command
            "--die-with-parent".into(),
            "--".into(),
        ]);
        out.extend(command.iter().cloned());
        out
    }

    fn wrap_seatbelt(&self, command: &[String]) -> Vec<String> {
        let ws = self
            .workspace
            .canonicalize()
            .unwrap_or_else(|_| self.workspace.clone());
        let mut profile = String::from(
            "(version 1)\n\
             (allow default)\n\
             (deny file-write*)\n\
             (allow file-write*\n\
               (subpath \"/dev\")\n\
               (subpath \"/tmp\")\n\
               (subpath \"/private/tmp\")\n\
               (subpath \"/var/folders\")\n\
               (subpath \"/private/var/folders\")\n",
        );
        profile.push_str(&format!("  (subpath {})\n", sbpl_quote(&ws)));
        if ws != self.workspace {
            profile.push_str(&format!("  (subpath {})\n", sbpl_quote(&self.workspace)));
        }
        profile.push_str(")\n");
        for secret in sensitive_credential_dirs() {
            if !ws.starts_with(&secret)
                && !secret.starts_with(&ws)
                && !self.read_paths.iter().any(|r| secret.starts_with(r))
            {
                let canon = secret.canonicalize().unwrap_or(secret);
                profile.push_str(&format!(
                    "(deny file-read* (subpath {}))\n",
                    sbpl_quote(&canon)
                ));
            }
        }
        let mut out = vec!["/usr/bin/sandbox-exec".into(), "-p".into(), profile];
        out.extend(command.iter().cloned());
        out
    }

    /// Human-readable isolation status, for the startup banner and logs.
    pub fn describe(&self) -> &'static str {
        match self.mode {
            Mode::Bwrap => "bubblewrap (kernel-level file boundary)",
            Mode::Seatbelt => "macOS Seatbelt sandbox-exec (kernel-level file boundary)",
            Mode::None => "unisolated (no bubblewrap or sandbox-exec on this host)",
        }
    }
}

/// Whether a path is too broad to serve as a sandbox boundary.
fn is_unsafe_scope(path: &Path) -> bool {
    // Resolve symlinks first: on macOS /tmp is /private/tmp, and a
    // literal compare would miss it
    let resolved = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());

    if resolved.parent().is_none() {
        return true; // filesystem root
    }
    // Every entry on the list must be **canonicalized the same way** before
    // comparing: on macOS /etc is a symlink to /private/etc, and a literal
    // compare would let /etc through.
    const UNSAFE: &[&str] = &[
        "/", "/tmp", "/var", "/var/lib", "/etc", "/usr", "/home", "/Users",
    ];
    if UNSAFE.iter().any(|u| {
        let p = Path::new(u);
        resolved == *p || p.canonicalize().is_ok_and(|c| resolved == c)
    }) {
        return true;
    }
    // The home directory itself (not a specific directory under it)
    if let Some(home) = std::env::var_os("HOME") {
        let home = PathBuf::from(home);
        let home = home.canonicalize().unwrap_or(home);
        if resolved == home {
            return true;
        }
    }
    false
}

/// Detect which sandbox mode this host can provide.
fn detect_mode() -> Mode {
    if cfg!(target_os = "linux") && which("bwrap") {
        Mode::Bwrap
    } else if cfg!(target_os = "macos") && Path::new("/usr/bin/sandbox-exec").is_file() {
        Mode::Seatbelt
    } else {
        Mode::None
    }
}

fn sensitive_credential_dirs() -> Vec<PathBuf> {
    let Some(home) = std::env::var_os("HOME") else {
        return Vec::new();
    };
    let home = PathBuf::from(home);
    [".ssh", ".aws", ".gnupg", ".config/gh", ".kube"]
        .into_iter()
        .map(|rel| home.join(rel))
        .collect()
}

fn sbpl_quote(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let escaped = raw.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

fn which(program: &str) -> bool {
    std::env::var_os("PATH")
        .map(|paths| {
            std::env::split_paths(&paths).any(|dir| {
                let candidate = dir.join(program);
                candidate.is_file()
            })
        })
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn ws() -> PathBuf {
        let p = std::env::temp_dir().join(format!("modu-sandbox-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&p);
        p
    }

    #[test]
    fn a_broad_workspace_is_refused_outright() {
        // The main reason this module exists: binding / or $HOME as writable
        // is the same as having no boundary, and a misconfiguration that
        // does not error is more dangerous than an obvious lack of sandbox
        for bad in ["/", "/tmp", "/etc", "/usr", "/var", "/Users"] {
            let err = Sandbox::new(PathBuf::from(bad), vec![]).unwrap_err();
            assert!(
                matches!(err, SandboxError::UnsafeScope(_)),
                "{bad} should be refused"
            );
            let msg = err.to_string();
            assert!(
                msg.contains("specific project directory"),
                "must say how to fix it: {msg}"
            );
        }
    }

    #[test]
    fn the_home_directory_itself_is_refused() {
        let Some(home) = std::env::var_os("HOME") else {
            return;
        };
        assert!(matches!(
            Sandbox::new(PathBuf::from(home), vec![]),
            Err(SandboxError::UnsafeScope(_))
        ));
    }

    #[test]
    fn a_specific_workspace_is_accepted() {
        assert!(Sandbox::new(ws(), vec![]).is_ok());
        // A specific subdirectory of $HOME is legitimate
        if let Some(home) = std::env::var_os("HOME") {
            let sub = PathBuf::from(home).join("some-project");
            assert!(
                Sandbox::new(sub, vec![]).is_ok(),
                "a subdirectory of $HOME should not be refused"
            );
        }
    }

    #[test]
    fn without_a_sandbox_tool_the_command_passes_through_unchanged() {
        // **Do not pretend**: callers must be able to report "this run was unisolated"
        let s = Sandbox::new(ws(), vec![]).unwrap();
        let cmd = args(&["/bin/sh", "-c", "echo hi"]);
        if s.mode() == Mode::None {
            assert_eq!(s.wrap(&cmd), cmd);
            assert!(s.describe().contains("unisolated"));
        }
    }

    #[test]
    fn the_wrapped_command_keeps_the_root_read_only_and_the_workspace_writable() {
        let s = Sandbox {
            workspace: PathBuf::from("/work/proj"),
            read_paths: vec![PathBuf::from("/skills/quant")],
            mode: Mode::Bwrap,
        };
        let wrapped = s.wrap(&args(&["/bin/sh", "-c", "ls"]));
        let joined = wrapped.join(" ");

        assert_eq!(wrapped[0], "bwrap");
        assert!(
            joined.contains("--ro-bind / /"),
            "root must be read-only: {joined}"
        );
        assert!(
            joined.contains("--bind /work/proj /work/proj"),
            "workspace must be writable: {joined}"
        );
        assert!(
            joined.contains("--ro-bind /skills/quant /skills/quant"),
            "external skill dir must be read-only: {joined}"
        );
        assert!(
            joined.contains("--die-with-parent"),
            "children must not outlive the command"
        );
        // The original command must be preserved in full after `--`
        assert_eq!(
            &wrapped[wrapped.len() - 3..],
            &args(&["/bin/sh", "-c", "ls"])[..]
        );
    }

    #[test]
    fn wrapping_an_empty_command_is_harmless() {
        let s = Sandbox {
            workspace: PathBuf::from("/work"),
            read_paths: vec![],
            mode: Mode::Bwrap,
        };
        assert!(s.wrap(&[]).is_empty());
    }
}
