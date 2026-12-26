#[cfg(target_os = "linux")]
#[test]
fn clipboard_image_reaches_the_page() {
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../../..");
    let output = std::process::Command::new("xvfb-run")
        .args(["-a", "dbus-run-session", "--", "node"])
        .arg(format!("{root}/.github/scripts/smoke-clipboard.mjs"))
        .arg(env!("CARGO_BIN_EXE_verre-desktop"))
        .output()
        .unwrap();
    println!("{}", String::from_utf8_lossy(&output.stdout));
    println!("{}", String::from_utf8_lossy(&output.stderr));
    assert!(output.status.success());
}
