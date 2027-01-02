//! `cargo faster`: runs tests and programs after compiling only what was edited.
mod diff;
mod envdiff;
mod init;
mod link;
mod lints;
mod patch;
mod plan;
mod session;
mod space;
mod watch;

use anyhow::{Context, Result, bail, ensure};
use diff::Source;
use patch::Failure;
use plan::{Changed, Plan};
use session::{Run, Session, show};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt::Write as _;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, exit};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::time::{Instant, SystemTime};

const SYSROOT: &str = env!("FASTER_SYSROOT");
const LOADER: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/loader.so"));
const RUNNER_VAR: &str = "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER";
/// Exit code of the loader when it cannot apply a patch.
const LOADER_FAILED: i32 = 97;

/// Exit code when `FASTER_NO_REBUILD` is set and a full build is needed.
const NOT_PATCHABLE: i32 = 98;

const HELP: &str = "\
cargo faster: see the effect of an edit sooner

  cargo faster check [cargo check options]
      Shows errors and warnings, tests included. The first time is a full
      check. After that, only what you edited and what depends on it is
      checked. If that is not possible, there is a full check again.
  cargo faster test [cargo test options] [filter] [-- test options]
      The first time is a full build. After that, only the functions, types
      and tests that you edited are compiled and patched into the program.
      If that is not possible, there is a full build again. Test programs that
      failed or contain the edit run first; `--affected` skips the others.
  cargo faster run [cargo run options] [-- program arguments]
      The same for running a program.
  cargo faster watch [check|test|run] [same options]
      Does it again whenever you save a file.
  cargo faster init [--remove]
      Tells coding agents that work on this project about `cargo faster`, in
      AGENTS.md, CLAUDE.md and .claude/settings.json.
  cargo faster confirm [cargo test options]
      Plain `cargo test`: your toolchain, your profile, no patching. Use it
      before you merge.

Keep the options the same from run to run: each new combination starts with a
full build. The test filter may change freely.

Release builds are not affected: use `cargo build --release` as always.
Set FASTER_VERBOSE=1 for timings, FASTER_NO_REBUILD=1 to stop instead of rebuilding.";

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|a| a == "faster") {
        args.remove(0);
    }
    let cmd = if args.is_empty() { String::new() } else { args.remove(0) };
    let r = match &*cmd {
        "check" | "c" => hot(args, Mode::Check),
        "test" | "t" => hot(args, Mode::Test),
        "run" | "r" => hot(args, Mode::Run),
        "watch" => watch::watch(args),
        "confirm" => confirm(args),
        "init" => init::init(args),
        "__hook" => init::hook(),
        "__runner" => record_run(args),
        "--version" | "-V" => {
            println!("cargo-faster {} ({})", env!("CARGO_PKG_VERSION"), env!("FASTER_RUSTC_VERSION"));
            Ok(0)
        }
        "" | "help" | "-h" | "--help" => {
            println!("{HELP}");
            Ok(0)
        }
        "build" | "b" | "clippy" => {
            eprintln!("faster: there is no `cargo faster {cmd}`. To see errors use `cargo faster check`, otherwise plain `cargo {cmd}`");
            Ok(1)
        }
        c => {
            eprintln!("faster: unknown command `{c}`\n\n{HELP}");
            Ok(1)
        }
    };
    match r {
        Ok(code) => exit(code),
        Err(e) => {
            eprintln!("faster: error: {e:#}");
            if ["check", "c", "test", "t", "run", "r"].contains(&&*cmd) {
                eprintln!("faster: this is a limit of cargo-faster, not a mistake in your code. Use plain `cargo {cmd}` this time");
            }
            exit(1)
        }
    }
}

fn confirm(args: Vec<String>) -> Result<i32> {
    let e = Command::new("cargo").arg("test").args(args).exec();
    Err(e).context("running cargo")
}

/// Stands in for a test binary during a full build: notes how cargo would
/// have run it, without running it.
fn record_run(args: Vec<String>) -> Result<i32> {
    use std::io::Write;
    let run = Run {
        exe: std::path::absolute(&args[0])?,
        args: args[1..].to_vec(),
        cwd: std::env::current_dir()?,
        env: envdiff::changed(),
    };
    let mut f = std::fs::OpenOptions::new().append(true).create(true).open(std::env::var("FASTER_RUNS")?)?;
    writeln!(f, "{}", serde_json::to_string(&run)?)?;
    Ok(0)
}

#[derive(Clone, Copy, PartialEq, Hash)]
enum Mode {
    Test,
    Run,
    Check,
}

impl Mode {
    /// The command of cargo.
    fn name(self) -> &'static str {
        match self {
            Mode::Test => "test",
            Mode::Run => "run",
            Mode::Check => "check",
        }
    }
}

struct Cli {
    /// Options for cargo, which decide what is built.
    build: Vec<String>,
    /// Arguments for the programs.
    test: Vec<String>,
    mode: Mode,
    keep_going: bool,
    /// Skip test programs that contain no edited code.
    affected: bool,
    /// Nothing was selected, so cargo would have run documentation tests too.
    skips_docs: bool,
    target_dir: Option<PathBuf>,
}

