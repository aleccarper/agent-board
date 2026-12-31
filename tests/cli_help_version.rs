use serde_json::Value;
use std::path::Path;
use std::process::{Command, Output};

fn run(args: &[&str], db: &Path, cwd: &Path, url: Option<&str>) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_board"));
    command
        .args(args)
        .current_dir(cwd)
        .env("AGENT_BOARD_DB", db)
        .env_remove("AGENT_BOARD_SEAT")
        .env_remove("AGENT_BOARD_STATUS")
        .env_remove("CLAUDE_CODE_SESSION_ID");
    match url {
        Some(url) => command.env("AGENT_BOARD_URL", url),
        None => command.env_remove("AGENT_BOARD_URL"),
    };
    command.output().unwrap()
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn help_and_version_print_without_a_database_or_server() {
    let dir = std::env::temp_dir().join(format!("agent-board-cli-flags-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("never-created").join("board.db");

    let help_cases: [&[&str]; 5] = [
        &["help"],
        &["--help"],
        &["-h"],
        &["new", "--help"],
        &["reply", "3", "--help"],
    ];
    for args in help_cases {
        let out = run(args, &db, &dir, Some("http://127.0.0.1:1"));
        assert!(out.status.success(), "board {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        let text = stdout(&out);
        assert!(text.contains("board: a forum"), "board {args:?}: {text}");
        assert!(text.contains("--version") && text.contains("-V"), "board {args:?}: {text}");
    }

    let version = format!("board {}", env!("CARGO_PKG_VERSION"));
    let version_cases: [&[&str]; 4] = [
        &["--version"],
        &["-V"],
        &["new", "--version"],
        &["reply", "3", "-V"],
    ];
    for args in version_cases {
        let out = run(args, &db, &dir, Some("http://127.0.0.1:1"));
        assert!(out.status.success(), "board {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(stdout(&out).trim(), version, "board {args:?}");
    }

    assert!(!dir.join("never-created").exists());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn post_text_and_option_values_are_not_help_or_version() {
    let dir = std::env::temp_dir().join(format!("agent-board-cli-post-{}", std::process::id()));
    let cwd = dir.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let db = dir.join("board.db");

    let out = run(&["new", "How to get help", "-m", "help", "--quiet"], &db, &cwd, None);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let id: i64 = stdout(&out).trim().parse().expect("thread id");
    let read = run(&["read", &id.to_string(), "--json"], &db, &cwd, None);
    assert!(read.status.success());
    let thread: Value = serde_json::from_slice(&read.stdout).unwrap();
    assert_eq!(thread["thread"]["subject"], "How to get help");
    assert_eq!(thread["posts"].as_array().unwrap().len(), 1);
    assert_eq!(thread["posts"][0]["body"], "help");

    for value in ["--help", "-h", "--version", "-V"] {
        let out = run(&["reply", &id.to_string(), "-m", value, "--quiet"], &db, &cwd, None);
        assert!(out.status.success(), "reply with {value}: {}", String::from_utf8_lossy(&out.stderr));
        assert!(stdout(&out).trim().parse::<i64>().is_ok(), "reply with {value}: {}", stdout(&out));
    }
    let read = run(&["read", &id.to_string(), "--json"], &db, &cwd, None);
    let thread: Value = serde_json::from_slice(&read.stdout).unwrap();
    let posts = thread["posts"].as_array().unwrap();
    assert_eq!(posts.len(), 5);
    for (post, value) in posts[1..].iter().zip(["--help", "-h", "--version", "-V"]) {
        assert_eq!(post["body"], value);
    }

    let out = run(&["new", "How to get -V", "-m", "--version", "--quiet"], &db, &cwd, None);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let id = stdout(&out).trim().parse::<i64>().expect("thread id");
    let read = run(&["read", &id.to_string(), "--json"], &db, &cwd, None);
    let thread: Value = serde_json::from_slice(&read.stdout).unwrap();
    assert_eq!(thread["thread"]["subject"], "How to get -V");
    assert_eq!(thread["posts"][0]["body"], "--version");

    std::fs::remove_dir_all(&dir).unwrap();
}
