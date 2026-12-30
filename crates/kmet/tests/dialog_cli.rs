use std::{
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixListener,
    process::{Command, Stdio},
    time::Duration,
};

#[test]
fn dialog_cli_passes_one_request_and_reply() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("dialog.sock");
    let listener = UnixListener::bind(&path)?;
    let request = r#"{"type":"flashcard","front":"Capital of France?","back":"Paris"}"#;
    let token = ante_protocol_shape::Id::op().to_string();
    let mut child = Command::new("bash")
        .args([
            "-c",
            "printf '%s' \"$1\" | \"$2\" dialog",
            "bash",
            request,
            env!("CARGO_BIN_EXE_kmet"),
        ])
        .env("KMET_DIALOG_SOCKET", &path)
        .env("KMET_DIALOG_CALL", &token)
        .stdout(Stdio::piped())
        .spawn()?;
    listener.set_nonblocking(true)?;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(err)
                if err.kind() == std::io::ErrorKind::WouldBlock
                    && std::time::Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(err.into());
            }
        }
    };
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    let mut line = String::new();
    let mut reader = BufReader::new(&mut stream);
    reader.read_line(&mut line)?;
    assert_eq!(line.trim_end(), token);
    line.clear();
    reader.read_line(&mut line)?;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&line)?,
        serde_json::from_str::<serde_json::Value>(request)?
    );
    stream.write_all(b"{\"status\":\"rated\",\"rating\":\"good\"}\n")?;
    drop(stream);
    let output = child.wait_with_output()?;
    assert!(output.status.success());
    assert_eq!(
        output.stdout,
        b"{\"status\":\"rated\",\"rating\":\"good\"}\n"
    );
    Ok(())
}

#[test]
fn dialog_cli_reports_unavailable_ui_without_reading_stdin() -> anyhow::Result<()> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_kmet"))
        .arg("dialog")
        .env_remove("KMET_DIALOG_SOCKET")
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        if child.try_wait()?.is_some() {
            break;
        }
        if std::time::Instant::now() >= deadline {
            child.kill()?;
            child.wait()?;
            anyhow::bail!("dialog CLI waited for stdin");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let output = child.wait_with_output()?;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("no live Kmet dialog"));
    Ok(())
}
