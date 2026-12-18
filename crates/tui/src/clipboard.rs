//! Small, best-effort bridge from the native clipboard to the composer.
//!
//! Most terminals turn paste into `Event::Paste` once bracketed paste is on.
//! Some macOS terminal/desktop integrations instead deliver Cmd+V as a key,
//! especially when the clipboard contains a Finder file or an image. The TUI
//! cannot ask crossterm for that native payload, so this module reads the
//! platform clipboard only for that explicit shortcut and hands the result to
//! the same attachment parser as a normal paste.

use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// A terminal may report Cmd as SUPER or META depending on its keyboard
/// protocol. Ctrl+V is included for Linux/Windows terminals and Ctrl+Shift+V
/// is covered by the same modifier check.
pub(crate) fn is_paste_shortcut(key: KeyEvent) -> bool {
    matches!(key.code, KeyCode::Char('v' | 'V'))
        && key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::SUPER | KeyModifiers::META)
}

/// Read one native clipboard payload.
///
/// Images are materialised as a temporary file because the rest of the TUI
/// already has a path-based attachment protocol. The file is intentionally
/// kept until the process exits: an agent request can still be queued while a
/// turn is running, so deleting it immediately after inserting the chip would
/// make the visible attachment unusable when the queued message is sent.
pub(crate) fn read_for_paste() -> Option<String> {
    // Text is the common case and Finder's file text flavor is also handled
    // here. Only fall back to binary image extraction when no text/file payload
    // is available, keeping ordinary Cmd/Ctrl+V responsive.
    read_text().or_else(read_image)
}

fn read_text() -> Option<String> {
    // `pbpaste` costs milliseconds; every AppleScript fallback costs most of a second (measured
    // 0.75s per `osascript` spawn on this machine), so the text phase never runs one. File
    // references (`«class furl»` / Finder alias) are resolved by the single probe in
    // `read_image`, which runs only when there is no text payload at all.
    #[cfg(target_os = "macos")]
    let output = command_output("pbpaste", &[]).filter(|bytes| !bytes.is_empty())?;

    #[cfg(target_os = "linux")]
    let output = command_output("wl-paste", &["--no-newline"])
        .or_else(|| command_output("xclip", &["-selection", "clipboard", "-o"]))
        .or_else(|| command_output("xsel", &["--clipboard", "--output"]))?;

    #[cfg(target_os = "windows")]
    let output = command_output(
        "powershell.exe",
        &["-NoProfile", "-Command", "Get-Clipboard -Raw"],
    )?;

    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    let output: Vec<u8> = return None;

    let text = String::from_utf8(output).ok()?;
    let text = normalize_text(&text);
    (!text.trim().is_empty()).then_some(text)
}

fn read_image() -> Option<String> {
    // macOS: cheap conversions first, then **one** AppleScript probe. Every `osascript` spawn
    // costs most of a second, so the old three-spawn path (alias → furl → PNGf) left the input
    // box unresponsive for seconds on a cold image paste.
    #[cfg(target_os = "macos")]
    {
        macos_read_image()
    }

    #[cfg(not(target_os = "macos"))]
    {
        #[cfg(target_os = "linux")]
        let candidates: &[(&str, &[&str], &str)] = &[
            ("wl-paste", &["--type", "image/png"], "png"),
            (
                "xclip",
                &["-selection", "clipboard", "-t", "image/png", "-o"],
                "png",
            ),
        ];
        #[cfg(not(target_os = "linux"))]
        let candidates: &[(&str, &[&str], &str)] = &[];

        for (program, args, extension) in candidates {
            let Some(bytes) = command_output(program, args) else {
                continue;
            };
            if !looks_like_image(&bytes, extension) {
                continue;
            }
            let path = temporary_image_path(extension);
            if std::fs::write(&path, bytes).is_ok() {
                return Some(path.display().to_string());
            }
        }
        None
    }
}

fn looks_like_image(bytes: &[u8], extension: &str) -> bool {
    match extension {
        "png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "tiff" => bytes.starts_with(b"II*\0") || bytes.starts_with(b"MM\0*"),
        "jpg" => bytes.starts_with(b"\xff\xd8\xff"),
        "gif" => bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a"),
        "webp" => bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"),
        _ => false,
    }
}

