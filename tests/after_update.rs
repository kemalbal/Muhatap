//! The start right after an update, through the real `muhatap` process: a failure ends it at once with an error code
//! instead of waiting on the blocking error box, so the previous version that watches the start can put itself back
//! (update-release.1). A box would keep the process open, and this test would time out.

use std::path::PathBuf;
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

/// Long enough for a debug build on a busy machine; the quiet exit only applies within 15 s of the start anyway.
const LIMIT: Duration = Duration::from_secs(20);

/// The exe in a scratch folder: after an update it writes its update marker next to itself, which must not land in
/// target/. A hard link where it can be made (same drive), else a copy.
fn scratch_exe(dir: &std::path::Path) -> PathBuf {
    let exe = dir.join(format!("muhatap{}", std::env::consts::EXE_SUFFIX));
    if std::fs::hard_link(env!("CARGO_BIN_EXE_muhatap"), &exe).is_err() {
        std::fs::copy(env!("CARGO_BIN_EXE_muhatap"), &exe).expect("copying muhatap");
    }
    exe
}

fn wait_with_limit(child: &mut std::process::Child) -> Option<ExitStatus> {
    let end = Instant::now() + LIMIT;
    while Instant::now() < end {
        if let Some(status) = child.try_wait().expect("watching muhatap") {
            return Some(status);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    None
}

#[test]
fn a_broken_start_after_an_update_exits_with_an_error_and_no_box() {
    let scratch = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let exe = scratch_exe(scratch.path());
    let home = scratch.path().join("home");
    std::fs::create_dir(&home).unwrap();
    std::fs::write(home.join("config.toml"), "this is = not [toml").unwrap();

    // This test process stands in for the previous version: it started the new one and is still there to watch it.
    let mut child = Command::new(&exe)
        .args(["--after-update", &std::process::id().to_string()])
        .env("MUHATAP_HOME", &home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("starting muhatap");
    let Some(status) = wait_with_limit(&mut child) else {
        let _ = child.kill();
        let _ = child.wait();
        panic!("muhatap still ran after {} s: the error box is blocking", LIMIT.as_secs());
    };

    assert!(!status.success(), "a failed start must end with an error code: {status}");
    let log = std::fs::read_to_string(home.join("logs").join("muhatap.log")).unwrap_or_default();
    assert!(log.contains("parsing"), "the cause is logged: {log}");
    assert!(log.contains("ending at once"), "the quiet exit is logged: {log}");
}
