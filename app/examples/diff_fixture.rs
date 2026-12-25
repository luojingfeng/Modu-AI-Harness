//! Creates and retains a disposable Git repository solely for native Diff visual QA.
//! Does not touch the current working directory or any existing repository.
use std::{fs, path::Path, process::Command};
fn git(root: &Path, args: &[&str]) -> Result<(), Box<dyn std::error::Error>> {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).into_owned().into());
    }
    Ok(())
}
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    let root = std::env::temp_dir().join(format!("modu-diff-ui-{}-{stamp}", std::process::id()));
    fs::create_dir(&root)?;
    fs::create_dir(root.join("src"))?;
    git(&root, &["init", "-q"])?;
    git(&root, &["config", "user.name", "Modu Visual QA"])?;
    git(&root, &["config", "user.email", "qa@invalid.test"])?;
    fs::write(
        root.join("src/main.rs"),
        "use std::time::Duration;\n\nfn main() {\n    let theme = \"dark\";\n    let refresh = Duration::from_millis(500);\n    println!(\"Modu · {theme}\");\n    start_workspace(refresh);\n}\n\nfn start_workspace(refresh: Duration) {\n    println!(\"refresh: {refresh:?}\");\n}\n",
    )?;
    fs::write(
        root.join("设计说明.md"),
        "# Modu 工作台\n\n默认显示深色主题。\n每次启动创建本地演示会话。\n\n## 交互\n\n左侧显示最近会话。\n右侧显示任务信息。\n",
    )?;
    fs::write(root.join("old-settings.toml"), "theme = 'dark'\n")?;
    fs::write(root.join("legacy.conf"), "demo=true\n")?;
    git(&root, &["add", "."])?;
    git(&root, &["commit", "-qm", "QA baseline"])?;
    fs::write(
        root.join("src/main.rs"),
        "use std::time::Duration;\n\nfn main() {\n    let theme = \"system\";\n    let refresh = Duration::from_millis(16);\n    println!(\"Modu · {theme}\");\n    start_workspace(refresh);\n}\n\nfn start_workspace(refresh: Duration) {\n    println!(\"native workspace ready: {refresh:?}\");\n}\n",
    )?;
    git(&root, &["add", "src/main.rs"])?;
    git(&root, &["mv", "old-settings.toml", "settings.toml"])?;
    fs::write(
        root.join("设计说明.md"),
        "# Modu 工作台\n\n默认跟随系统明暗主题。\n启动后连接真实的本地 Harness 服务。\n\n## 交互\n\n左侧显示最近会话与项目。\n右侧显示可折叠的任务信息。\n\n## 变更审阅\n\n支持文件选择、逐行差异与完整上下文。\n",
    )?;
    fs::remove_file(root.join("legacy.conf"))?;
    fs::write(
        root.join("新功能 checklist.md"),
        "# 交付检查\n\n- [x] 中文路径\n- [x] 完整上下文\n- [x] 明暗主题\n- [x] 只读变更审阅\n",
    )?;
    fs::write(root.join("preview.bin"), [0u8, 1, 2, 3])?;
    println!("{}", root.display());
    Ok(())
}
