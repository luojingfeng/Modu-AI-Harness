//! Bounded-memory line slices of large text files. Scan once for truthful line
//! counts and the whole-file freshness digest; retain only the selected bytes.
use super::*;
use sha2::{Digest, Sha256};
use std::io::Read;

const MAX_SCAN_BYTES: u64 = 256 * 1024 * 1024;

pub(super) fn run(
    call: &ToolCall,
    args: &serde_json::Value,
    ctx: &ToolContext,
    path: &Path,
) -> ToolOutcome {
    match read_slice(args, ctx, path) {
        Ok(content) => ToolOutcome::ok(call.id.clone(), content),
        Err(error) => ToolOutcome::error(call.id.clone(), error),
    }
}

fn read_slice(args: &serde_json::Value, ctx: &ToolContext, path: &Path) -> Result<String, String> {
    let limit = args.get("limit").and_then(|v| v.as_u64())
        .filter(|v| *v > 0)
        .ok_or("large text files require an explicit positive limit (line count); use offset/limit for a slice")?;
    let offset = args
        .get("offset")
        .and_then(|v| v.as_u64())
        .unwrap_or(1)
        .max(1);
    let end = offset.saturating_add(limit);
    let mut options = std::fs::File::options();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let mut file = options
        .open(path)
        .map_err(|e| format!("read failed: {e}"))?;
    let before = file.metadata().map_err(|e| format!("read failed: {e}"))?;
    if !before.is_file() {
        return Err("large text slices require a regular file".into());
    }
    if before.len() > MAX_SCAN_BYTES {
        return Err(
            "file exceeds the 256 MiB line-scan budget; use a targeted streaming command via Bash"
                .into(),
        );
    }
    let mut hash = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut selected = Vec::new();
    let mut prefix_only = false;
    let mut bytes_read = 0u64;
    let mut line = 1u64;
    let mut ends_in_newline = false;
    loop {
        let n = file
            .read(&mut buffer)
            .map_err(|e| format!("read failed: {e}"))?;
        if n == 0 {
            break;
        }
        if bytes_read + n as u64 > MAX_SCAN_BYTES {
            return Err("file exceeds the 256 MiB line-scan budget; use a targeted streaming command via Bash".into());
        }
        let binary_probe = (8192u64.saturating_sub(bytes_read) as usize).min(n);
        if buffer[..binary_probe].contains(&0) {
            return Err(format!(
                "{} looks like a binary file and cannot be read as text",
                path.display()
            ));
        }
        hash.update(&buffer[..n]);
        bytes_read += n as u64;
        for part in buffer[..n].split_inclusive(|b| *b == b'\n') {
            if line >= offset && line < end {
                let take = part.len().min(MAX_READ_BYTES as usize - selected.len());
                selected.extend_from_slice(&part[..take]);
                prefix_only |= take < part.len();
            }
            if part.ends_with(b"\n") {
                line += 1;
            }
        }
        ends_in_newline = buffer[n - 1] == b'\n';
    }
    let after = file.metadata().map_err(|e| format!("read failed: {e}"))?;
    if bytes_read != before.len()
        || before.len() != after.len()
        || before.modified().ok() != after.modified().ok()
    {
        return Err("file changed during Read; retry the slice before relying on it".into());
    }
    let total_lines = if bytes_read == 0 {
        0
    } else if ends_in_newline {
        line - 1
    } else {
        line
    };
    if offset > total_lines {
        return Err(format!(
            "starting line {offset} is past the end of the file ({total_lines} lines)"
        ));
    }
    // A byte cap must not manufacture a replacement character at a valid UTF-8 boundary.
    if prefix_only
        && let Err(error) = std::str::from_utf8(&selected)
        && error.error_len().is_none()
    {
        selected.truncate(error.valid_up_to());
    }
    let mut out = String::new();
    for (written, text) in String::from_utf8_lossy(&selected).lines().enumerate() {
        let _ = writeln!(out, "{:>6}\t{text}", offset + written as u64);
    }
    let last = (end - 1).min(total_lines);
    if last < total_lines {
        let _ = write!(out, "\n[selected lines {offset}–{last} of {total_lines}]");
    }
    if let Some(seen) = ctx.seen.as_ref() {
        seen.note_read_digest(path, &before, hash.finalize().into());
    }
    let (content, display_truncated) = ctx.truncation.apply(&out);
    let truncated = display_truncated || prefix_only;
    let prefix_receipt = if prefix_only {
        "\n[Read preview: selected_text_prefix_only=true; retained at most 8 MiB of selected source bytes before display truncation; the remainder of the selected text is omitted. Use a targeted JSON/streaming query for undisplayed fields.]"
    } else {
        ""
    };
    let syntax = if path.extension().and_then(|p| p.to_str()) == Some("json") {
        "\n[JSON syntax: not checked; size exceeds 1 MiB receipt budget]"
    } else {
        ""
    };
    Ok(format!(
        "{content}\n[Read receipt: total_lines={total_lines}; selected_lines={offset}..{last}; selection_reaches_eof={}; output_truncated={truncated}. Cite only displayed numbered source lines.]{syntax}{prefix_receipt}",
        last == total_lines
    ))
}
