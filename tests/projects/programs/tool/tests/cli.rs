use std::process::Command;
fn ask(name: &str) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_tool")).arg(name).output().unwrap();
    String::from_utf8(out.stdout).unwrap()
}
#[test]
fn greets() { assert_eq!(ask("you"), "hello you!\n"); }
#[test]
fn through_a_shell() {
    let out = Command::new("sh").arg("-c").arg(format!("{} me", env!("CARGO_BIN_EXE_tool"))).output().unwrap();
    assert_eq!(out.stdout, b"hello me!\n");
}
