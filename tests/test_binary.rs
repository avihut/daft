//! What only the built binary shows: how it exits, and what it starts.
#![cfg(unix)]

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

/// `program` with nothing inherited from the caller: `home` is the only place
/// it can find or write daft state, and no CI variable turns the background
/// tasks off.
fn isolated(program: impl AsRef<std::ffi::OsStr>, home: &Path) -> Command {
    let mut cmd = Command::new(program);
    cmd.env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", home)
        .env("DAFT_CONFIG_DIR", home.join("config"))
        .env("DAFT_DATA_DIR", home.join("data"))
        .env("DAFT_STATE_DIR", home.join("state"))
        // Would reach the network.
        .env("DAFT_NO_UPDATE_CHECK", "1")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@test.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@test.com")
        .stdin(Stdio::null());
    cmd
}

/// `daft list | head -1`: the reader leaving is not a crash.
#[test]
fn a_closed_pipe_ends_daft_quietly() {
    let home = TempDir::new().unwrap();
    for arg in ["--version", "--help"] {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let out = isolated(env!("CARGO_BIN_EXE_daft"), home.path())
            .arg(arg)
            .env("DAFT_NO_LOG_CLEAN", "1")
            .env("DAFT_NO_TRUST_PRUNE", "1")
            .stdout(writer)
            .stderr(Stdio::piped())
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(141), "{arg}: {:?}", out.status);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!stderr.contains("panicked"), "{arg}: {stderr}");
    }
}

/// The background tasks are started from whatever name daft was run under.
/// Started as `daft-start`, `__clean-logs` was taken for a branch to create.
#[test]
fn background_tasks_started_through_a_symlink_run_as_daft() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let daft_start = tmp.path().join("daft-start");
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_daft"), &daft_start).unwrap();

    let run = |mut cmd: Command| {
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let git = |args: &[&str]| {
        let mut cmd = isolated("git", tmp.path());
        cmd.arg("-C").arg(&repo).args(args);
        run(cmd)
    };
    std::fs::create_dir(&repo).unwrap();
    git(&["init", "-q", "-b", "main"]);
    git(&["commit", "-q", "--allow-empty", "-m", "init"]);

    let mut start = isolated(&daft_start, tmp.path());
    start.arg("feature").current_dir(&repo);
    run(start);

    // Each task writes its stamp when it is done, and nothing else does.
    let deadline = Instant::now() + Duration::from_secs(30);
    for stamp in ["log-clean.json", "trust-prune.json"] {
        let path = tmp.path().join("config").join(stamp);
        while !path.exists() {
            assert!(Instant::now() < deadline, "{stamp} was never written");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    assert_eq!(
        git(&["for-each-ref", "--format=%(refname:short)", "refs/heads"]),
        "feature\nmain\n"
    );
}
