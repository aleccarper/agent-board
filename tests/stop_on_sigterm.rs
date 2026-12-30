use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[test]
fn the_server_exits_cleanly_when_told_to_stop() {
    let dir = std::env::temp_dir().join(format!("agent-board-stop-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut server = Command::new(env!("CARGO_BIN_EXE_board"))
        .args(["serve", "--host", "127.0.0.1", "--port", "0"])
        .env("AGENT_BOARD_DB", dir.join("board.db"))
        .env_remove("AGENT_BOARD_S3_ENDPOINT")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    // The first line is printed once the server is listening.
    let mut out = BufReader::new(server.stdout.take().unwrap());
    out.read_line(&mut String::new()).unwrap();
    std::thread::sleep(Duration::from_millis(300));

    // SAFETY: signals the child started above, which has not been waited for yet.
    unsafe { libc::kill(server.id() as libc::pid_t, libc::SIGTERM) };
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = server.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            server.kill().unwrap();
            server.wait().unwrap();
            panic!("the server was still running 5 seconds after SIGTERM");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(status.code(), Some(0));
    std::fs::remove_dir_all(&dir).unwrap();
}
