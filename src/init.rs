//! `cargo faster init`: tells coding agents that work on a project about this
//! tool. They have never seen it, and use plain cargo out of habit.
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::Command;

const START: &str = "<!-- cargo-faster start -->";
const END: &str = "<!-- cargo-faster end -->";
const HOOK: &str = "if command -v cargo-faster >/dev/null; then cargo-faster __hook; fi";
const GUIDE: &str = "\
## Checking and testing Rust code

This project uses `cargo faster`, which gives the same answers as cargo but compiles
only what was edited. If `cargo faster --version` fails, it is not installed here: use
plain cargo.

- After an edit: `cargo faster check` instead of `cargo check` or `cargo build`. It
  covers the tests too.
- To run tests: `cargo faster test` with the options of `cargo test`, for example
  `cargo faster test -p some_crate --lib some_filter`. It also shows compile errors, so
  there is no need for a check before it.
- Read the last line that starts with `faster:`. It says what happened.
- Keep the options and the directory the same from run to run. Each new combination
  of `-p`, `--lib`, `--test`, `--features` and so on starts with a slow full build. The
  test filter may change freely.
- The first run compiles everything and can take minutes: give it a long timeout.
  Later ones usually take a second or less, plus the time that the tests run.
- `full build needed` or `full check needed` is normal and no error in the code.
- If it stops with `faster: error`, the code is not to blame: use plain cargo that time.
- When all is done, run plain `cargo check` and the relevant `cargo test` once. Only
  these find unused code and run documentation tests.
";

pub fn init(args: Vec<String>) -> Result<i32> {
    let remove = args.iter().any(|a| a == "--remove");
    ensure!(args.iter().all(|a| a == "--remove"), "usage: cargo faster init [--remove]");
    let out = Command::new("cargo").args(["locate-project", "--workspace", "--message-format=plain"]).output()?;
    ensure!(out.status.success(), "no Cargo.toml here: run this inside of a Rust project");
    let manifest = PathBuf::from(String::from_utf8(out.stdout)?.trim());
    let root = manifest.parent().context("no project directory")?;

    let mut done: Vec<PathBuf> = Vec::new();
    for name in ["AGENTS.md", "CLAUDE.md"] {
        let p = root.join(name);
        // One may be a link to the other, or include it.
        let real = p.canonicalize().unwrap_or(p.clone());
        if done.contains(&real) {
            continue;
        }
        let old = read(&p)?;
        let includes = name == "CLAUDE.md" && old.lines().any(|l| l.trim() == "@AGENTS.md");
        let new = with_guide(&old, !remove && !includes);
        write(&p, &old, &new)?;
        done.push(real);
    }
    let p = root.join(".claude/settings.json");
    let old = read(&p)?;
    let mut v: Value = if old.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str(&old).with_context(|| format!("{} is not valid JSON", p.display()))?
    };
    if set_hook(&mut v, !remove).with_context(|| format!("{} has an unexpected form", p.display()))? {
        let new = if v == json!({}) { String::new() } else { serde_json::to_string_pretty(&v)? + "\n" };
        write(&p, &old, &new)?;
    }
    println!("{}", if remove { "Done. Agents are no longer told about cargo-faster." } else {
        "Done. Agents that work here now know about cargo-faster. `cargo faster init --remove` undoes this."
    });
    Ok(0)
}

fn read(p: &Path) -> Result<String> {
    match std::fs::read_to_string(p) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        r => r.with_context(|| p.display().to_string()),
    }
}

/// Files that would be left empty are removed.
fn write(p: &Path, old: &str, new: &str) -> Result<()> {
    if old == new {
        return Ok(());
    }
    if new.trim().is_empty() {
        std::fs::remove_file(p)?;
        println!("removed {}", p.display());
    } else {
        std::fs::create_dir_all(p.parent().unwrap())?;
        std::fs::write(p, new).with_context(|| p.display().to_string())?;
        println!("{} {}", if old.is_empty() { "created" } else { "updated" }, p.display());
    }
    Ok(())
}

/// Puts the guide into a file, in place of an earlier one, or takes it out.
fn with_guide(old: &str, wanted: bool) -> String {
    let (before, after) = match old.split_once(START) {
        Some((a, rest)) => match rest.split_once(END) {
            Some((_, b)) => (a, b),
            None => return old.to_string(),
        },
        None => (old, ""),
    };
    let (before, after) = (before.trim_end(), after.trim_start());
    let guide = if wanted { format!("{START}\n{GUIDE}{END}") } else { String::new() };
    let all: Vec<&str> = [before, &guide, after.trim_end()].into_iter().filter(|p| !p.is_empty()).collect();
    if !wanted && !old.contains(START) {
        return old.to_string();
    }
    if all.is_empty() { String::new() } else { all.join("\n\n") + "\n" }
}

