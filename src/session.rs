//! What a full build produced, and how to notice that it is out of date.
use crate::patch::Recorded;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::sync::Mutex;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

#[derive(Serialize, Deserialize, Default)]
pub struct Session {
    pub files: Vec<Input>,
    /// Directories whose whole contents are an input (build scripts).
    pub trees: Mutex<Vec<Tree>>,
    pub env: BTreeMap<String, Option<u64>>,
    pub crates: Vec<Crate>,
    pub exes: Vec<Exe>,
    /// Files that cargo takes for programs and tests without being told.
    targets: BTreeSet<PathBuf>,
    /// The packages where a new one would count.
    watched: Vec<PathBuf>,
}

type Listing = BTreeMap<PathBuf, Option<(i64, u64)>>;

#[derive(Serialize, Deserialize)]
pub struct Tree {
    path: PathBuf,
    /// The build script did not name its inputs. Cargo then assumes that it
    /// reads its whole package; source files that are compiled anyway are
    /// taken to be no input, or else every edit would need a full build.
    implied: bool,
    files: Listing,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Input {
    pub path: PathBuf,
    /// Modification time and size, `None` if the file did not exist.
    pub stat: Option<(i64, u64)>,
    pub hash: u64,
    /// Rust source of patchable crates only; otherwise any change rebuilds.
    pub patchable: bool,
    /// Changed while the build was running.
    pub raced: bool,
}

#[derive(Serialize, Deserialize)]
pub struct Crate {
    /// Directory name in the store, `<name><extra-filename>`.
    pub id: String,
    pub stamp: Option<(i64, u64)>,
    pub files: Vec<usize>,
}

#[derive(Serialize, Deserialize)]
pub struct Exe {
    /// Where cargo put it. A build with other options may replace it.
    pub path: PathBuf,
    /// The same file, out of reach of other builds.
    pub kept: PathBuf,
    pub stamp: Option<(i64, u64)>,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
    /// Workspace crates linked into it, the test crate first.
    pub crates: Vec<usize>,
    /// An integration test: Cargo tells it where the package's programs are.
    pub integration: bool,
    /// Tests that run the package's own programs.
    pub runs_programs: bool,
    /// These programs (in `exes`) get patches too. Empty if the tests may start
    /// them in a way that loses the patch.
    pub programs: Vec<usize>,
    /// Not run itself, only started by tests.
    pub program: bool,
}

impl Exe {
    fn new(r: Run, crates: Vec<usize>) -> Exe {
        Exe {
            stamp: stat(&r.exe),
            kept: r.exe.clone(),
            path: r.exe,
            args: r.args,
            cwd: r.cwd,
            env: r.env,
            crates,
            integration: false,
            runs_programs: false,
            programs: Vec::new(),
            program: false,
        }
    }
    fn replaced(&self) -> bool {
        stat(&self.path) != self.stamp
    }
    /// The program as this session built it.
    pub fn file(&self) -> &Path {
        if self.replaced() { &self.kept } else { &self.path }
    }
}

/// Written by the runner that stands in for each test binary.
#[derive(Serialize, Deserialize, Clone)]
pub struct Run {
    pub exe: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
}

pub fn hash(x: impl Hash) -> u64 {
    let mut h = std::hash::DefaultHasher::new();
    x.hash(&mut h);
    h.finish()
}

pub fn stat(p: &Path) -> Option<(i64, u64)> {
    let m = std::fs::metadata(p).ok()?;
    Some((m.mtime() * 1_000_000_000 + m.mtime_nsec(), m.size()))
}

pub fn hash_file(p: &Path) -> u64 {
    std::fs::read(p).map_or(0, hash)
}

/// Files of a package that change often and that no build script reads without
/// saying so. If the code embeds one, it is among the files of the crate.
fn never_read(p: &Path) -> bool {
    let name = p.file_name().unwrap_or_default().to_string_lossy();
    [".github", ".claude", ".vscode", ".idea", ".gitignore"].contains(&&*name)
        || [".md", ".snap.new", ".pending-snap"].iter().any(|e| name.ends_with(e))
}

fn tree(p: &Path, implied: bool, files: &[Input]) -> Listing {
    fn walk(p: &Path, implied: bool, out: &mut Listing) {
        let Ok(d) = std::fs::read_dir(p) else {
            out.insert(p.into(), stat(p));
            return;
        };
        for e in d.flatten() {
            let q = e.path();
            if [".git", "target"].iter().any(|n| q.ends_with(n)) || implied && never_read(&q) {
                continue;
            }
            if !e.file_type().is_ok_and(|t| t.is_dir()) {
                out.insert(q.clone(), stat(&q));
            } else if !implied || !q.join("Cargo.toml").exists() {
                // Like Cargo, leave out packages inside the package.
                walk(&q, implied, out);
            }
        }
    }
    let mut v = Listing::new();
    walk(p, implied, &mut v);
    if implied {
        for f in files.iter().filter(|f| f.patchable) {
            v.remove(&f.path);
        }
    }
    v
}

/// The files that git names when asked about these, `None` without git.
fn git(dir: &Path, args: &[&str], files: &[PathBuf]) -> Option<HashSet<PathBuf>> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .arg("--")
        .args(files.iter().map(|f| f.strip_prefix(dir).unwrap_or(f)))
        .output()
        .ok()?;
    // `check-ignore` exits with 1 if it has nothing to name.
    if !matches!(out.status.code(), Some(0 | 1)) {
        return None;
    }
    use std::os::unix::ffi::OsStrExt;
    let names = out.stdout.split(|b| *b == 0).filter(|n| !n.is_empty());
    Some(names.map(|n| dir.join(std::ffi::OsStr::from_bytes(n))).collect())
}

