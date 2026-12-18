//! Open a clicked transcript link with the OS default application.
//!
//! Model text is untrusted. Accept web/mail links and existing local files,
//! then pass one argument directly to the opener without invoking a shell.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Debug, PartialEq, Eq)]
enum Destination {
    Url(String),
    File(PathBuf),
}

fn resolve(target: &str, cwd: &str) -> Result<Destination, String> {
    let target = target.trim();
    if target.is_empty() {
        return Err("empty link".into());
    }
    if target.starts_with("https://") || target.starts_with("http://") {
        let url = url::Url::parse(target).map_err(|error| format!("invalid URL: {error}"))?;
        if url.host_str().is_none() {
            return Err("web link has no host".into());
        }
        return Ok(Destination::Url(url.into()));
    }
    if target.starts_with("mailto:") {
        let url =
            url::Url::parse(target).map_err(|error| format!("invalid email link: {error}"))?;
        return Ok(Destination::Url(url.into()));
    }
    let path = if target.starts_with("file://") {
        url::Url::parse(target)
            .map_err(|error| format!("invalid file URL: {error}"))?
            .to_file_path()
            .map_err(|_| "file link must point to a local path".to_string())?
    } else {
        let expanded = if target == "~" || target.starts_with("~/") {
            let home = std::env::var_os("HOME").ok_or("home directory is unavailable")?;
            PathBuf::from(home).join(target.trim_start_matches('~').trim_start_matches('/'))
        } else {
            PathBuf::from(target)
        };
        if expanded.is_absolute() {
            expanded
        } else {
            Path::new(cwd).join(expanded)
        }
    };
    let path = if path.exists() {
        path
    } else {
        without_line_suffix(&path)
    };
    if !path.exists() {
        return Err(format!("file does not exist: {}", path.display()));
    }
    Ok(Destination::File(path))
}

fn without_line_suffix(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some((base, line)) = text.rsplit_once("#L")
        && line.bytes().all(|byte| byte.is_ascii_digit())
        && !line.is_empty()
    {
        return PathBuf::from(base);
    }
    let mut base = text.as_ref();
    for _ in 0..2 {
        if let Some((prefix, number)) = base.rsplit_once(':')
            && !number.is_empty()
            && number.bytes().all(|byte| byte.is_ascii_digit())
        {
            base = prefix;
        } else {
            break;
        }
    }
    PathBuf::from(base)
}

pub fn open(target: &str, cwd: &str) -> Result<(), String> {
    let destination = resolve(target, cwd)?;
    let argument = match destination {
        Destination::Url(url) => std::ffi::OsString::from(url),
        Destination::File(path) => path.into_os_string(),
    };
    let mut command = system_opener()?;
    let mut child = command
        .arg(argument)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("could not start system opener: {error}"))?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

fn system_opener() -> Result<Command, String> {
    #[cfg(target_os = "macos")]
    {
        Ok(Command::new("open"))
    }
    #[cfg(target_os = "linux")]
    {
        Ok(Command::new("xdg-open"))
    }
    #[cfg(target_os = "windows")]
    {
        Ok(Command::new("explorer.exe"))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        Err("opening links is unsupported on this platform".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_urls_and_unsupported_schemes() {
        assert_eq!(
            resolve("https://example.com/a?q=1", "/tmp"),
            Ok(Destination::Url("https://example.com/a?q=1".into()))
        );
        assert!(resolve("javascript:alert(1)", "/tmp").is_err());
        assert!(resolve("https://", "/tmp").is_err());
    }

    #[test]
    fn relative_files_file_urls_and_line_suffixes() {
        let dir = std::env::temp_dir().join(format!(
            "modu-link-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("guide with spaces.md");
        std::fs::write(&file, "test").unwrap();
        let cwd = dir.to_str().unwrap();
        assert_eq!(
            resolve("./guide with spaces.md", cwd),
            Ok(Destination::File(dir.join("./guide with spaces.md")))
        );
        assert_eq!(
            resolve(&format!("{}:12:3", file.display()), cwd),
            Ok(Destination::File(file.clone()))
        );
        assert_eq!(
            resolve(url::Url::from_file_path(&file).unwrap().as_ref(), cwd),
            Ok(Destination::File(file.clone()))
        );
        assert!(resolve("./missing.md", cwd).is_err());
        std::fs::remove_file(file).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }
}