/// Cap on any single clipboard helper process.
///
/// The pasteboard owner is another app: a promise-backed flavor can take a moment, and a wedged
/// owner must not leave the paste pending for ever. On timeout the caller falls back to the next
/// candidate.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(5);

fn command_output(program: &str, args: &[&str]) -> Option<Vec<u8>> {
    command_output_within(program, args, COMMAND_TIMEOUT)
}

fn command_output_within(program: &str, args: &[&str], timeout: Duration) -> Option<Vec<u8>> {
    let program = program.to_owned();
    let args = args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(Command::new(&program).args(&args).output());
    });
    match receiver.recv_timeout(timeout) {
        Ok(Ok(output)) => output.status.success().then_some(output.stdout),
        // The worker thread is left to reap its own child: killing it would need the `Child`
        // handle, and a timed-out helper is bounded and rare.
        Ok(Err(_)) | Err(_) => None,
    }
}

/// macOS image read: a real pasteboard file first, then the native image flavors, then the
/// `pbpaste -Prefer` conversions.
///
/// The pasteboard is reached through `osascript -l JavaScript` (JXA), not AppleScript: the ObjC
/// bridge touches `NSPasteboard` directly and JXA starts in **~60ms** here, where an AppleScript
/// probe took ~750ms to start and ~1.5s to transfer a 1.1MB PNG. That difference is the whole
/// "paste freezes for seconds" symptom.
#[cfg(target_os = "macos")]
fn macos_read_image() -> Option<String> {
    if let Some(probe) = macos_pasteboard_file_url() {
        return Some(probe.into_attachment());
    }
    if let Some(probe) = macos_pasteboard_image_file() {
        return Some(probe.into_attachment());
    }
    for (args, extension) in [
        (&["-Prefer", "png"][..], "png"),
        (&["-Prefer", "tiff"][..], "tiff"),
        (&["-Prefer", "jpeg"][..], "jpg"),
    ] {
        let Some(bytes) = command_output("pbpaste", args) else {
            continue;
        };
        if !looks_like_image(bytes.as_slice(), extension) {
            continue;
        }
        let path = temporary_image_path(extension);
        if std::fs::write(&path, bytes).is_ok() {
            return Some(shell_quote(&path.display().to_string()));
        }
    }
    None
}

/// What the pasteboard offered.
#[cfg(any(target_os = "macos", test))]
#[derive(Debug, PartialEq, Eq)]
enum PasteboardProbe {
    /// A real file on disk (Finder file, or another app's own capture): original bytes, no
    /// re-encode.
    File(PathBuf),
    /// A native image flavor, written to a temp file by the script itself.
    Image(PathBuf),
}

#[cfg(any(target_os = "macos", test))]
impl PasteboardProbe {
    /// Quoted for the attachment lexer: a path that came from Finder can contain spaces.
    fn into_attachment(self) -> String {
        match self {
            Self::File(path) | Self::Image(path) => shell_quote(&path.display().to_string()),
        }
    }
}

/// Parse a `<kind>:<path>` answer from a pasteboard helper.
#[cfg(any(target_os = "macos", test))]
fn parse_probe(output: &str) -> Option<PasteboardProbe> {
    let line = output
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    let (kind, path) = line.split_once(':')?;
    let path = path.trim();
    if path.is_empty() {
        return None;
    }
    match kind {
        "file" => Some(PasteboardProbe::File(PathBuf::from(path))),
        "png" | "tiff" | "jpeg" => Some(PasteboardProbe::Image(PathBuf::from(path))),
        _ => None,
    }
}

/// The pasteboard's own file reference, which is what a screenshot tool publishes when it writes
/// the capture into its own container.
///
/// The URL is decoded on the Rust side (`file://…` plus percent-encoding) and the file has to be
/// readable here: a container-protected path is a "fall through to the image flavors", not a
/// broken attachment.
#[cfg(target_os = "macos")]
fn macos_pasteboard_file_url() -> Option<PasteboardProbe> {
    let script = r#"ObjC.import('AppKit');
const url = $.NSPasteboard.generalPasteboard.stringForType('public.file-url');
url ? 'file-url:' + url.js : ''"#;
    let output = command_output("osascript", &["-l", "JavaScript", "-e", script])?;
    let text = String::from_utf8(output).ok()?;
    let line = text.lines().map(str::trim).find(|line| !line.is_empty())?;
    let path = file_url_to_path(line.strip_prefix("file-url:")?)?;
    path.is_file().then_some(PasteboardProbe::File(path))
}

