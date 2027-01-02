#[test]
fn without_environment() {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_clears")).env_clear().output().unwrap();
    assert_eq!(out.stdout, b"bare\n");
}