fn parse(args: Vec<String>, mode: Mode) -> Result<Cli> {
    const WITH_VALUE: &[&str] = &[
        "-p", "--package", "--exclude", "--bin", "--example", "--test", "--bench", "-F", "--features",
        "--manifest-path", "--config", "-Z", "-j", "--jobs", "--profile", "--color", "--message-format",
        "--lockfile-path", "-C",
    ];
    let mut c = Cli { build: Vec::new(), test: Vec::new(), mode, keep_going: false, affected: false, skips_docs: false, target_dir: None };
    let mut it = args.into_iter();
    let mut selected = false;
    while let Some(a) = it.next() {
        let key = a.split('=').next().unwrap();
        match key {
            "--" => {
                c.test.extend(it.by_ref());
            }
            "--no-fail-fast" => c.keep_going = true,
            "--affected" if mode == Mode::Test => c.affected = true,
            "--target-dir" => {
                let v = a.split_once('=').map(|x| x.1.to_string()).or_else(|| it.next());
                c.target_dir = Some(std::path::absolute(v.context("--target-dir needs a value")?)?);
            }
            _ if key.starts_with('-') => {
                selected |= ["--lib", "--bins", "--bin", "--examples", "--example", "--tests", "--test", "--benches", "--bench", "--all-targets"].contains(&key);
                let value = WITH_VALUE.contains(&key) && !a.contains('=');
                c.build.push(a);
                if value {
                    c.build.push(it.next().context("missing value for an option")?);
                }
            }
            _ if mode == Mode::Check => bail!("unexpected argument `{a}`"),
            _ if mode == Mode::Run => {
                c.test.push(a);
                c.test.extend(it.by_ref());
            }
            // `cargo test NAME`
            _ => c.test.insert(0, a),
        }
    }
    if !selected && mode != Mode::Run {
        c.skips_docs = mode == Mode::Test;
        c.build.push("--tests".into());
    }
    Ok(c)
}

struct Hot {
    cli: Cli,
    cwd: PathBuf,
    /// Separate target directory, so normal builds are never disturbed.
    target: PathBuf,
    store: PathBuf,
    key: String,
    driver: PathBuf,
    /// Errors in the patch that a full check has yet to confirm.
    likely: std::sync::Mutex<String>,
    /// What was done, to be repeated after the output of the tests. Many
    /// people and agents look at the last lines only.
    done: std::sync::Mutex<String>,
}

fn hot(args: Vec<String>, mode: Mode) -> Result<i32> {
    ensure!(cfg!(all(target_os = "linux", target_arch = "x86_64")), "only x86-64 Linux is supported");
    ensure!(
        Path::new(SYSROOT).join("bin/rustc").exists(),
        "the compiler that cargo-faster was installed with is gone ({SYSROOT}); install cargo-faster again"
    );
    let own = args.split(|a| a == "--").next().unwrap_or(&[]);
    const PLAIN: &[&str] = &["--release", "-r", "--message-format", "--doc", "--target", "--no-run"];
    let all = args.clone();
    if let Some(a) = own.iter().map(|a| a.split('=').next().unwrap()).find(|a| PLAIN.contains(a)) {
        eprintln!("faster: `{a}` needs plain cargo, so this runs `cargo {} {}`", mode.name(), all.join(" "));
        return Err(Command::new("cargo").arg(mode.name()).args(all).exec()).context("running cargo");
    }
    let cli = parse(args, mode)?;
    let cwd = std::env::current_dir()?;
    let target = target_dir(&cli, &cwd)?.join("faster");
    let hot = target.join(".faster");
    let h = Hot {
        key: format!("{:016x}", session::hash((&cli.build, &cwd, mode))),
        driver: std::env::current_exe()?.with_file_name("faster-rustc"),
        store: hot.join("store"),
        target,
        cwd,
        cli,
        likely: Default::default(),
        done: Default::default(),
    };
    ensure!(h.driver.exists(), "{} is missing; install both programs", h.driver.display());
    std::fs::create_dir_all(hot.join("sessions"))?;
    std::fs::create_dir_all(hot.join("started"))?;
    // One run at a time per target directory.
    let lock = std::fs::File::create(hot.join("lock"))?;
    lock.lock()?;
    h.discard_other_versions()?;
    let so = hot.join("loader.so");
    if std::fs::read(&so).ok().as_deref() != Some(LOADER) {
        std::fs::write(&so, LOADER)?;
    }

    let saved: Option<Session> =
        std::fs::read(h.session_file()).ok().and_then(|b| serde_json::from_slice(&b).ok());
    let why = match saved {
        None if std::fs::read_dir(hot.join("sessions"))?.next().is_some() => {
            "first run with these options. Keep to the same options to stay fast; only the test filter may change".to_string()
        }
        None => "first run. Later ones compile only what you edit".to_string(),
        Some(s) => {
            // For `clean`, which removes what was not used for the longest time.
            let used = std::fs::File::options().append(true).open(h.session_file())?;
            used.set_modified(SystemTime::now())?;
            match h.fast(&s)? {
                Fast::Done(code) => return Ok(code),
                Fast::Rebuild(why) => why,
            }
        }
    };
    let what = if mode == Mode::Check { "check" } else { "build" };
    if std::env::var_os("FASTER_NO_REBUILD").is_some() {
        eprintln!("faster: full {what} needed: {why}");
        return Ok(NOT_PATCHABLE);
    }
    let normal = if why.starts_with("first run") { "" } else { " (normal, not an error)" };
    eprintln!("faster: full {what} needed{normal}: {why}");
    *h.done.lock().unwrap() = why;
    if h.cli.skips_docs {
        eprintln!("faster: documentation tests are skipped; `cargo test --doc` runs them");
    }
    h.full()
}