/// Materialise a native image flavor into a temp file, in preference order PNG then TIFF.
#[cfg(target_os = "macos")]
fn macos_pasteboard_image_file() -> Option<PasteboardProbe> {
    let png = temporary_image_path("png");
    let tiff = temporary_image_path("tiff");
    let script = format!(
        r#"ObjC.import('AppKit');
const pb = $.NSPasteboard.generalPasteboard;
const png = pb.dataForType('public.png');
if (png && png.writeToFileAtomically('{png}', true)) {{ 'png:{png}' }}
else {{
  const tiff = pb.dataForType('public.tiff');
  if (tiff && tiff.writeToFileAtomically('{tiff}', true)) {{ 'tiff:{tiff}' }} else {{ '' }}
}}"#,
        png = png.display(),
        tiff = tiff.display()
    );
    let output = command_output("osascript", &["-l", "JavaScript", "-e", &script])?;
    let text = String::from_utf8(output).ok()?;
    match parse_probe(&text)? {
        PasteboardProbe::Image(path) => {
            if looks_like_image_file(&path) {
                Some(PasteboardProbe::Image(path))
            } else {
                let _ = std::fs::remove_file(&path);
                None
            }
        }
        other => Some(other),
    }
}

/// True when `path` names a readable file whose first bytes match its image extension.
///
/// The pasteboard file may live inside another app's container, where macOS may deny the read;
/// that has to be a "try the next candidate", not a broken attachment.
#[cfg(any(target_os = "macos", test))]
fn looks_like_image_file(path: &std::path::Path) -> bool {
    use std::io::Read;
    let Some(extension) = image_extension(path) else {
        return false;
    };
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut head = [0u8; 16];
    let read = match file.read(&mut head) {
        Ok(read) => read,
        Err(_) => return false,
    };
    looks_like_image(&head[..read], extension)
}

#[cfg(any(target_os = "macos", test))]
fn image_extension(path: &std::path::Path) -> Option<&'static str> {
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    match extension.as_str() {
        "png" => Some("png"),
        "tif" | "tiff" => Some("tiff"),
        "jpg" | "jpeg" => Some("jpg"),
        "gif" => Some("gif"),
        "webp" => Some("webp"),
        _ => None,
    }
}

fn temporary_image_path(extension: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    std::env::temp_dir().join(format!(
        "modu-clipboard-{}-{nanos}.{extension}",
        std::process::id()
    ))
}

/// Normalize file URLs and quote paths with spaces before they reach the
/// attachment lexer. A regular multiline text paste keeps its line breaks;
/// the event handler folds them into spaces just like bracketed paste does.
pub(crate) fn normalize_text(text: &str) -> String {
    text.lines()
        .map(|line| file_url_to_quoted_path(line.trim()).unwrap_or_else(|| line.to_string()))
        .collect::<Vec<_>>()
        .join("\n")
}

fn file_url_to_quoted_path(text: &str) -> Option<String> {
    Some(shell_quote(&file_url_to_path(text)?.display().to_string()))
}

/// Decode a `file://` URL (percent-encoded, optionally `localhost`) into a path.
fn file_url_to_path(text: &str) -> Option<PathBuf> {
    let encoded = text.strip_prefix("file://")?;
    let encoded = encoded.strip_prefix("localhost/").unwrap_or(encoded);
    Some(PathBuf::from(percent_decode(encoded)?))
}