impl Tree {
    fn changed(&self, now: &Listing) -> Vec<PathBuf> {
        let all: BTreeSet<&PathBuf> = self.files.keys().chain(now.keys()).collect();
        all.into_iter().filter(|f| self.files.get(*f) != now.get(*f)).cloned().collect()
    }
}

/// Inputs and environment variables named by a rustc dep-info file.
pub fn dep_info(p: &Path) -> Option<(Vec<PathBuf>, Vec<String>)> {
    let text = std::fs::read_to_string(p).ok()?;
    let first = text.lines().next()?;
    let (_, deps) = first.split_once(": ")?;
    let mut files = vec![String::new()];
    let mut it = deps.chars();
    while let Some(c) = it.next() {
        match c {
            '\\' => files.last_mut()?.push(it.next()?),
            ' ' => files.push(String::new()),
            c => files.last_mut()?.push(c),
        }
    }
    files.retain(|f| !f.is_empty());
    let env = text
        .lines()
        .filter_map(|l| l.strip_prefix("# env-dep:"))
        .map(|l| l.split('=').next().unwrap().to_string())
        .collect();
    Some((files.into_iter().map(PathBuf::from).collect(), env))
}

fn find_dep_infos(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        if e.file_type().is_ok_and(|t| t.is_dir()) {
            let skip = [".faster", "incremental", "fingerprint", ".fingerprint", "run"];
            if depth > 0 && !skip.iter().any(|s| p.ends_with(s)) {
                find_dep_infos(&p, depth - 1, out);
            }
        } else if p.extension().is_some_and(|x| x == "d") {
            // Files next to the final artifacts are summaries made by cargo.
            let s = p.to_string_lossy();
            if s.contains("/build/") || s.contains("/deps/") {
                out.push(p);
            }
        }
    }
}

fn is_config_var(k: &str) -> bool {
    ["RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS", "RUSTC_BOOTSTRAP"].contains(&k)
        || ["CARGO_PROFILE_", "CARGO_BUILD_", "CARGO_TARGET_", "CARGO_UNSTABLE_"].iter().any(|p| k.starts_with(p))
}

pub fn env_hash(k: &str) -> Option<u64> {
    std::env::var_os(k).map(hash)
}

/// Just the programs, when nothing else could be found out.
pub fn programs(runs: Vec<Run>) -> Session {
    let exe = |r: Run| Exe::new(r, Vec::new());
    Session { exes: runs.into_iter().map(exe).collect(), ..Session::default() }
}

