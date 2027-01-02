//! Makes the edits in `edits.txt`, `traps.txt` and `checks.txt`, and compares the tool with plain cargo.
//! `cargo test --test edits -- --nocapture` shows each result.
use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const HOT: &str = env!("CARGO_BIN_EXE_cargo-faster");

fn copy(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap().map(|e| e.unwrap()) {
        let to = to.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            copy(&e.path(), &to);
        } else {
            std::fs::copy(e.path(), to).unwrap();
        }
    }
}

/// A fresh copy of a project, in a directory that later runs reuse.
fn project(name: &str) -> PathBuf {
    project_as(name, name)
}

fn project_as(name: &str, dir: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(dir);
    let _ = std::fs::remove_dir_all(&dir);
    copy(&Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/projects").join(name), &dir);
    dir
}

fn command(program: &str, dir: &Path) -> Command {
    let mut c = Command::new(program);
    c.current_dir(dir);
    // What the cargo that runs this test has set is not for the inner ones.
    for (k, _) in std::env::vars().filter(|(k, _)| k.starts_with("CARGO") && k != "CARGO_HOME" && k != "CARGO_INCREMENTAL" || k == "LD_LIBRARY_PATH" || k.starts_with("FASTER_")) {
        c.env_remove(k);
    }
    // The user may have set one folder for all projects.
    c.env("CARGO_TARGET_DIR", dir.join("target"));
    c
}

struct Outcome {
    code: i32,
    tests: BTreeSet<String>,
    text: String,
}

fn outcome(c: &mut Command) -> Outcome {
    let o = c.output().unwrap();
    let text = String::from_utf8_lossy(&o.stdout).into_owned() + &String::from_utf8_lossy(&o.stderr);
    let tests = text.lines().filter(|l| l.starts_with("test ") && l.contains(" ... ")).map(String::from).collect();
    Outcome { code: o.status.code().unwrap_or(-1), tests, text }
}

struct Case<'a> {
    name: &'a str,
    patched: bool,
    edits: Vec<(&'a str, &'a str, &'a str)>,
}

fn cases(text: &str) -> Vec<Case<'_>> {
    let mut all = Vec::new();
    for part in text.split("\n#### ").skip(1) {
        let (head, rest) = part.split_once('\n').unwrap();
        let (name, kind) = head.rsplit_once(" (").unwrap();
        let edit = |e| -> (&str, &str, &str) {
            let e: &str = e;
            let (file, e) = e.split_once('\n').unwrap();
            let (old, new) = e.split_once("\n====\n").unwrap();
            (file, old, new)
        };
        let rest = rest.strip_prefix("---- ").unwrap();
        let rest = rest.strip_suffix('\n').unwrap();
        all.push(Case { name, patched: kind == "patched)", edits: rest.split("\n---- ").map(edit).collect() });
    }
    all
}