fn cache_dir() -> Result<PathBuf> {
    let d = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".cache")))
        .context("no home directory")?;
    Ok(d.join("cargo-faster"))
}

/// `cargo metadata` is slow compared to a patch, so its answer is remembered.
fn target_dir(cli: &Cli, cwd: &Path) -> Result<PathBuf> {
    if let Some(t) = &cli.target_dir {
        return Ok(t.clone());
    }
    let manifest: Vec<&String> = cli
        .build
        .iter()
        .enumerate()
        .filter(|(i, a)| a.starts_with("--manifest-path") || (*i > 0 && cli.build[i - 1] == "--manifest-path"))
        .map(|x| x.1)
        .collect();
    let cache = cache_dir()?;
    let vars = ["CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR"].map(std::env::var_os);
    let file = cache.join(format!("{:016x}", session::hash((cwd, &manifest, vars))));
    if let Ok(t) = std::fs::read_to_string(&file)
        && Path::new(&t).join("faster/.faster").is_dir()
    {
        return Ok(t.into());
    }
    let out = Command::new(format!("{SYSROOT}/bin/cargo"))
        .args(["metadata", "--no-deps", "--format-version=1"])
        .args(manifest)
        .stderr(std::process::Stdio::inherit())
        .output()?;
    ensure!(out.status.success(), "cargo metadata failed");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    let t = v["target_directory"].as_str().context("no target directory")?;
    std::fs::create_dir_all(&cache)?;
    std::fs::write(file, t)?;
    Ok(t.into())
}

enum Fast {
    Done(i32),
    Rebuild(String),
}

impl Hot {
    fn dir(&self) -> PathBuf {
        self.target.join(".faster")
    }
    /// Cargo does not notice that the compiler driver changed, so builds made
    /// by another version of this tool have to go. Only `<target>/faster`, which
    /// belongs to this tool alone, is ever touched.
    fn discard_other_versions(&self) -> Result<()> {
        let version = format!("{:016x}", session::hash(std::fs::read(&self.driver)?));
        let stamp = self.dir().join("version");
        if std::fs::read_to_string(&stamp).ok().as_deref() == Some(&version) {
            return Ok(());
        }
        for e in std::fs::read_dir(&self.target)? {
            let e = e?;
            if e.file_name() == ".faster" {
                for name in ["store", "sessions", "base", "keep"] {
                    let d = e.path().join(name);
                    if d.exists() {
                        std::fs::remove_dir_all(d)?;
                    }
                }
            } else if e.file_type()?.is_dir() {
                std::fs::remove_dir_all(e.path())?;
            } else {
                std::fs::remove_file(e.path())?;
            }
        }
        std::fs::create_dir_all(self.dir().join("sessions"))?;
        std::fs::write(stamp, version)?;
        Ok(())
    }
    fn clean(&self) {
        if let Err(why) = space::clean(&self.target, &self.key) {
            eprintln!("faster: old build files could not be removed: {why:#}");
        }
    }
    /// Exists once these tests were seen starting a program of the workspace.
    fn started(&self, s: &Session, e: &session::Exe) -> PathBuf {
        let id = e.crates.first().map_or("none", |c| &s.crates[*c].id);
        self.dir().join("started").join(id)
    }
    /// May these tests start programs that do not get the patch?
    fn unpatched_programs(&self, s: &Session, e: &session::Exe) -> bool {
        e.runs_programs && e.programs.is_empty() || self.started(s, e).exists()
    }
    fn session_file(&self) -> PathBuf {
        self.dir().join("sessions").join(format!("{}.json", self.key))
    }
    /// The crates of this session as they were built.
    fn keep(&self) -> PathBuf {
        self.dir().join("keep").join(&self.key)
    }
    fn base(&self) -> PathBuf {
        self.dir().join("base").join(&self.key)
    }