/// `runs` are the programs that were built, or `crates` the names of all crates
/// that were checked.
pub fn collect(target: &Path, store: &Path, base: &Path, keep: &Path, cwd: &Path, options: &[String], runs: Vec<Run>, crates: Vec<String>, started: SystemTime) -> Result<Session> {
    let started = started.duration_since(SystemTime::UNIX_EPOCH)?.as_nanos() as i64;
    let mut s = Session::default();

    // Workspace crates reachable from each test binary.
    let mut ids: HashMap<String, usize> = HashMap::new();
    let mut recorded: Vec<Recorded> = Vec::new();
    let mut infos = Vec::new();
    find_dep_infos(target, 6, &mut infos);
    let mut from = |s: &mut Session, first: String| -> Result<Vec<usize>> {
        let mut todo = vec![first];
        let mut crates = Vec::new();
        while let Some(id) = todo.pop() {
            if let Some(i) = ids.get(&id)
                && crates.contains(i)
            {
                continue;
            }
            let dir = store.join(&id);
            if !dir.is_dir() {
                continue;
            }
            let i = match ids.get(&id) {
                Some(i) => *i,
                None => {
                    recorded.push(Recorded::load(&dir)?);
                    s.crates.push(Crate { id: id.clone(), stamp: stat(&dir.join("args.json")), files: Vec::new() });
                    ids.insert(id, s.crates.len() - 1);
                    s.crates.len() - 1
                }
            };
            crates.push(i);
            todo.extend(recorded[i].externs().filter_map(|p| {
                Some(p.file_stem()?.to_str()?.strip_prefix("lib")?.to_string())
            }));
        }
        Ok(crates)
    };
    for c in crates {
        from(&mut s, c)?;
    }
    let mut found = Vec::new();
    // The crate that a program was made from.
    let crate_of = |exe: &Path| -> Result<String> {
        let first = exe.file_stem().context("the program has no name")?.to_string_lossy().into_owned();
        if store.join(&first).is_dir() {
            return Ok(first);
        }
        // Cargo gives programs a second, shorter name.
        let id = |p: &Path| std::fs::metadata(p).ok().map(|m| (m.dev(), m.ino()));
        let own = id(exe);
        let dep = infos.iter().find(|d| own.is_some() && id(&d.with_extension("")) == own);
        let dep = dep.with_context(|| format!("cannot tell how {} was built", exe.display()))?;
        Ok(dep.file_stem().unwrap().to_string_lossy().into_owned())
    };
    for run in runs {
        let crates = from(&mut s, crate_of(&run.exe)?)?;
        found.push((run, crates));
    }
    // The programs that cargo tells the tests about.
    let mut programs: BTreeMap<PathBuf, Option<usize>> = BTreeMap::new();
    let mut started_by: Vec<Vec<PathBuf>> = Vec::new();
    for (run, crates) in found {
        let env = match crates.first() {
            Some(i) => Recorded::load(&store.join(&s.crates[*i].id))?.env,
            None => BTreeMap::new(),
        };
        let named: Vec<PathBuf> = env.iter().filter(|(k, _)| k.starts_with("CARGO_BIN_EXE_")).map(|(_, v)| v.into()).collect();
        programs.extend(named.iter().map(|p| (p.clone(), None)));
        s.exes.push(Exe { integration: !named.is_empty(), ..Exe::new(run, crates) });
        started_by.push(named);
    }
    for (path, index) in &mut programs {
        if let Ok(id) = crate_of(path) {
            let crates = from(&mut s, id)?;
            let run = Run { exe: path.clone(), args: Vec::new(), cwd: cwd.into(), env: BTreeMap::new() };
            *index = Some(s.exes.len());
            s.exes.push(Exe { program: true, ..Exe::new(run, crates) });
        }
    }

    // Every source file that went into the build.
    let home = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".cargo"));
    let outside = [home.join("registry"), home.join("git"), PathBuf::from(env!("FASTER_SYSROOT")), target.to_path_buf()];
    let mut at: BTreeMap<PathBuf, usize> = BTreeMap::new();
    let mut add = |s: &mut Session, p: PathBuf, patchable: bool| -> usize {
        let i = *at.entry(p.clone()).or_insert_with(|| {
            let st = stat(&p);
            // Cargo itself writes the lock file, before it builds anything.
            let raced = st.is_some_and(|x| x.0 >= started) && !p.ends_with("Cargo.lock");
            s.files.push(Input { hash: hash_file(&p), path: p, stat: st, patchable: true, raced });
            s.files.len() - 1
        });
        s.files[i].patchable &= patchable;
        i
    };
    let mut vars: BTreeSet<String> = std::env::vars().map(|v| v.0).filter(|k| is_config_var(k)).collect();
    vars.extend(["RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS"].map(String::from));
    let mut packages: BTreeSet<PathBuf> = BTreeSet::new();
    let mut scripts: Vec<(PathBuf, PathBuf)> = Vec::new();
    let sources: Vec<BTreeSet<PathBuf>> = s
        .crates
        .iter()
        .zip(&recorded)
        .map(|(c, r)| Ok(std::fs::read_to_string(store.join(&c.id).join("sources"))?.lines().map(|l| r.cwd.join(l)).collect()))
        .collect::<Result<_>>()?;
    for d in &infos {
        let id = d.file_stem().unwrap().to_string_lossy().into_owned();
        let live = ids.get(&id).copied();
        if live.is_none() && store.join(&id).is_dir() {
            continue; // left over from another configuration
        }
        let Some((files, env)) = dep_info(d) else { continue };
        let root = live.map_or(cwd, |i| &recorded[i].cwd);
        let mut local = false;
        for f in files {
            // Dependencies are compiled from their own folder; only absolute
            // paths or paths of the workspace can be files the user edits.
            let f = root.join(f);
            if outside.iter().any(|o| f.starts_with(o)) || (live.is_none() && !f.exists()) {
                continue;
            }
            local = true;
            if let Some(m) = f.ancestors().skip(1).find(|a| a.join("Cargo.toml").exists()) {
                packages.insert(m.to_path_buf());
                if id.starts_with("build_script_") {
                    scripts.push((d.clone(), m.to_path_buf()));
                }
            }
            // Not what is read with `include_str!`, or by a macro.
            let rust = f.extension().is_some_and(|x| x == "rs") && live.is_some_and(|c| sources[c].contains(&f));
            let i = add(&mut s, f, rust);
            if let Some(c) = live {
                s.crates[c].files.push(i);
            }
        }
        if local {
            vars.extend(env.into_iter().filter(|k| !k.starts_with("CARGO") && k != "OUT_DIR"));
        }
    }

    // A module that suddenly has a second file is an error.
    let sources: Vec<PathBuf> = s.files.iter().filter(|f| f.patchable).map(|f| f.path.clone()).collect();
    for p in sources {
        let Some(dir) = p.parent() else { continue };
        let other = if p.ends_with("mod.rs") { dir.with_extension("rs") } else { p.with_extension("").join("mod.rs") };
        if !other.exists() {
            add(&mut s, other, false);
        }
    }

    // A package without a program or test so far may get its first one.
    let roots: Vec<PathBuf> = recorded.iter().filter(|r| r.exe).filter_map(|r| r.root_file()).collect();
    let named: Vec<&String> = options.windows(2).filter(|w| w[0] == "-p" || w[0] == "--package").map(|w| &w[1]).collect();
    let watched = packages.iter().filter(|p| {
        let p: &PathBuf = p;
        let own = |r: &PathBuf| r.ancestors().skip(1).find(|a| a.join("Cargo.toml").exists()) == Some(p.as_path());
        let manifest = || std::fs::read_to_string(p.join("Cargo.toml")).unwrap_or_default();
        named.is_empty() || roots.iter().any(own) || named.iter().any(|n| manifest().contains(&format!("\"{n}\"")))
    });
    s.watched = watched.cloned().collect();
    s.targets = s.watched.iter().flat_map(|p| targets(p)).collect();

    // Configuration that decides what is built.
    let mut config: BTreeSet<PathBuf> = packages.iter().map(|p| p.join("Cargo.toml")).collect();
    for a in cwd.ancestors() {
        for f in ["Cargo.toml", "Cargo.lock", ".cargo/config.toml", ".cargo/config"] {
            config.insert(a.join(f));
        }
    }
    config.extend(["config.toml", "config"].map(|f| home.join(f)));
    for p in config {
        add(&mut s, p, false);
    }

    // Build scripts: the files they asked for, or else their whole package.
    scripts.sort();
    scripts.dedup();
    for (dep, package) in scripts {
        // <target>/debug/build/<package>/<hash>/out/build_script_*.d
        let all_runs = dep.ancestors().nth(3).map(std::fs::read_dir);
        let mut inputs: Vec<PathBuf> = Vec::new();
        for r in all_runs.into_iter().flatten().flatten().flatten() {
            for l in std::fs::read_to_string(r.path().join("run/stdout")).unwrap_or_default().lines() {
                let Some(l) = l.strip_prefix("cargo:").map(|l| l.trim_start_matches(':')) else { continue };
                if let Some(p) = l.strip_prefix("rerun-if-changed=") {
                    inputs.push(package.join(p));
                } else if let Some(v) = l.strip_prefix("rerun-if-env-changed=") {
                    vars.insert(v.to_string());
                }
            }
        }
        let implied = inputs.is_empty();
        if implied {
            inputs.push(package);
        }
        inputs.sort();
        inputs.dedup();
        for i in inputs {
            if i.is_dir() {
                let files = tree(&i, implied, &s.files);
                s.trees.get_mut().unwrap().push(Tree { path: i, implied, files });
            } else {
                add(&mut s, i, false);
            }
        }
    }
    s.env = vars.into_iter().map(|k| (k.clone(), env_hash(&k))).collect();

    // Which tests start the package's programs? What this misses is noticed
    // when they do (see `guard` in loader.c).
    const HINTS: &[&str] = &["CARGO_BIN_EXE", "cargo_bin", "escargot", "trycmd", "snapbox"];
    // Here the program may be another one, or may not get the patch.
    const LOSES_PATCH: &[&str] = &["escargot", "trycmd", "snapbox", "env_clear", "LD_PRELOAD", "copy(", "hard_link"];
    let Session { files, crates, exes, .. } = &mut s;
    for (e, named) in exes.iter_mut().zip(&started_by).filter(|(e, _)| e.integration) {
        let has = |krate: &usize, words: &[&str]| {
            crates[*krate].files.iter().any(|f| {
                let text = std::fs::read(&files[*f].path).unwrap_or_default();
                let text = String::from_utf8_lossy(&text);
                words.iter().any(|w| text.contains(w))
            })
        };
        let start: Vec<&usize> = e.crates.iter().filter(|c| has(c, HINTS)).collect();
        e.runs_programs = !start.is_empty();
        let all: Option<Vec<usize>> = named.iter().map(|p| programs[p]).collect();
        if e.runs_programs && !start.into_iter().chain(e.crates.first()).any(|c| has(c, LOSES_PATCH)) {
            e.programs = all.unwrap_or_default();
        }
    }

    keep_outputs(&mut s, &recorded, store, keep)?;

    // Keep the sources as they were built, to compare later edits against.
    let _ = std::fs::remove_dir_all(base);
    std::fs::create_dir_all(base)?;
    for (i, f) in s.files.iter().enumerate() {
        if f.patchable && f.stat.is_some() {
            std::fs::copy(&f.path, base.join(format!("{i}.rs"))).with_context(|| f.path.display().to_string())?;
        }
    }
    Ok(s)
}

