//! Where ivcli keeps conversations, by what it's told.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const CHAT: &str = r#"
export { profile chat "patch:chat" }
patch chat {
    hook start {
        param message "string"
        out "say"
    }
    render say {
        field text "{{message}}"
        out "reply"
    }
    terminal reply { param text "string" }
}
"#;

/// Returns a directory with [`CHAT`], and `runner` to run it.
#[track_caller]
fn project(name: &str, runner: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ivcli-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("iv.kdl"), CHAT).unwrap();
    std::fs::write(dir.join("runner.kdl"), runner).unwrap();
    dir
}

/// Calls `chat` in a new session, with its state in `state`.
#[track_caller]
fn call(dir: &Path, options: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_ivcli"))
        .current_dir(dir)
        .env_remove("DATABASE_URL")
        .env("IV_STATE_DIR", dir.join("state"))
        .args(options)
        .args(["call", "chat", "--new-session", r#"{"message":"hi"}"#])
        .output()
        .unwrap()
}

#[track_caller]
fn succeeds(output: &Output) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
}

#[test]
fn test_defaults_to_a_file_in_ivs_state() {
    let dir = project("default", "");
    succeeds(&call(&dir, &[]));
    assert!(dir.join("state/iv.db").exists());
}

#[test]
fn test_memory_keeps_no_file() {
    let dir = project("memory", "");
    succeeds(&call(&dir, &["--memory"]));
    assert!(!dir.join("state").exists());
}

#[test]
fn test_a_runners_file_is_beside_it() {
    let dir = project("runner", r#"database_url "sqlite:own.db""#);
    succeeds(&call(&dir, &[]));
    assert!(dir.join("own.db").exists());
    assert!(!dir.join("state").exists());

    succeeds(&call(&dir, &["--database-url", "sqlite:typed.db"]));
    assert!(dir.join("typed.db").exists());
}

#[test]
fn test_a_runners_postgres_is_used() {
    // Nothing listens there.
    let dir = project("postgres", r#"database_url "postgres://iv@127.0.0.1:1/iv""#);
    let output = call(&dir, &[]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("connecting to postgres"), "{stderr}");
    assert!(!dir.join("state").exists());
}