/// Adds or removes the reminder. Tells whether anything changed.
fn set_hook(v: &mut Value, wanted: bool) -> Option<bool> {
    let is_ours = |e: &Value| e["hooks"][0]["command"].as_str().is_some_and(|c| c.contains("cargo-faster __hook"));
    if !wanted && v["hooks"]["PreToolUse"].is_null() {
        return v.as_object().map(|_| false);
    }
    let root = v.as_object_mut()?;
    let hooks = root.entry("hooks").or_insert(json!({})).as_object_mut()?;
    let list = hooks.entry("PreToolUse").or_insert(json!([])).as_array_mut()?;
    if list.iter().any(is_ours) == wanted {
        return Some(false);
    }
    if wanted {
        list.push(json!({ "matcher": "Bash", "hooks": [{ "type": "command", "command": HOOK }] }));
        return Some(true);
    }
    list.retain(|e| !is_ours(e));
    if list.is_empty() {
        hooks.shift_remove("PreToolUse");
    }
    if hooks.is_empty() {
        root.shift_remove("hooks");
    }
    Some(true)
}

/// Claude Code asks this before each command. If a session has not used
/// `cargo faster` yet, its first plain `cargo check` or `cargo test` is stopped
/// once, with the better command. The same command passes when it is repeated, so
/// nobody can get stuck.
pub fn hook() -> Result<i32> {
    let mut s = String::new();
    std::io::stdin().read_to_string(&mut s)?;
    let Ok(v) = serde_json::from_str::<Value>(&s) else { return Ok(0) };
    let line = v["tool_input"]["command"].as_str().unwrap_or("");
    let knows = line.contains("cargo faster ");
    let better = better(line);
    if better.is_none() && !knows {
        return Ok(0);
    }
    if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        return Ok(0);
    }
    let dir = crate::cache_dir()?.join("reminded");
    std::fs::create_dir_all(&dir)?;
    let id = crate::session::hash(v["session_id"].as_str().unwrap_or(""));
    if std::fs::OpenOptions::new().write(true).create_new(true).open(dir.join(format!("{id:016x}"))).is_err() {
        return Ok(0);
    }
    // Whoever uses it already needs no reminder.
    let Some(better) = better.filter(|_| !knows) else { return Ok(0) };
    let why = format!(
        "Reminder, shown once: this project uses cargo-faster, which gives the same answers much sooner after an edit. \
         Nothing of your command was run, so send it again with `{better}`. The first run compiles everything: give \
         it a long timeout. For plain cargo, for example for the final check, send your command again as it is."
    );
    let r = json!({ "hookSpecificOutput": {
        "hookEventName": "PreToolUse", "permissionDecision": "deny", "permissionDecisionReason": why } });
    println!("{r}");
    Ok(0)
}

/// The `cargo faster` form of the first plain cargo command in a line for a shell.
fn better(line: &str) -> Option<String> {
    const NOT: &[&str] = &["--release", "-r", "--doc", "--target", "--no-run", "--message-format", "--help", "-h"];
    for part in line.split(['\n', ';', '|', '&', '(', ')']) {
        let mut w = part.split_whitespace().peekable();
        while let Some(x) = w.peek() {
            let wrapper = ["time", "timeout", "nice", "env"].contains(x) || x.starts_with(|c: char| c.is_ascii_digit());
            let var = x.split_once('=').is_some_and(|(n, _)| n.chars().all(|c| c.is_alphanumeric() || c == '_'));
            if !wrapper && !var {
                break;
            }
            w.next();
        }
        if w.next() != Some("cargo") {
            continue;
        }
        let Some(cmd) = w.next() else { continue };
        let cmd = match cmd {
            "check" | "c" => "check",
            "test" | "t" => "test",
            _ => continue,
        };
        // A redirection such as `2>&1` belongs to the shell.
        let rest: Vec<&str> = w.take_while(|a| !a.contains('>')).collect();
        if rest.iter().any(|a| NOT.contains(&a.split('=').next().unwrap())) {
            continue;
        }
        return Some([&["cargo", "faster", cmd], &rest[..]].concat().join(" "));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands() {
        let b = |s| better(s).unwrap_or_default();
        assert_eq!(b("cargo check"), "cargo faster check");
        assert_eq!(b("cd x && RUST_LOG=a timeout 60 cargo test -p a --lib foo 2>&1 | tail -5"), "cargo faster test -p a --lib foo");
        for no in ["cargo faster test", "cargo test --doc", "cargo check --release", "echo cargo test", "git log", "cargo +stable test", "cargo build"] {
            assert_eq!(b(no), "", "{no}");
        }
    }
    #[test]
    fn guide_in_and_out() {
        for old in ["", "# Mine\n\ntext\n"] {
            let new = with_guide(old, true);
            assert!(new.starts_with(old.trim_end()) && new.contains(GUIDE));
            assert_eq!(with_guide(&new, true), new);
            assert_eq!(with_guide(&new, false), old);
        }
    }
    #[test]
    fn hook_in_and_out() {
        for old in [json!({}), json!({ "z": 1, "hooks": { "PreToolUse": [{ "matcher": "Edit", "hooks": [] }], "Stop": [] }, "a": 2 })] {
            let mut v = old.clone();
            assert_eq!(set_hook(&mut v, false), Some(false));
            assert_eq!((&v, set_hook(&mut v.clone(), true)), (&old, Some(true)));
            set_hook(&mut v, true);
            assert_eq!(set_hook(&mut v, true), Some(false));
            assert_eq!(set_hook(&mut v, false), Some(true));
            assert_eq!(v.to_string(), old.to_string());
        }
        assert_eq!(set_hook(&mut json!([]), true), None);
    }
}