    fn full(&self) -> Result<i32> {
        let me = std::env::current_exe()?;
        ensure!(!me.to_string_lossy().contains(char::is_whitespace), "install cargo-faster in a path without spaces");
        for a in self.cwd.ancestors() {
            for f in [".cargo/config.toml", ".cargo/config"] {
                let t = std::fs::read_to_string(a.join(f)).unwrap_or_default();
                ensure!(!t.lines().any(|l| l.trim_start().starts_with("runner")), "a custom test runner is set in {f}, which is not supported");
            }
        }
        std::fs::create_dir_all(&self.store)?;
        let runs = self.dir().join("runs");
        let env = self.dir().join("env");
        std::fs::write(&runs, "")?;
        std::fs::write(&env, serde_json::to_vec(&envdiff::snapshot())?)?;
        let started = SystemTime::now();
        let mut cargo = Command::new(format!("{SYSROOT}/bin/cargo"));
        cargo
            .arg(self.cli.mode.name())
            .args(&self.cli.build)
            .arg("--target-dir")
            .arg(&self.target)
            .env("RUSTC", format!("{SYSROOT}/bin/rustc"))
            .env("RUSTC_WRAPPER", "")
            .env("RUSTC_WORKSPACE_WRAPPER", &self.driver)
            .env("FASTER_STORE", &self.store)
            .env(envdiff::VAR, &env)
            .env("FASTER_RUNS", &runs)
            .env(RUNNER_VAR, format!("{} __runner", me.display()));
        if self.cli.mode == Mode::Check {
            return self.full_check(cargo, started);
        }
        let status = cargo.status()?;
        if !status.success() {
            self.explain_failure();
            return Ok(status.code().unwrap_or(1));
        }
        let runs = std::fs::read_to_string(&runs)?
            .lines()
            .map(|l| Ok(serde_json::from_str(l)?))
            .collect::<Result<Vec<Run>>>()?;
        let s = match session::collect(&self.target, &self.store, &self.base(), &self.keep(), &self.cwd, &self.cli.build, runs.clone(), Vec::new(), started) {
            Ok(s) => {
                std::fs::write(self.session_file(), serde_json::to_vec(&s)?)?;
                self.clean();
                s
            }
            Err(why) => {
                eprintln!("faster: edits of this build cannot be patched: {why:#}");
                let _ = std::fs::remove_file(self.session_file());
                session::programs(runs)
            }
        };
        let secs = started.elapsed()?.as_secs_f32();
        eprintln!("faster: built in {secs:.1}s");
        let why = std::mem::take(&mut *self.done.lock().unwrap());
        *self.done.lock().unwrap() = format!("after a full build of {secs:.1}s ({why})");
        Ok(self.run(&s, &BTreeMap::new(), false)?.unwrap_or(1))
    }

    /// The project may not be made for the compiler that is used here.
    fn explain_failure(&self) {
        let version = env!("FASTER_RUSTC_VERSION");
        eprintln!("faster: the errors above are from a full {} with {version}. If they are not about your edit, compare with plain `cargo {}`",
            if self.cli.mode == Mode::Check { "check" } else { "build" }, self.cli.mode.name());
    }

