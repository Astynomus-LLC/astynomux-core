use std::process::Command;

#[test]
fn daemon_rejects_a_misspelled_setting_instead_of_listening_with_defaults() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("daemon.toml");
    std::fs::write(&path, "scrollback_line = 3\n").unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_astynomux-core"))
        .arg("--config")
        .arg(&path)
        .output()
        .unwrap();
    let error = String::from_utf8(result.stderr).unwrap();
    assert!(!result.status.success());
    assert!(
        error.contains("daemon.toml") && error.contains("scrollback_line"),
        "{error}"
    );
    assert!(result.stdout.is_empty());
}