/// What cargo would build in a package without being told, apart from
/// what the manifest names.
fn targets(package: &Path) -> Vec<PathBuf> {
    let mut all: Vec<PathBuf> = ["src/lib.rs", "src/main.rs", "build.rs"].iter().map(|f| package.join(f)).collect();
    for dir in ["src/bin", "tests", "examples", "benches"] {
        for e in std::fs::read_dir(package.join(dir)).into_iter().flatten().flatten() {
            let p = e.path();
            if e.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            if p.extension().is_some_and(|x| x == "rs") {
                all.push(p);
            } else {
                all.push(p.join("main.rs"));
            }
        }
    }
    all.retain(|p| p.is_file());
    all
}

/// Would cargo build this file of `targets` with these options?
fn selected(file: &Path, options: &[String]) -> bool {
    let has = |names: &[&str]| options.iter().any(|o| names.contains(&&**o));
    let pattern = |name: &str| {
        let value = |(i, o): (usize, &String)| {
            if o == name { options.get(i + 1).cloned() } else { o.strip_prefix(name)?.strip_prefix('=').map(String::from) }
        };
        options.iter().enumerate().filter_map(value).any(|v| v.contains(['*', '?', '[']))
    };
    let dir = file.ancestors().skip(1).take(2).filter_map(|a| a.file_name()?.to_str());
    for d in dir {
        match d {
            "tests" => return has(&["--tests", "--all-targets"]) || pattern("--test"),
            "benches" => return has(&["--benches", "--all-targets"]) || pattern("--bench"),
            "examples" => return has(&["--examples", "--all-targets"]) || pattern("--example"),
            _ => {}
        }
    }
    let only = ["--lib", "--bin", "--example", "--bench", "--examples", "--benches"];
    file.ends_with("src/lib.rs") || file.ends_with("build.rs") || !has(&only) || has(&["--bins", "--tests", "--test", "--all-targets"])
}

