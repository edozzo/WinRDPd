use std::process::Command;

#[test]
fn prints_version_and_exits_successfully() {
    let output = Command::new(env!("CARGO_BIN_EXE_winrdpd"))
        .output()
        .expect("run winrdpd");
    assert!(output.status.success());
    assert_eq!(
        output.stdout,
        format!("winrdpd {}\n", env!("CARGO_PKG_VERSION")).as_bytes()
    );
    assert!(output.stderr.is_empty());
}