fn shell_quote(path: &str) -> String {
    if !path.contains('\'') {
        return format!("'{path}'");
    }
    let mut out = String::with_capacity(path.len() + 8);
    for c in path.chars() {
        if c.is_whitespace()
            || matches!(
                c,
                '\\' | '"' | '\'' | '(' | ')' | '[' | ']' | '{' | '}' | '&' | ';'
            )
        {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn percent_decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let high = bytes.get(i + 1).and_then(|b| hex(*b))?;
            let low = bytes.get(i + 2).and_then(|b| hex(*b))?;
            out.push(high << 4 | low);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Write plain text to the system clipboard (`pbcopy` on macOS, `wl-copy`/`xclip`/`xsel`
/// on Linux, `clip` on Windows). Returns `true` on success.
pub fn write_text(text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    #[cfg(target_os = "macos")]
    {
        return pipe_to_command("pbcopy", &[], text);
    }
    #[cfg(target_os = "linux")]
    {
        return pipe_to_command("wl-copy", &[], text)
            || pipe_to_command("xclip", &["-selection", "clipboard"], text)
            || pipe_to_command("xsel", &["--clipboard", "--input"], text);
    }
    #[cfg(target_os = "windows")]
    {
        return pipe_to_command("clip", &[], text);
    }
    #[allow(unreachable_code)]
    false
}

/// Build an OSC 52 escape sequence for terminal-level clipboard copy (works over SSH).
pub fn osc52_sequence(text: &str) -> String {
    use base64::Engine as _;
    let encoded = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
    format!("\x1b]52;c;{encoded}\x07")
}

fn pipe_to_command(program: &str, args: &[&str], text: &str) -> bool {
    use std::io::Write as _;
    use std::process::{Command, Stdio};
    let Ok(mut child) = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(text.as_bytes());
    }
    child.wait().is_ok_and(|s| s.success())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    #[test]
    fn paste_shortcut_accepts_ctrl_cmd_and_meta() {
        for modifiers in [
            KeyModifiers::CONTROL,
            KeyModifiers::SUPER,
            KeyModifiers::META,
        ] {
            assert!(is_paste_shortcut(key(KeyCode::Char('v'), modifiers)));
        }
        assert!(is_paste_shortcut(key(
            KeyCode::Char('V'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        )));
        assert!(!is_paste_shortcut(key(
            KeyCode::Char('v'),
            KeyModifiers::NONE
        )));
        assert!(!is_paste_shortcut(key(
            KeyCode::Char('c'),
            KeyModifiers::CONTROL
        )));
    }

    #[test]
    fn file_urls_are_decoded_and_quoted_for_the_attachment_lexer() {
        let normalized = normalize_text("file:///tmp/Auto%20Company/README.md");
        assert_eq!(normalized, "'/tmp/Auto Company/README.md'");
        let (shown, items) =
            crate::attach::shorthand(&normalized, &mut crate::attach::ImageLabels::default());
        assert_eq!(shown, "[README.md]");
        assert_eq!(items[0].path, "/tmp/Auto Company/README.md");
        assert_eq!(
            file_url_to_quoted_path("file:///tmp/Auto%20Company/README.md"),
            Some("'/tmp/Auto Company/README.md'".into()),
        );
    }

    #[test]
    fn ordinary_text_is_not_changed_by_clipboard_normalization() {
        assert_eq!(
            normalize_text("hello world\nsecond line"),
            "hello world\nsecond line"
        );
    }

    /// Live-pasteboard check, opt-in: `cargo test -p modu-tui --lib -- --ignored live_pasteboard`.
    ///
    /// It needs a real clipboard, so it must never decide whether the suite passes. Run it after
    /// putting a screenshot on the clipboard (WeChat's own capture is the case this exists for);
    /// it prints the wall time of the whole read, which is what the paste shortcut used to spend
    /// inside the event loop.
    #[test]
    #[ignore = "requires a real clipboard image; run explicitly with --ignored"]
    fn live_pasteboard_image_is_read() {
        let started = std::time::Instant::now();
        let read = read_for_paste();
        let elapsed = started.elapsed();
        let read =
            read.expect("no payload on the pasteboard: put a screenshot on the clipboard first");
        // The payload reaches the attachment lexer shell-quoted (a Finder name can contain
        // spaces); strip the quotes here, exactly as the lexer does, before opening the file.
        let path = read.trim().trim_matches('\'').to_string();
        let head = std::fs::read(&path).expect("materialised clipboard payload");
        assert!(
            head.starts_with(b"\x89PNG\r\n\x1a\n")
                || head.starts_with(b"II*\0")
                || head.starts_with(b"MM\0*")
                || head.starts_with(b"\xff\xd8\xff"),
            "{read} does not look like an image"
        );
        println!(
            "clipboard payload -> {read} ({} bytes, {:.0}ms for the whole read)",
            head.len(),
            elapsed.as_secs_f64() * 1000.0
        );
    }

    #[test]
    fn probe_output_selects_the_flavors_it_recognises() {
        assert_eq!(
            parse_probe("file:/tmp/shot.png\n"),
            Some(PasteboardProbe::File(PathBuf::from("/tmp/shot.png")))
        );
        assert_eq!(
            parse_probe("png:/var/folders/x/T/modu-clipboard-1-2.png"),
            Some(PasteboardProbe::Image(PathBuf::from(
                "/var/folders/x/T/modu-clipboard-1-2.png"
            )))
        );
        // An empty or malformed answer must be "no payload", never an empty attachment.
        assert_eq!(parse_probe(""), None);
        assert_eq!(parse_probe("\n"), None);
        assert_eq!(parse_probe("ok"), None);
        assert_eq!(parse_probe("png:"), None);
        assert_eq!(parse_probe("unknown:/tmp/x"), None);
    }

    #[test]
    fn probe_attachments_are_quoted_for_paths_with_spaces() {
        assert_eq!(
            PasteboardProbe::File(PathBuf::from("/tmp/Auto Company/shot.png")).into_attachment(),
            "'/tmp/Auto Company/shot.png'"
        );
        assert_eq!(
            PasteboardProbe::Image(PathBuf::from("/var/folders/T/shot.png")).into_attachment(),
            "'/var/folders/T/shot.png'"
        );
    }

    #[test]
    fn image_signatures_are_checked_before_creating_an_attachment() {
        assert!(looks_like_image(b"\x89PNG\r\n\x1a\nrest", "png"));
        assert!(looks_like_image(b"RIFF1234WEBPrest", "webp"));
        assert!(!looks_like_image(b"not an image", "png"));
    }

    #[test]
    fn pasteboard_image_files_need_both_extension_and_signature() {
        let dir = std::env::temp_dir();
        let stamp = std::process::id();
        let png = dir.join(format!("modu-clipboard-test-{stamp}.PNG"));
        std::fs::write(&png, b"\x89PNG\r\n\x1a\nrest").unwrap();
        assert!(
            looks_like_image_file(&png),
            "extension match is case-insensitive"
        );
        assert_eq!(image_extension(&png), Some("png"));

        // An extension that promises an image must not be enough: WeChat's temp files and any
        // renamed file would otherwise attach as an empty/broken chip.
        let lying = dir.join(format!("modu-clipboard-test-lying-{stamp}.png"));
        std::fs::write(&lying, b"not an image").unwrap();
        assert!(!looks_like_image_file(&lying));

        let text = dir.join(format!("modu-clipboard-test-{stamp}.txt"));
        std::fs::write(&text, b"\x89PNG\r\n\x1a\nrest").unwrap();
        assert!(!looks_like_image_file(&text), "unknown extension");
        assert!(!looks_like_image_file(&dir), "a directory is not an image");
        assert!(!looks_like_image_file(
            &dir.join(format!("modu-clipboard-test-missing-{stamp}.png"))
        ));

        let _ = std::fs::remove_file(&png);
        let _ = std::fs::remove_file(&lying);
        let _ = std::fs::remove_file(&text);
    }

    #[test]
    fn image_extensions_cover_the_formats_the_pasteboard_can_hand_over() {
        for (name, expected) in [
            ("a.png", Some("png")),
            ("a.TIF", Some("tiff")),
            ("a.tiff", Some("tiff")),
            ("a.jpeg", Some("jpg")),
            ("a.gif", Some("gif")),
            ("a.webp", Some("webp")),
            ("a.heic", None),
            ("noextension", None),
        ] {
            assert_eq!(
                image_extension(&std::path::PathBuf::from(name)),
                expected,
                "{name}"
            );
        }
    }
}