fn link_or_copy(from: &Path, to: &Path) -> Result<()> {
    if std::fs::hard_link(from, to).is_err() {
        std::fs::copy(from, to).with_context(|| format!("keeping {}", from.display()))?;
        let times = std::fs::metadata(from)?.modified()?;
        std::fs::File::options().append(true).open(to)?.set_modified(times)?;
    }
    Ok(())
}

/// Cargo and the store hold one build of each crate, and a build with other
/// options may replace it. This session goes on with its own copies, which are
/// hard links and take no space until then.
fn keep_outputs(s: &mut Session, recorded: &[Recorded], store: &Path, keep: &Path) -> Result<()> {
    let _ = std::fs::remove_dir_all(keep);
    let out = |r: &Recorded| r.cwd.join(&r.out_dir);
    let mut moved: BTreeMap<PathBuf, PathBuf> = BTreeMap::new();
    let mut shared: BTreeSet<PathBuf> = BTreeSet::new();
    for (c, r) in s.crates.iter().zip(recorded) {
        let to = keep.join(&c.id);
        std::fs::create_dir_all(&to)?;
        for e in std::fs::read_dir(store.join(&c.id))? {
            let e = e?;
            if e.file_type()?.is_file() && e.file_name() != "args.json" {
                link_or_copy(&e.path(), &to.join(e.file_name()))?;
            }
        }
        for name in ["rlib", "rmeta", "so"].map(|x| format!("lib{}.{x}", c.id)) {
            let from = out(r).join(&name);
            if !r.exe && from.exists() {
                link_or_copy(&from, &to.join(name))?;
            }
        }
        // Older layouts have one folder for all crates.
        if out(r).ends_with("deps") {
            shared.insert(to);
        } else {
            moved.insert(out(r), to);
        }
    }
    let ids: HashSet<&str> = s.crates.iter().map(|c| &*c.id).collect();
    let mut stamps = Vec::new();
    for (c, r) in s.crates.iter().zip(recorded) {
        let text = std::fs::read(store.join(&c.id).join("args.json"))?;
        let mut v: serde_json::Value = serde_json::from_slice(&text)?;
        let mut args: Vec<String> = r.args.clone();
        for a in &mut args {
            let (name, path) = match a.rsplit_once('=') {
                Some((name, path)) if path.starts_with('/') => (name.to_string(), PathBuf::from(path)),
                _ => continue,
            };
            if let Some(to) = moved.get(&path).filter(|_| name.ends_with("dependency")) {
                *a = format!("{name}={}", to.display());
            } else if let Some(id) = crate::patch::store_id(&path).filter(|id| ids.contains(id)) {
                let to = keep.join(id).join(path.file_name().unwrap());
                if to.exists() {
                    *a = format!("{name}={}", to.display());
                }
            }
        }
        args.extend(shared.iter().map(|d| format!("-Ldependency={}", d.display())));
        v["args"] = args.into();
        let to = keep.join(&c.id);
        v["out_dir"] = to.display().to_string().into();
        std::fs::write(to.join("args.json"), v.to_string())?;
        stamps.push(stat(&to.join("args.json")));
    }
    for (c, st) in s.crates.iter_mut().zip(stamps) {
        c.stamp = st;
    }
    for (i, e) in s.exes.iter_mut().enumerate() {
        let dir = keep.join("programs").join(i.to_string());
        std::fs::create_dir_all(&dir)?;
        e.kept = dir.join(e.path.file_name().context("the program has no name")?);
        link_or_copy(&e.path, &e.kept)?;
    }
    Ok(())
}

