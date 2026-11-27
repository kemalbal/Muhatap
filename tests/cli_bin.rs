//! The console companion binary: exit codes and output through a real process.

use std::process::Command;

fn cli(home: &std::path::Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_muhatap-cli"))
        .args(args)
        .env("MUHATAP_HOME", home)
        .output()
        .expect("running muhatap-cli")
}

#[test]
fn help_exits_zero_and_lists_verbs() {
    let home = tempfile::tempdir().unwrap();
    for args in [&["help"][..], &[][..]] {
        let out = cli(home.path(), args);
        assert_eq!(out.status.code(), Some(0));
        let text = String::from_utf8_lossy(&out.stdout);
        for verb in ["find", "list", "show", "note"] {
            assert!(text.contains(verb), "help lacks {verb}: {text}");
        }
    }
}

#[test]
fn find_without_a_match_exits_two() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("config.toml"), "").unwrap();
    std::fs::write(home.path().join("contacts.csv"), "name,phone\nAda Example,+15550100\n").unwrap();
    let out = cli(home.path(), &["find", "nobody"]);
    assert_eq!(out.status.code(), Some(2), "{}", String::from_utf8_lossy(&out.stderr));
}
