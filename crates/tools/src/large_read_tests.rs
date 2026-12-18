fn large_text_fixture(c: &ToolContext) -> PathBuf {
    use std::io::Write;
    let path = c.cwd.join("large.json");
    let mut file = std::fs::File::create(&path).unwrap();
    let line = format!("{}\n", "x".repeat(4095));
    for _ in 0..2100 {
        file.write_all(line.as_bytes()).unwrap();
    }
    file.write_all("尾部\r\n末行".as_bytes()).unwrap();
    path
}

#[tokio::test]
async fn large_read_slices_reach_tail_with_correct_receipt() {
    let c = setup();
    large_text_fixture(&c);
    let r = Builtin::Read
        .execute(
            &call("Read", r#"{"path":"large.json","offset":2101,"limit":2}"#),
            &c,
        )
        .await;
    assert!(!r.is_error, "{}", r.content);
    assert!(r.content.contains("2101\t尾部\n"), "{}", r.content);
    assert!(r.content.contains("2102\t末行\n"));
    assert!(r.content.contains("total_lines=2102; selected_lines=2101..2102; selection_reaches_eof=true; output_truncated=false"));
    assert!(r.content.contains("JSON syntax: not checked"));
    assert!(!r.content.contains("JSON syntax: valid"));
}

#[tokio::test]
async fn large_read_slices_many_and_first_slice() {
    let c = setup();
    large_text_fixture(&c);
    let r = Builtin::ReadMany.execute(&call("ReadMany", r#"{"files":[{"path":"large.json","offset":1,"limit":1},{"path":"large.json","offset":2101,"limit":1}]}"#), &c).await;
    assert!(!r.is_error, "{}", r.content);
    assert!(
        r.content
            .contains("selected_lines=1..1; selection_reaches_eof=false")
    );
    assert!(
        r.content
            .contains("selected_lines=2101..2101; selection_reaches_eof=false")
    );
    assert!(r.content.contains("尾部"));
}

#[tokio::test]
async fn large_read_slices_keep_whole_file_freshness() {
    use std::io::{Seek, SeekFrom, Write};
    let mut c = setup();
    c.seen = Some(Arc::new(crate::seen::Seen::new()));
    let p = large_text_fixture(&c);
    let m = std::fs::metadata(&p).unwrap().modified().unwrap();
    let r = Builtin::Read
        .execute(
            &call("Read", r#"{"path":"large.json","offset":2101,"limit":1}"#),
            &c,
        )
        .await;
    assert!(!r.is_error, "{}", r.content);
    assert!(c.seen.as_ref().unwrap().is_current(&p));
    let mut f = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
    f.seek(SeekFrom::Start(0)).unwrap();
    f.write_all(b"z").unwrap();
    f.set_times(std::fs::FileTimes::new().set_modified(m))
        .unwrap();
    assert!(c.seen.as_ref().unwrap().changed_since_seen(&p));
    let w = Builtin::Write
        .execute(
            &call("Write", r#"{"path":"large.json","content":"clobber"}"#),
            &c,
        )
        .await;
    assert!(w.is_error, "{}", w.content);
    assert!(std::fs::metadata(&p).unwrap().len() > MAX_READ_BYTES);
}

#[tokio::test]
async fn large_read_slices_bounds_are_explicit_and_do_not_mark_seen() {
    let c = setup().with_seen(Arc::new(crate::seen::Seen::new()));
    let p = large_text_fixture(&c);
    for args in [
        r#"{"path":"large.json"}"#,
        r#"{"path":"large.json","limit":0}"#,
        r#"{"path":"large.json","offset":2103,"limit":1}"#,
        r#"{"path":"large.json","offset":18446744073709551615,"limit":1}"#,
    ] {
        let r = Builtin::Read.execute(&call("Read", args), &c).await;
        assert!(r.is_error, "{}", r.content);
        assert!(!c.seen.as_ref().unwrap().is_current(&p));
    }
    let f = std::fs::File::create(c.cwd.join("oversized.txt")).unwrap();
    f.set_len(256 * 1024 * 1024 + 1).unwrap();
    let r = Builtin::Read
        .execute(&call("Read", r#"{"path":"oversized.txt","limit":1}"#), &c)
        .await;
    assert!(r.is_error && r.content.contains("256 MiB"), "{}", r.content);
}

#[tokio::test]
async fn large_read_slices_skip_oversized_line_but_bound_selected_bytes() {
    use std::io::Write;
    let c = setup();
    let mut f = std::fs::File::create(c.cwd.join("long.txt")).unwrap();
    let chunk = [b'x'; 65536];
    for _ in 0..129 {
        f.write_all(&chunk).unwrap();
    }
    f.write_all(b"\nend\n").unwrap();
    drop(f);
    let r = Builtin::Read
        .execute(
            &call("Read", r#"{"path":"long.txt","offset":2,"limit":1}"#),
            &c,
        )
        .await;
    assert!(!r.is_error, "{}", r.content);
    assert!(r.content.contains("2\tend\n"));
    assert!(r.content.contains("total_lines=2"));
    let r = Builtin::Read
        .execute(&call("Read", r#"{"path":"long.txt","limit":1}"#), &c)
        .await;
    assert!(!r.is_error, "{}", r.content);
    assert!(r.content.contains("output_truncated=true"));
    assert!(r.content.contains("selected_text_prefix_only=true"));
}

#[tokio::test]
async fn large_read_slices_keep_binary_and_image_guards() {
    use std::io::{Seek, SeekFrom, Write};
    let c = setup();
    let p = large_text_fixture(&c);
    let mut f = std::fs::OpenOptions::new().write(true).open(p).unwrap();
    f.seek(SeekFrom::Start(5000)).unwrap();
    f.write_all(&[0]).unwrap();
    drop(f);
    let r = Builtin::Read
        .execute(
            &call("Read", r#"{"path":"large.json","offset":2101,"limit":1}"#),
            &c,
        )
        .await;
    assert!(r.is_error && r.content.contains("binary"), "{}", r.content);
    let mut f = std::fs::File::create(c.cwd.join("image.png")).unwrap();
    f.write_all(&png_1x1()).unwrap();
    f.set_len(MAX_READ_BYTES + 1).unwrap();
    drop(f);
    let r = Builtin::Read
        .execute(&call("Read", r#"{"path":"image.png","limit":1}"#), &c)
        .await;
    assert!(
        r.is_error && r.images.is_empty() && r.content.contains("too large"),
        "{}",
        r.content
    );
}

#[tokio::test]
async fn large_read_slices_receipt_distinguishes_output_truncation() {
    let mut c = setup();
    large_text_fixture(&c);
    c.truncation = TruncationPolicy {
        head_bytes: 32,
        tail_bytes: 16,
    };
    let r = Builtin::Read
        .execute(
            &call("Read", r#"{"path":"large.json","offset":2100,"limit":3}"#),
            &c,
        )
        .await;
    assert!(!r.is_error, "{}", r.content);
    assert!(
        r.content
            .contains("selection_reaches_eof=true; output_truncated=true"),
        "{}",
        r.content
    );
}

#[tokio::test]
async fn large_read_slices_minified_index_preview_is_bounded() {
    use std::io::Write;
    let c = setup();
    let mut f = std::fs::File::create(c.cwd.join("index.json")).unwrap();
    f.write_all(b"{\"rows\":[").unwrap();
    f.write_all("\"结构\",".repeat(1_000_000).as_bytes())
        .unwrap();
    f.write_all(b"null]}").unwrap();
    drop(f);
    let r = Builtin::Read
        .execute(
            &call("Read", r#"{"path":"index.json","offset":1,"limit":60}"#),
            &c,
        )
        .await;
    assert!(!r.is_error, "{}", r.content);
    assert!(
        r.content.contains(
            "total_lines=1; selected_lines=1..1; selection_reaches_eof=true; output_truncated=true"
        ),
        "{}",
        r.content
    );
    assert!(r.content.contains("selected_text_prefix_only=true"));
    assert!(r.content.len() < 14 * 1024, "output must stay bounded");
    assert!(
        !r.content.contains('\u{fffd}'),
        "do not split a valid UTF-8 character"
    );
}

#[cfg(unix)]
#[test]
fn large_read_header_does_not_block_on_fifo() {
    if let Some(path) = std::env::var_os("MODU_LARGE_READ_FIFO_TEST") {
        assert!(read_header(Path::new(&path)).is_empty());
        return;
    }
    let c = setup();
    let fifo = c.cwd.join("pipe");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "builtin::tests::large_read_header_does_not_block_on_fifo",
            "--nocapture",
        ])
        .env("MODU_LARGE_READ_FIFO_TEST", &fifo)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let start = std::time::Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(status.success());
            break;
        }
        if start.elapsed() > std::time::Duration::from_secs(2) {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("header open blocked on FIFO");
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[tokio::test]
async fn large_read_slices_utf8_and_crlf_cross_chunk_boundaries() {
    use std::io::Write;
    let c = setup();
    let mut f = std::fs::File::create(c.cwd.join("utf8.txt")).unwrap();
    f.write_all("x".repeat(65535).as_bytes()).unwrap();
    f.write_all("结构\r\nnext\r\n".as_bytes()).unwrap();
    f.write_all("padding\n".repeat(1_100_000).as_bytes())
        .unwrap();
    drop(f);
    let r = Builtin::Read
        .execute(&call("Read", r#"{"path":"utf8.txt","limit":2}"#), &c)
        .await;
    assert!(!r.is_error, "{}", r.content);
    assert!(r.content.contains("结构\n     2\tnext\n"), "{}", r.content);
    assert!(!r.content.contains('\u{fffd}'));
    assert!(
        r.content
            .contains("total_lines=1100002; selected_lines=1..2")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn large_read_slices_public_read_refuses_non_regular_file() {
    let c = setup();
    let fifo = c.cwd.join("fifo");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    let r = Builtin::Read
        .execute(&call("Read", r#"{"path":"fifo","limit":1}"#), &c)
        .await;
    assert!(
        r.is_error && r.content.contains("regular file"),
        "{}",
        r.content
    );
}