impl Session {
    /// Files that changed since the build, or why patching cannot work.
    pub fn changes(&self, keep: &Path, options: &[String]) -> Result<Vec<usize>, String> {
        let lost = |e: &Exe| {
            // Tests look for other programs next to themselves.
            e.stamp.is_none() || e.replaced() && (e.program || e.runs_programs || stat(&e.kept) != e.stamp)
        };
        if self.exes.iter().any(lost)
            || self.crates.iter().any(|c| c.stamp.is_none() || stat(&keep.join(&c.id).join("args.json")) != c.stamp)
        {
            return Err("the saved build was replaced by another one".into());
        }
        let now = self.watched.iter().flat_map(|p| targets(p));
        if let Some(f) = now.into_iter().find(|f| !self.targets.contains(f) && selected(f, options)) {
            return Err(format!("{} is new", show(&f)));
        }
        let vars: BTreeSet<String> = std::env::vars().map(|v| v.0).filter(|k| is_config_var(k)).collect();
        if let Some(k) = vars.iter().find(|k| !self.env.contains_key(*k)) {
            return Err(format!("the variable {k} was set"));
        }
        if let Some((k, _)) = self.env.iter().find(|(k, v)| env_hash(k) != **v) {
            return Err(format!("the variable {k} changed"));
        }
        let mut out = Vec::new();
        for (i, f) in self.files.iter().enumerate() {
            let now = stat(&f.path);
            if !f.raced && (now == f.stat || (now.is_some() && f.stat.is_some() && hash_file(&f.path) == f.hash)) {
                continue;
            }
            if f.raced {
                return Err(format!("{} changed during the last build", show(&f.path)));
            }
            if !f.patchable || now.is_none() {
                return Err(format!("{} changed", show(&f.path)));
            }
            out.push(i);
        }
        for t in self.trees.lock().unwrap().iter() {
            let mut v = t.changed(&tree(&t.path, t.implied, &self.files));
            if t.implied {
                // Sources that are not compiled (new, or switched off) count as
                // little as the compiled ones. The edit that names a new one
                // brings it in, and what is read with `include_str!` is known.
                v.retain(|f| f.extension().is_none_or(|x| x != "rs"));
            }
            if t.implied && !v.is_empty() {
                // Cargo does not look at ignored files either.
                let ignored = git(&t.path, &["check-ignore", "-z"], &v).unwrap_or_default();
                v.retain(|f| !ignored.contains(f));
            }
            if let Some(f) = v.first() {
                return Err(format!("{}, which a build script may read, changed", show(f)));
            }
        }
        Ok(out)
    }