    fn full_check(&self, mut cargo: Command, started: SystemTime) -> Result<i32> {
        // Errors and warnings are still shown the normal way.
        cargo.arg("--message-format=json-render-diagnostics").stdout(std::process::Stdio::piped());
        let mut child = cargo.spawn()?;
        let likely = std::mem::take(&mut *self.likely.lock().unwrap());
        let (done, wait) = std::sync::mpsc::channel::<()>();
        if !likely.is_empty() {
            std::thread::spawn(move || {
                if wait.recv_timeout(std::time::Duration::from_secs(1)) == Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
                    eprint!("{likely}");
                    eprintln!("faster: the errors above are likely; still checking");
                }
            });
        }
        let mut crates = Vec::new();
        for l in std::io::BufRead::lines(std::io::BufReader::new(child.stdout.take().unwrap())) {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(&l?) else { continue };
            let files = v["filenames"].as_array().into_iter().flatten().filter_map(|f| f.as_str());
            crates.extend(files.filter_map(|f| patch::store_id(Path::new(f))).map(String::from));
        }
        let status = child.wait()?;
        drop(done);
        if !status.success() {
            self.explain_failure();
            return Ok(status.code().unwrap_or(1));
        }
        match session::collect(&self.target, &self.store, &self.base(), &self.keep(), &self.cwd, &self.cli.build, Vec::new(), crates, started) {
            Ok(s) => {
                std::fs::write(self.session_file(), serde_json::to_vec(&s)?)?;
                let lists = s.crates.iter().map(|c| std::fs::read_to_string(self.store.join(&c.id).join("denied")).unwrap_or_default());
                let mut denied: BTreeSet<String> = lists.flat_map(|l| l.lines().map(String::from).collect::<Vec<_>>()).collect();
                denied.retain(|l| l != "dead_code" && l != "unused_imports");
                let some: Vec<&str> = denied.iter().map(|s| &**s).take(3).collect();
                let more = if denied.len() > 3 { ", ..." } else { "" };
                let also = if some.is_empty() { String::new() } else { format!(", and {}{more}, which this project forbids", some.join(", ")) };
                eprintln!("faster: edits are now checked alone. Only `cargo check` finds unused functions and imports{also}");
            }
            Err(why) => {
                eprintln!("faster: edits after this check cannot be checked alone: {why:#}");
                let _ = std::fs::remove_file(self.session_file());
            }
        }
        eprintln!("faster: no errors: checked everything in {:.1}s ({})", started.elapsed()?.as_secs_f32(), self.done.lock().unwrap());
        Ok(0)
    }

    /// Is a name that is no longer imported somewhere mentioned in other files?
    fn still_used(&self, s: &Session, files: &[usize], edited: &[Changed]) -> Result<Option<String>> {
        for (file, e) in files.iter().zip(edited).filter(|(_, e)| !e.diff.gone.is_empty()) {
            let public = e.diff.gone.iter().any(|g| g.1 == diff::Reach::Everyone);
            let near = |c: &&session::Crate| public || c.files.contains(file);
            let mut others: BTreeSet<usize> = s.crates.iter().filter(near).flat_map(|c| c.files.iter().copied()).collect();
            others.remove(file);
            if e.diff.gone.iter().all(|g| g.1 == diff::Reach::Module) {
                let text = |i: usize| match files.iter().position(|f| *f == i) {
                    Some(k) => edited[k].new.text.clone(),
                    None => std::fs::read_to_string(self.base().join(format!("{i}.rs"))).unwrap_or_else(|_| "include!".into()),
                };
                let mut inside = Some(BTreeSet::new());
                for c in s.crates.iter().filter(near) {
                    let paths: Vec<(usize, &Path)> = c.files.iter().map(|i| (*i, &*s.files[*i].path)).collect();
                    match (submodules(&s.files[*file].path, &paths), &mut inside) {
                        (Some(v), Some(all)) => all.extend(v),
                        _ => inside = None,
                    }
                }
                // Such files could have modules anywhere.
                let odd = |i: usize| ["path", "include!"].iter().any(|w| text(i).lines().any(|l| l.contains(w) && (l.contains("#[") || l.contains("include!"))));
                if let Some(v) = inside.filter(|v| !odd(*file) && !v.iter().any(|i| odd(*i))) {
                    others = v;
                }
            }
            for i in others.into_iter().filter(|i| s.files[*i].patchable) {
                let text = match files.iter().position(|f| *f == i) {
                    Some(k) => edited[k].new.text.clone(),
                    None => String::from_utf8_lossy(&std::fs::read(self.base().join(format!("{i}.rs")))?).into_owned(),
                };
                if !e.diff.gone.iter().any(|g| text.contains(&*g.0)) {
                    continue;
                }
                let mut words = HashSet::new();
                diff::words(&text, &mut words);
                if let Some(g) = e.diff.gone.iter().find(|g| words.contains(&g.0)) {
                    return Ok(Some(format!("the import of `{}` was removed, and {} may use it", g.0, show(&s.files[i].path))));
                }
            }
        }
        Ok(None)
    }

    /// Lets the compiler itself say what is wrong with a file.
    fn syntax_error(&self, s: &Session, file: usize) -> Result<bool> {
        let Some(c) = s.crates.iter().find(|c| c.files.contains(&file)) else { return Ok(false) };
        let rec = patch::Recorded::load(&self.keep().join(&c.id))?;
        let path = &s.files[file].path;
        let shown = path.strip_prefix(&rec.cwd).unwrap_or(path);
        // Only parses the file and prints it again.
        let out = Command::new(format!("{SYSROOT}/bin/rustc"))
            .args(["-Zunpretty=normal", "--crate-type=lib"])
            .arg(if std::io::IsTerminal::is_terminal(&std::io::stderr()) { "--color=always" } else { "--color=never" })
            .args(rec.args.iter().filter(|a| a.starts_with("--edition=")))
            .arg(shown)
            .current_dir(&rec.cwd)
            .output()?;
        let text = String::from_utf8_lossy(&out.stderr);
        // Be sure that it is the file that the compiler complains about.
        let found = !out.status.success() && text.contains(&format!("{}:", shown.display()));
        if found {
            eprint!("{text}");
        }
        Ok(found)
    }

    fn fast(&self, s: &Session) -> Result<Fast> {
        let t = Timer::new();
        let check = self.cli.mode == Mode::Check;
        let changed = match s.changes(&self.keep(), &self.cli.build) {
            Ok(c) => c,
            Err(why) => return Ok(Fast::Rebuild(why)),
        };
        t.mark("looked for changes");

        // What was edited?
        let mut edited = Vec::new();
        let mut files = Vec::new();
        for i in changed {
            let f = &s.files[i];
            let old = std::fs::read_to_string(self.base().join(format!("{i}.rs")))?;
            let new = std::fs::read_to_string(&f.path)?;
            let old = Source::parse(old).context("an old source file cannot be read")?;
            let Some(new) = Source::parse(new) else {
                if self.syntax_error(s, i)? {
                    eprintln!("faster: the edited code has a syntax error ({})", t.total());
                    return Ok(Fast::Done(101));
                }
                return Ok(Fast::Rebuild(format!("{} cannot be read, perhaps because of a syntax error", show(&f.path))));
            };
            if check && !diff::same_lints(&old, &new) {
                return Ok(Fast::Rebuild(format!("{}: lint levels changed", show(&f.path))));
            }
            if let Some(what) = diff::hidden(&old, &new) {
                return Ok(Fast::Rebuild(format!("{}: `{what}` became less visible", show(&f.path))));
            }
            match diff::diff(&old, &new) {
                Ok(diff) if diff.changes.is_empty() && diff.uses.is_empty() && diff.gone.is_empty() => {}
                Ok(diff) => {
                    files.push(i);
                    edited.push(Changed { path: f.path.clone(), old, new, diff });
                }
                Err(why) => return Ok(Fast::Rebuild(format!("{}: {why}", show(&f.path)))),
            }
        }
        if let Some(why) = self.still_used(s, &files, &edited)? {
            return Ok(Fast::Rebuild(why));
        }
        t.mark("compared sources");
        if edited.is_empty() {
            if check {
                eprintln!("faster: no errors: nothing changed since the last full check");
                return Ok(Fast::Done(0));
            }
            eprintln!("faster: no code changes since the last full build");
            *self.done.lock().unwrap() = "without a build, as no code changed since the last one".into();
            return Ok(match self.run(s, &BTreeMap::new(), false)? {
                Some(code) => Fast::Done(code),
                None => Fast::Rebuild("the program could not be started".into()),
            });
        }
        if s.exes.iter().any(|e| self.unpatched_programs(s, e) && files.iter().any(|f| s.in_programs(e, *f))) {
            return Ok(Fast::Rebuild("edited code is used by a program that the tests start".into()));
        }

        let plan = match plan::plan(s, &self.keep(), edited, check)? {
            Ok(p) => p,
            Err(why) => return Ok(Fast::Rebuild(why)),
        };
        t.mark("planned the patch");
        let work = self.dir().join("patch").join(&self.key);
        let results = self.compile(s, &plan, &work);
        let mut objects = Vec::new();
        let (mut definite, mut unsure) = (false, false);
        // A full check tells better what is wrong, and will follow.
        let quiet = check && !t.1 && std::env::var_os("FASTER_NO_REBUILD").is_none();
        // A library and its tests are two crates with the same messages.
        let mut said = HashSet::new();
        let mut new = |v: Vec<String>| -> String { v.into_iter().filter(|m| said.insert(m.clone())).collect() };
        for r in results {
            match r? {
                Ok(c) => {
                    eprint!("{}", new(c.warnings));
                    objects.push(c.object);
                }
                Err(Failure::Definite(text)) => {
                    eprint!("{}", new(text));
                    definite = true;
                }
                Err(Failure::Unsure(text)) => {
                    if quiet {
                        *self.likely.lock().unwrap() += &new(text);
                    } else {
                        eprint!("{}", new(text));
                    }
                    unsure = true;
                }
            }
        }
        if definite {
            eprintln!("faster: the edited code does not compile, see the errors above ({})", t.total());
            return Ok(Fast::Done(101));
        }
        if unsure {
            let note = if quiet { "" } else { " (messages above may be wrong)" };
            return Ok(Fast::Rebuild(format!("the edit could not be compiled on its own{note}")));
        }
        t.mark("compiled the patch");
        let s_ = if plan.total == 1 { "" } else { "s" };
        if check {
            eprintln!("faster: no errors: checked {} edited function{s_} in {}", plan.total, t.total());
            return Ok(Fast::Done(0));
        }

        // Patch every test binary that contains one of them.
        let todo: Vec<usize> = (0..s.exes.len())
            .filter(|i| plan.jobs.iter().any(|j| s.exes[*i].crates.contains(&j.krate)))
            .collect();
        let (next, failed) = (AtomicUsize::new(0), AtomicBool::new(false));
        let link_some = || {
            let mut done = Vec::new();
            while !failed.load(Relaxed)
                && let Some(&i) = todo.get(next.fetch_add(1, Relaxed))
            {
                let own = s.exes[i].crates.first();
                let harness = plan.jobs.iter().find(|j| Some(&j.krate) == own && j.tests.is_some()).map(|j| patch::harness_entry(j.krate));
                let r = link::link(s.exes[i].file(), &objects, &plan.edits, harness).and_then(|l| {
                    let Some(l) = l else { return Ok(None) };
                    let p = work.join(format!("{i}.img"));
                    std::fs::write(&p, l.image)?;
                    Ok(Some((p, l.used)))
                });
                failed.fetch_or(r.is_err(), Relaxed);
                done.push((i, r));
            }
            done
        };
        // More threads than this mostly wait for memory.
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get()).min(8).min(todo.len());
        let linked: Vec<_> = std::thread::scope(|sc| {
            let hs: Vec<_> = (0..threads).map(|_| sc.spawn(link_some)).collect();
            hs.into_iter().flat_map(|h| h.join().expect("link thread")).collect()
        });
        let mut images = BTreeMap::new();
        let mut used = HashSet::new();
        for (i, r) in linked {
            match r {
                Ok(None) => {}
                Ok(Some((p, u))) => {
                    used.extend(u);
                    images.insert(i, p);
                }
                Err(why) => return Ok(Fast::Rebuild(format!("{why:#}"))),
            }
        }
        t.mark("linked the patch");
        eprintln!("faster: patched {} function{s_} in {}", plan.total, t.total());
        *self.done.lock().unwrap() = format!("with your edits, patched in {}", t.total());
        if used.is_empty() {
            let note = "none of the selected tests or programs uses the edited code, so this says nothing about it";
            eprintln!("faster: note: {note}");
            *self.done.lock().unwrap() = format!("but {note}");
        }
        Ok(match self.run(s, &images, true)? {
            Some(code) => Fast::Done(code),
            None => Fast::Rebuild("the patch could not be applied, or the tests started a program that has the old code".into()),
        })
    }

    /// Compiles every part of the plan, a crate after those that it needs.
    fn compile(&self, s: &Session, plan: &Plan, work: &Path) -> Vec<Result<Result<patch::Compiled, Failure>>> {
        let metas = work.join("meta");
        let _ = std::fs::create_dir_all(&metas);
        let meta = |k: usize| {
            let job = plan.jobs.iter().find(|j| j.krate == k).unwrap();
            metas.join(format!("lib{}-hot{k}.rmeta", job.rec.crate_name()))
        };
        let needed: HashSet<PathBuf> = plan.jobs.iter().flat_map(|j| &j.deps).map(|k| meta(*k)).collect();
        for f in std::fs::read_dir(&metas).into_iter().flatten().flatten().filter(|f| !needed.contains(&f.path())) {
            let _ = std::fs::remove_file(f.path());
        }
        let session = session::stat(&self.session_file());
        let one = |job: &plan::Job| {
            let patched: Vec<(&str, PathBuf)> = job.deps.iter().map(|k| (&*s.crates[*k].id, meta(*k))).collect();
            let mut hide = String::new();
            for (k, numbers) in &plan.hidden {
                let name = if *k == job.krate { "." } else { &s.crates[*k].id };
                numbers.iter().for_each(|n| _ = writeln!(hide, "{name} {n}"));
            }
            let env = patch::Env {
                driver: &self.driver,
                work: work.join(&s.crates[job.krate].id),
                files: s.crates[job.krate].files.iter().map(|f| s.files[*f].path.clone()).collect(),
                patched: patched.iter().map(|(n, p)| (*n, &**p)).collect(),
                search: if job.deps.is_empty() { Vec::new() } else { vec![metas.clone()] },
                hide,
                metadata: plan.jobs.iter().any(|j| j.deps.contains(&job.krate)).then(|| meta(job.krate)),
                check: self.cli.mode == Mode::Check,
                session,
            };
            patch::compile(&env, job)
        };
        let mut done: HashSet<usize> = HashSet::new();
        let mut results = Vec::new();
        while done.len() < plan.jobs.len() {
            let ready: Vec<_> = plan.jobs.iter().filter(|j| !done.contains(&j.krate) && j.deps.is_subset(&done.iter().copied().collect())).collect();
            let new: Vec<_> = std::thread::scope(|sc| {
                let hs: Vec<_> = ready.iter().map(|j| sc.spawn(|| one(j))).collect();
                hs.into_iter().map(|h| h.join().expect("compile thread")).collect()
            });
            let bad = new.iter().any(|r| !matches!(r, Ok(Ok(_))));
            results.extend(new);
            done.extend(ready.iter().map(|j| j.krate));
            if bad || ready.is_empty() {
                break;
            }
        }
        results
    }

    /// Replaces this process by the program, like `cargo run`. `None` if the
    /// patch could not be applied.
    fn become_program(&self, s: &Session, images: &BTreeMap<usize, PathBuf>) -> Result<Option<i32>> {
        let e = s.exes.first().context("cargo did not run a program")?;
        let mut c = Command::new(e.file());
        c.args(&self.cli.test).current_dir(&e.cwd).envs(&e.env);
        if let Some(img) = images.get(&0) {
            c.env("LD_PRELOAD", self.preload()).env("FASTER_SELF", e.file().canonicalize()?).env("FASTER_IMAGE", img);
            // Once the program has started there is no way back.
            if c.env("FASTER_CHECK", "1").status()?.code() != Some(0) {
                return Ok(None);
            }
            let mut own = self.target.canonicalize()?.into_os_string();
            own.push("/");
            c.env_remove("FASTER_CHECK").env("FASTER_OWN", own);
        }
        eprintln!("     Running {}", show(&e.path));
        // This also gives up the lock, so tests can be run meanwhile.
        Err(c.exec()).with_context(|| e.path.display().to_string())
    }

    fn preload(&self) -> std::ffi::OsString {
        let mut pre = self.dir().join("loader.so").into_os_string();
        if let Some(old) = std::env::var_os("LD_PRELOAD") {
            pre.push(":");
            pre.push(old);
        }
        pre
    }

    /// Tells the loader which patch belongs to each program that a test starts.
    fn list_programs(&self, s: &Session, test: usize, images: &BTreeMap<usize, PathBuf>) -> Result<PathBuf> {
        use std::os::unix::fs::MetadataExt;
        let mut list = String::new();
        for i in &s.exes[test].programs {
            let m = std::fs::metadata(&s.exes[*i].path)?;
            let image = images.get(i).map(|p| p.display().to_string()).unwrap_or_default();
            writeln!(list, "{} {} {image}", m.dev(), m.ino())?;
        }
        let path = self.dir().join("patch").join(&self.key).join(format!("{test}.programs"));
        std::fs::write(&path, list)?;
        Ok(path)
    }

    /// Runs the test binaries the way cargo would. `None` if a patch could not
    /// be applied, or if tests started a program that has no patch.
    fn run(&self, s: &Session, images: &BTreeMap<usize, PathBuf>, edited: bool) -> Result<Option<i32>> {
        if self.cli.mode == Mode::Run {
            return self.become_program(s, images);
        }
        // What most likely fails comes first.
        let list = self.dir().join("failed").join(&self.key);
        let failed = std::fs::read_to_string(&list).unwrap_or_default();
        let mut failed: BTreeSet<String> = failed.lines().map(String::from).collect();
        let mut order: Vec<usize> = (0..s.exes.len()).filter(|i| !s.exes[*i].program).collect();
        let all = order.len();
        order.sort_by_key(|i| (!failed.contains(&*s.exes[*i].path.to_string_lossy()), !images.contains_key(i)));
        if self.cli.affected && edited {
            order.retain(|i| images.contains_key(i) || s.exes[*i].programs.iter().any(|p| images.contains_key(p)));
            let left = all - order.len();
            if left > 0 {
                eprintln!("faster: {left} test program{} without edited code not run", if left == 1 { "" } else { "s" });
            }
        }
        let mut result = 0;
        for i in order {
            let e = &s.exes[i];
            let name = e.path.to_string_lossy().into_owned();
            let mut c = Command::new(e.file());
            c.args(&e.args).args(&self.cli.test).current_dir(&e.cwd).envs(&e.env);
            let started = self.started(s, e);
            if edited {
                c.env("LD_PRELOAD", self.preload()).env("FASTER_SELF", e.file().canonicalize()?).env("FASTER_STARTED", &started);
                let mut own = self.target.canonicalize()?.into_os_string();
                own.push("/");
                // Tests that were edited only themselves may start programs.
                if !self.unpatched_programs(s, e) {
                    c.env("FASTER_OWN", own);
                    if !e.programs.is_empty() {
                        c.env("FASTER_PROGRAMS", self.list_programs(s, i, images)?);
                    }
                }
                if let Some(img) = images.get(&i) {
                    c.env("FASTER_IMAGE", img);
                }
            }
            let known = started.exists();
            if all > 1 {
                eprintln!("     Running {}", show(&e.path));
            }
            let st = c.status().with_context(|| e.path.display().to_string())?;
            if images.contains_key(&i) && st.code() == Some(LOADER_FAILED) || started.exists() && !known {
                return Ok(None);
            }
            if st.success() {
                failed.remove(&name);
            } else {
                failed.insert(name);
                use std::os::unix::process::ExitStatusExt;
                if let Some(sig) = st.signal() {
                    eprintln!("faster: the test program was stopped by signal {sig}");
                    if edited {
                        eprintln!("faster: if you do not expect a crash, compare with plain `cargo test`");
                    }
                }
                result = 101;
                if !self.cli.keep_going {
                    break;
                }
            }
        }
        std::fs::create_dir_all(list.parent().unwrap())?;
        std::fs::write(list, failed.into_iter().map(|f| f + "\n").collect::<String>())?;
        if s.forget_test_output() && self.session_file().exists() {
            std::fs::write(self.session_file(), serde_json::to_vec(s)?)?;
        }
        eprintln!("faster: tests {} {}", if result == 0 { "passed" } else { "FAILED" }, self.done.lock().unwrap());
        Ok(Some(result))
    }
}