/// Makes each edit, calls `check` for whether all is well, and undoes it.
fn each_case(dir: &Path, text: &str, check: impl Fn(&Case) -> Result<(), String>) {
    let mut wrong = Vec::new();
    for case in cases(text) {
        let mut undo = Vec::new();
        for (file, old, new) in &case.edits {
            let path = dir.join(file);
            if old.is_empty() {
                assert!(!path.exists());
                std::fs::write(&path, new).unwrap();
                undo.push((path, None));
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            assert_eq!(text.matches(old).count(), 1, "{}: {old}", case.name);
            std::fs::write(&path, text.replace(old, new)).unwrap();
            undo.push((path, Some(text)));
        }
        let result = check(&case);
        println!("{} {}", if result.is_ok() { "ok   " } else { "WRONG" }, case.name);
        if let Err(why) = result {
            println!("{why}");
            wrong.push(case.name);
        }
        for (path, text) in undo.into_iter().rev() {
            match text {
                Some(t) => std::fs::write(path, t).unwrap(),
                None => std::fs::remove_file(path).unwrap(),
            }
        }
    }
    assert!(wrong.is_empty(), "wrong: {wrong:?}");
}

/// Test results after an edit have to be those of `cargo test`.
fn same_results(name: &str, tests: usize, text: &str) {
    let dir = project(name);
    let hot = |env: &[(&str, &str)]| {
        outcome(command(HOT, &dir).args(["faster", "test", "--workspace", "--no-fail-fast"]).envs(env.iter().copied()))
    };
    let first = hot(&[]);
    assert!(first.code == 0 && first.tests.len() == tests, "{}", first.text);
    each_case(&dir, text, |case| {
        let ours = hot(&[("FASTER_NO_REBUILD", "1")]);
        let normal = outcome(command("cargo", &dir).args(["test", "--workspace", "--no-fail-fast", "--tests", "--target-dir", "normal"]));
        let same = (ours.code == 0) == (normal.code == 0) && ours.tests == normal.tests;
        let ok = if case.patched { ours.code != 98 && same } else { ours.code == 98 };
        if ok { Ok(()) } else { Err(format!("{}\n--- cargo test:\n{}", ours.text, normal.text)) }
    });
}

#[test]
fn edits() {
    same_results("edits", 16, include_str!("edits.txt"));
}

/// Programs that tests start get their patches too.
#[test]
fn programs() {
    same_results("programs", 5, include_str!("programs.txt"));
}

/// A build with other options replaces crates that both sets of options use.
/// Neither has to start again.
#[test]
fn two_sets_of_options() {
    let dir = project_as("edits", "sets");
    const ONE: &[&str] = &["test", "-p", "core-lib"];
    const ALL: &[&str] = &["test", "--workspace"];
    let hot = |args: &[&str], rebuild: bool| {
        let mut c = command(HOT, &dir);
        c.arg("faster").args(args);
        if !rebuild {
            c.env("FASTER_NO_REBUILD", "1");
        }
        outcome(&mut c)
    };
    let same = |args: &[&str]| {
        let ours = hot(args, false);
        let normal = outcome(command("cargo", &dir).args(args).args(["--tests", "--target-dir", "normal"]));
        assert!(ours.code != 98 && (ours.code == 0) == (normal.code == 0) && ours.tests == normal.tests, "{}\n--- cargo test:\n{}", ours.text, normal.text);
    };
    let edit = |file: &str, old: &str, new: &str| {
        let p = dir.join(file);
        let t = std::fs::read_to_string(&p).unwrap();
        assert_eq!(t.matches(old).count(), 1);
        std::fs::write(p, t.replace(old, new)).unwrap();
    };
    assert_eq!(hot(ONE, true).code, 0);
    assert_eq!(hot(ALL, true).code, 0);
    same(ONE);
    edit("core/src/pass.rs", "self.n + 3 }", "self.n + 7 }");
    same(ALL);
    same(ONE);
    // Cargo builds the shared crate again, with code that is gone later.
    edit("core/src/pass.rs", "self.n + 7 }", "self.n + 3 }");
    edit("core/src/lib.rs", "y: i32 }", "y: i32 }\npub fn gone() -> i32 { 1 }");
    std::fs::write(dir.join("app/tests/more.rs"), "#[test]\nfn more() {}\n").unwrap();
    assert_eq!(hot(ALL, false).code, 98);
    let o = hot(ALL, true);
    assert!(o.code == 0 && o.tests.iter().any(|t| t.starts_with("test more ")), "{}", o.text);
    same(ONE);
    edit("core/src/lib.rs", "\npub fn gone() -> i32 { 1 }", "");
    edit("core/src/pass.rs", "self.n + 3 }", "self.n + 5 }");
    same(ONE);
    same(ALL);
    same(ONE);
}

/// What was not used for the longest time goes first.
#[test]
fn limited_space() {
    let dir = project_as("edits", "space");
    let hot = |args: &[&str], gb: &str| outcome(command(HOT, &dir).args(["faster", "test"]).args(args).env("FASTER_MAX_GB", gb));
    let sessions = || std::fs::read_dir(dir.join("target/faster/.faster/sessions")).unwrap().count();
    let first = hot(&["-p", "marks"], "100");
    assert!(first.code == 0 && !first.text.contains("removed"), "{}", first.text);
    assert_eq!(hot(&["-p", "core-lib"], "100").code, 0);
    assert_eq!(sessions(), 2);
    let last = hot(&["--workspace"], "0.000001");
    assert!(last.code == 0 && last.text.contains("removed"), "{}", last.text);
    assert_eq!(sessions(), 1);
    // The last one is never touched.
    let again = outcome(command(HOT, &dir).args(["faster", "test", "--workspace"]).env("FASTER_NO_REBUILD", "1"));
    assert_eq!(again.code, 0, "{}", again.text);
    assert_eq!(hot(&["-p", "marks"], "100").code, 0);
}

/// Edits pile up, so that patches of some crates are used again while others
/// change. Then they are undone one by one.
fn many_edits(name: &str, text: &str, at_least: usize) {
    let dir = project_as(name, &format!("many-{name}"));
    let hot = |env: &[(&str, &str)]| {
        outcome(command(HOT, &dir).args(["faster", "test", "--workspace", "--no-fail-fast"]).envs(env.iter().copied()))
    };
    assert_eq!(hot(&[]).code, 0);
    let (mut undo, mut patched) = (Vec::new(), 0);
    let mut same = |what: &str| {
        let ours = hot(&[("FASTER_NO_REBUILD", "1")]);
        if ours.code == 98 {
            return false;
        }
        let normal = outcome(command("cargo", &dir).args(["test", "--workspace", "--no-fail-fast", "--tests", "--target-dir", "normal"]));
        assert!((ours.code == 0) == (normal.code == 0) && ours.tests == normal.tests, "{what}: {}\n--- cargo test:\n{}", ours.text, normal.text);
        patched += 1;
        true
    };
    for case in cases(text).into_iter().filter(|c| c.patched) {
        let old: Vec<_> = case.edits.iter().map(|e| (dir.join(e.0), std::fs::read_to_string(dir.join(e.0)).ok())).collect();
        // Not one that breaks the build, or needs text that is gone.
        if !case.edits.iter().zip(&old).all(|(e, o)| o.1.as_ref().map_or(e.1.is_empty(), |t| !e.1.is_empty() && t.matches(e.1).count() == 1)) {
            continue;
        }
        for ((_, from, to), (path, _)) in case.edits.iter().zip(&old) {
            let text = std::fs::read_to_string(path).unwrap_or_default();
            std::fs::write(path, if from.is_empty() { to.to_string() } else { text.replacen(from, to, 1) }).unwrap();
        }
        let back = |old: &[(PathBuf, Option<String>)]| {
            for (path, text) in old.iter().rev() {
                match text {
                    Some(t) => std::fs::write(path, t).unwrap(),
                    None => std::fs::remove_file(path).unwrap(),
                }
            }
        };
        let compiles = command("cargo", &dir).args(["check", "--workspace", "--tests", "--target-dir", "normal"]).output().unwrap().status.success();
        if compiles && same(case.name) {
            undo.push((case.name, old, back));
        } else {
            back(&old);
        }
    }
    for (name, old, back) in undo.into_iter().rev() {
        back(&old);
        assert!(same(&format!("undo {name}")), "undo {name}");
    }
    println!("{name}: {patched} times the same");
    assert!(patched >= at_least);
}
#[test]
fn many_edits_of_edits() {
    many_edits("edits", include_str!("edits.txt"), 21);
}
#[test]
fn many_edits_of_traps() {
    many_edits("traps", include_str!("traps.txt"), 21);
}
#[test]
fn many_edits_of_programs() {
    many_edits("programs", include_str!("programs.txt"), 8);
}

#[test]
fn order_of_tests() {
    let dir = project_as("edits", "order");
    let hot = |args: &[&str]| outcome(command(HOT, &dir).args(["faster", "test", "--workspace", "--no-fail-fast"]).args(args));
    assert_eq!(hot(&[]).code, 0);
    let edit = |file: &str, old: &str, new: &str| {
        let p = dir.join(file);
        let t = std::fs::read_to_string(&p).unwrap();
        assert!(t.contains(old));
        std::fs::write(p, t.replace(old, new)).unwrap();
    };
    // The programs, in the order they ran.
    let ran = |o: &Outcome| -> Vec<String> {
        let names = o.text.lines().filter_map(|l| l.trim_start().strip_prefix("Running "));
        names.map(|p| p.rsplit('/').next().unwrap().split('-').next().unwrap().to_string()).collect()
    };
    edit("app/tests/it.rs", "fn i_deep() { ", "fn i_deep() { assert_eq!(1, 2); ");
    let o = hot(&[]);
    assert!(o.code != 0 && ran(&o).len() == 5 && ran(&o)[0] == "it", "{}", o.text);
    // It failed, so it stays first.
    edit("app/tests/it.rs", "assert_eq!(1, 2); ", "");
    edit("core/src/lib.rs", "fn t_quad() { ", "fn t_quad() { let _ = 1; ");
    let o = hot(&[]);
    assert!(o.code == 0 && ran(&o)[..2] == ["it", "core_lib"], "{}", o.text);
    let o = hot(&["--affected"]);
    assert!(o.code == 0 && ran(&o) == ["core_lib"] && o.text.contains("4 test programs without edited code not run"), "{}", o.text);
}

/// Projects, users and CI machines can turn incremental compilation off.
#[test]
fn without_incremental() {
    let dir = project_as("edits", "without_incremental");
    let hot = |cmd: &str| outcome(command(HOT, &dir).args(["faster", cmd, "--workspace"]).envs([("CARGO_INCREMENTAL", "0"), ("FASTER_NO_REBUILD", "1")]));
    for cmd in ["test", "check"] {
        let first = outcome(command(HOT, &dir).args(["faster", cmd, "--workspace"]).env("CARGO_INCREMENTAL", "0"));
        assert!(first.code == 0 && !first.text.contains("cannot be"), "{}", first.text);
        for file in ["core/src/lib.rs", "app/tests/it.rs"] {
            let p = dir.join(file);
            let t = std::fs::read_to_string(&p).unwrap();
            std::fs::write(p, t.replacen("() {", "() { let _ = 1;", 1)).unwrap();
            let o = hot(cmd);
            assert!(o.code == 0, "{cmd} {file}: {}", o.text);
        }
    }
}

#[test]
fn traps() {
    same_results("traps", 20, include_str!("traps.txt"));
}

/// Each message with its place.
fn messages(text: &str) -> BTreeSet<String> {
    let mut all = BTreeSet::new();
    let mut lines = text.lines().peekable();
    while let Some(l) = lines.next() {
        if (l.starts_with("error") || l.starts_with("warning"))
            && let Some(place) = lines.peek().and_then(|p| p.trim_start().strip_prefix("--> "))
            // Only a full check finds these.
            && !l.contains("never used")
            && !l.contains("unused import")
        {
            all.insert(format!("{l} {place}"));
        }
    }
    all
}

#[test]
fn checks() {
    let dir = project_as("edits", "checks");
    let hot = |env: &[(&str, &str)]| outcome(command(HOT, &dir).args(["faster", "check", "--workspace"]).envs(env.iter().copied()));
    let first = hot(&[]);
    assert!(first.code == 0, "{}", first.text);
    each_case(&dir, include_str!("checks.txt"), |case| {
        let ours = hot(&[("FASTER_NO_REBUILD", "1")]);
        let normal = outcome(command("cargo", &dir).args(["check", "--workspace", "--tests", "--target-dir", "normal"]));
        let same = (ours.code == 0) == (normal.code == 0) && messages(&ours.text) == messages(&normal.text);
        let ok = if case.patched { ours.code != 98 && same } else { ours.code == 98 };
        if ok { Ok(()) } else { Err(format!("{}\n--- cargo check:\n{}", ours.text, normal.text)) }
    });
}

struct Watch(Child);
impl Drop for Watch {
    fn drop(&mut self) {
        // It stops the program before it ends.
        let _ = Command::new("kill").args(["-INT", &self.0.id().to_string()]).status();
        let _ = self.0.wait();
    }
}

#[test]
fn watch_a_server() {
    let dir = project("server");
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let ask = || -> std::io::Result<String> {
        let mut s = std::net::TcpStream::connect(("127.0.0.1", port))?;
        s.set_read_timeout(Some(Duration::from_secs(2)))?;
        s.write_all(b"GET /x HTTP/1.0\r\n\r\n")?;
        let mut t = String::new();
        s.read_to_string(&mut t)?;
        Ok(t.split_once("\r\n\r\n").map_or(String::new(), |x| x.1.to_string()))
    };
    let wait_for = |want: &str| {
        let end = Instant::now() + Duration::from_secs(60);
        loop {
            let got = ask().unwrap_or_default();
            if got == want {
                return;
            }
            assert!(Instant::now() < end, "wanted {want:?}, got {got:?}\n{}", std::fs::read_to_string(dir.join("log")).unwrap());
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let edit = |file: &str, old: &str, new: &str| {
        let p = dir.join(file);
        let t = std::fs::read_to_string(&p).unwrap();
        assert!(t.contains(old));
        std::fs::write(p, t.replace(old, new)).unwrap();
    };
    let log = std::fs::File::create(dir.join("log")).unwrap();
    let mut watch = command(HOT, &dir);
    watch.args(["faster", "watch", "run", &port.to_string()]).stdin(Stdio::null()).stdout(log.try_clone().unwrap()).stderr(log);
    let _watch = Watch(watch.spawn().unwrap());
    wait_for("one says /x\n");
    edit("src/lib.rs", "says", "tells");
    wait_for("one tells /x\n");
    edit("src/lib.rs", "\"one\"", "\"two\"");
    wait_for("two tells /x\n");
    edit("src/main.rs", "fn answer", "fn loud(s: String) -> String { s.to_uppercase() }\nfn answer");
    edit("src/main.rs", "    srv::page(path)", "    loud(srv::page(path))");
    wait_for("TWO TELLS /X\n");
    edit("src/main.rs", "answer(p);", "answer(p) + 1;");
    std::thread::sleep(Duration::from_secs(1));
    edit("src/main.rs", "answer(p) + 1;", "answer(p) + \"?\";");
    wait_for("TWO TELLS /X\n?");
    let log = std::fs::read_to_string(dir.join("log")).unwrap();
    assert_eq!(log.matches("full build").count(), 1, "{log}");
}

/// `init` leaves other people's files alone, and the reminder comes once.
#[test]
fn agents() {
    let dir = project_as("edits", "agents");
    let write = |f: &str, t: &str| {
        std::fs::create_dir_all(dir.join(f).parent().unwrap()).unwrap();
        std::fs::write(dir.join(f), t).unwrap();
    };
    let read = |f: &str| std::fs::read_to_string(dir.join(f)).unwrap_or_default();
    let init = |args: &[&str]| assert!(command(HOT, &dir).arg("init").args(args).status().unwrap().success());
    write("CLAUDE.md", "# Mine\n");
    write(".claude/settings.json", "{\n  \"model\": \"x\"\n}\n");
    init(&[]);
    let first = (read("AGENTS.md"), read("CLAUDE.md"), read(".claude/settings.json"));
    init(&[]);
    assert_eq!(first, (read("AGENTS.md"), read("CLAUDE.md"), read(".claude/settings.json")));
    assert!(first.0.contains("cargo faster check") && first.1.starts_with("# Mine\n") && first.2.contains("__hook"));
    init(&["--remove"]);
    assert!(!dir.join("AGENTS.md").exists());
    assert_eq!((&*read("CLAUDE.md"), &*read(".claude/settings.json")), ("# Mine\n", "{\n  \"model\": \"x\"\n}\n"));

    // A file that cannot be understood is not touched.
    write(".claude/settings.json", "{ // mine\n}");
    assert!(!command(HOT, &dir).arg("init").status().unwrap().success());
    assert_eq!(read(".claude/settings.json"), "{ // mine\n}");

    let cache = dir.join("cache");
    let hook = |cmd: &str| {
        let mut c = command(HOT, &dir).arg("__hook").env("XDG_CACHE_HOME", &cache).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        c.stdin.take().unwrap().write_all(format!(r#"{{"session_id":"s","tool_input":{{"command":"{cmd}"}}}}"#).as_bytes()).unwrap();
        String::from_utf8(c.wait_with_output().unwrap().stdout).unwrap()
    };
    assert!(hook("cargo test foo").contains("cargo faster test foo"));
    assert_eq!(hook("cargo test foo"), "");
    std::fs::remove_dir_all(&cache).unwrap();
    assert_eq!(hook("cargo faster check") + &hook("cargo test foo"), "");
}

/// Options that only cargo has are passed on to it.
#[test]
fn plain_cargo() {
    let dir = project_as("edits", "plain");
    let o = outcome(command(HOT, &dir).args(["test", "--no-run"]));
    assert!(o.code == 0 && o.text.contains("needs plain cargo"), "{}", o.text);
    let o = outcome(command(HOT, &dir).arg("clippy"));
    assert!(o.code == 1 && o.text.contains("cargo faster check"), "{}", o.text);
}