    /// Whether a program that the tests in `e` can start may contain code of
    /// file `f`.
    pub fn in_programs(&self, e: &Exe, f: usize) -> bool {
        let mut users = (0..self.crates.len()).filter(|c| self.crates[*c].files.contains(&f)).peekable();
        let only_tests = users.peek().is_some()
            && users.all(|c| self.exes.iter().any(|e| e.integration && e.crates.first() == Some(&c)));
        !only_tests
            && (e.crates.iter().any(|c| self.crates[*c].files.contains(&f)) || self.files[f].path.starts_with(&e.cwd))
    }

    /// Tests often write into their own package (databases, snapshots). To be
    /// called after they ran: such files are no input of a build script that
    /// did not name its inputs. True if there were any.
    pub fn forget_test_output(&self) -> bool {
        let mut any = false;
        for t in self.trees.lock().unwrap().iter_mut().filter(|t| t.implied) {
            let now = tree(&t.path, true, &self.files);
            let v = t.changed(&now);
            if v.is_empty() {
                continue;
            }
            let tracked = git(&t.path, &["ls-files", "-z"], &v);
            for f in v {
                let theirs = tracked.as_ref().map_or(!t.files.contains_key(&f), |k| !k.contains(&f));
                if !theirs || f.extension().is_some_and(|x| x == "rs") {
                    continue;
                }
                any = true;
                match now.get(&f) {
                    Some(st) => _ = t.files.insert(f, *st),
                    None => _ = t.files.remove(&f),
                }
            }
        }
        any
    }
}

pub fn show(p: &Path) -> String {
    let cwd = std::env::current_dir().unwrap_or_default();
    p.strip_prefix(cwd).unwrap_or(p).display().to_string()
}