struct Timer(Instant, bool);
impl Timer {
    fn new() -> Timer {
        Timer(Instant::now(), std::env::var_os("FASTER_VERBOSE").is_some())
    }
    fn total(&self) -> String {
        format!("{:.2}s", self.0.elapsed().as_secs_f32())
    }
    fn mark(&self, what: &str) {
        if self.1 {
            eprintln!("faster: {what} at {:.3}s", self.0.elapsed().as_secs_f32());
        }
    }
}

/// The files of a crate with the modules inside of the module `file`, by the
/// usual folder names. `None` if `file` may be the root of the crate.
fn submodules(file: &Path, all: &[(usize, &Path)]) -> Option<BTreeSet<usize>> {
    let dir = file.parent()?;
    let has = |p: &Path| all.iter().any(|(_, f)| *f == p);
    let own = if ["mod.rs", "lib.rs", "main.rs"].iter().any(|n| file.ends_with(n)) {
        dir.to_path_buf()
    } else if ["mod.rs", "lib.rs", "main.rs"].iter().any(|n| has(&dir.join(n))) || has(&dir.with_extension("rs")) {
        file.with_extension("")
    } else {
        return None;
    };
    Some(all.iter().filter(|(_, f)| *f != file && f.starts_with(&own)).map(|(i, _)| *i).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modules_inside_of_a_module() {
        let files = ["src/lib.rs", "src/a.rs", "src/a/b.rs", "src/ab.rs", "src/c/mod.rs", "src/c/d.rs"];
        let all: Vec<(usize, &Path)> = files.iter().map(Path::new).enumerate().collect();
        let of = |f: &str| submodules(Path::new(f), &all).map(|v| v.into_iter().collect::<Vec<_>>());
        assert_eq!(of("src/a.rs"), Some(vec![2]));
        assert_eq!(of("src/lib.rs"), Some(vec![1, 2, 3, 4, 5]));
        assert_eq!(of("src/c/mod.rs"), Some(vec![5]));
        assert_eq!(of("src/c/d.rs"), Some(vec![]));
        assert_eq!(of("tests/x.rs"), None);
    }
}
