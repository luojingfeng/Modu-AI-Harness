//! Read-only manual diff check: cargo run --no-default-features --example diff_probe -- /repo [filename]
use modu_app::diff::{load_changes, load_diff};
use std::path::PathBuf;
fn main() -> Result<(), String> {
    let root = PathBuf::from(std::env::args().nth(1).ok_or("expected repository path")?);
    let selected = std::env::args().nth(2);
    let changes = load_changes(&root)?;
    println!(
        "repository: {} · {} changes",
        changes.root.display(),
        changes.files.len()
    );
    for file in changes.files {
        println!("{} {} {}", file.area.label(), file.status, file.path);
        if selected.as_deref().is_some_and(|p| p == file.path) {
            let doc = load_diff(&changes.root, &file, true)?;
            println!(
                "complete context: +{} -{}; binary={}; notice={:?}",
                doc.additions, doc.deletions, doc.binary, doc.notice
            );
            for line in doc.lines {
                println!(
                    "{:>6} {:>6} {:?} {}",
                    line.old_line.map(|n| n.to_string()).unwrap_or_default(),
                    line.new_line.map(|n| n.to_string()).unwrap_or_default(),
                    line.kind,
                    line.text
                );
            }
        }
    }
    Ok(())
}
