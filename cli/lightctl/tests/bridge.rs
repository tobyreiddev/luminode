use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::process::Command;
use std::time::Duration;

fn cli() -> Command {
    Command::new(env!("CARGO_BIN_EXE_lightctl"))
}

#[test]
fn wrapped_commands_keep_arguments_out_of_both_events_and_preserve_exit_code() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let socket = dir.path().join("test.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let mut child = cli()
        .env("LIGHTCTL_SOCK", &socket)
        .args(["run", "--", "/bin/sh", "-c", "exit 42", "private-argument"])
        .spawn()
        .unwrap();
    listener.set_nonblocking(true).unwrap();
    let started = std::time::Instant::now();
    for expected in ["run_started", "run_failed"] {
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        && started.elapsed() < Duration::from_secs(5) =>
                {
                    std::thread::sleep(Duration::from_millis(5))
                }
                Err(e) => panic!("missing {expected} event: {e}"),
            }
        };
        // macOS can inherit O_NONBLOCK from the listener. The accepted
        // stream needs a blocking read with a timeout while the CLI writes.
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut line = String::new();
        BufReader::new(&stream).read_line(&mut line).unwrap();
        stream.write_all(b"ok\n").unwrap();
        let event: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(event["type"], expected);
        assert_eq!(event["payload"]["command"], "sh");
        assert!(!line.contains("private-argument"));
    }
    assert_eq!(child.wait().unwrap().code(), Some(42));
}

#[test]
fn progress_requires_a_finite_percentage() {
    for invalid in ["NaN", "inf", "-1", "100.1"] {
        let output = cli().args(["progress", invalid]).output().unwrap();
        assert_eq!(output.status.code(), Some(2));
    }
}

#[test]
fn offline_app_does_not_break_a_script() {
    let dir = tempfile::tempdir().unwrap();
    let status = cli()
        .env("LIGHTCTL_SOCK", dir.path().join("missing"))
        .args(["run", "/bin/sh", "-c", "exit 17"])
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(17));
}
