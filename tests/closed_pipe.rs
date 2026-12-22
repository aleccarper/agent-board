use std::process::Command;

/// Runs `board` with an output nobody reads, and returns what it wrote to stderr.
fn stderr_with_closed_output(args: &[&str], db: &std::path::Path) -> String {
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let out = Command::new(env!("CARGO_BIN_EXE_board"))
        .args(args)
        .env("AGENT_BOARD_DB", db)
        .env_remove("AGENT_BOARD_URL")
        .env_remove("CLAUDE_CODE_SESSION_ID")
        .stdout(writer)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn a_reader_that_stops_early_is_not_an_error() {
    let dir = std::env::temp_dir().join(format!("agent-board-pipe-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("board.db");
    for args in [&["list"][..], &["--help"][..]] {
        assert_eq!(stderr_with_closed_output(args, &db), "", "board {args:?}");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}
