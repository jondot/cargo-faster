//! Turns edited functions into a tiny crate and compiles it with the saved
//! metadata of the crate they belong to.
use crate::diff::{COLUMN, LINTS, Piece, Pos, RootInfo, USE, file_macros, root_info};
use crate::link::Edit;
use crate::lints::CHECKED;
use crate::plan::Job;
use crate::session::{dep_info, env_hash, hash, hash_file, stat};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;
use std::io::IsTerminal as _;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Saved by the driver for each workspace crate.
#[derive(Deserialize)]
pub struct Recorded {
    pub args: Vec<String>,
    pub extra_args: Vec<String>,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
    pub test: bool,
    /// A program or test, which no other crate can depend on.
    pub exe: bool,
    pub out_dir: PathBuf,
}

impl Recorded {
    pub fn load(dir: &Path) -> Result<Recorded> {
        let p = dir.join("args.json");
        let b = std::fs::read(&p).with_context(|| p.display().to_string())?;
        Ok(serde_json::from_slice(&b)?)
    }
    pub fn crate_name(&self) -> &str {
        let i = self.args.iter().position(|a| a == "--crate-name").unwrap();
        &self.args[i + 1]
    }
    /// Every direct dependency given as a file.
    pub fn externs(&self) -> impl Iterator<Item = &Path> {
        self.named_externs().map(|x| x.1)
    }
    fn named_externs(&self) -> impl Iterator<Item = (&str, &Path)> {
        self.args.windows(2).filter(|w| w[0] == "--extern").filter_map(|w| {
            let (name, path) = w[1].split_once('=')?;
            Some((name.rsplit(':').next()?, Path::new(path)))
        })
    }
    /// The name by which this crate knows another, given as in the store.
    pub fn extern_name(&self, id: &str) -> Option<String> {
        self.named_externs().find(|x| store_id(x.1) == Some(id)).map(|x| x.0.to_string())
    }
    pub fn extern_id(&self, name: &str) -> Option<String> {
        self.named_externs().find(|x| x.0 == name).and_then(|x| Some(store_id(x.1)?.to_string()))
    }
    /// The source file given to rustc.
    pub fn root_file(&self) -> Option<PathBuf> {
        self.args.iter().skip(1).find(|a| a.ends_with(".rs") && !a.starts_with('-')).map(|a| self.cwd.join(a))
    }
}

/// `<name>-<hash>` of a library file.
pub fn store_id(p: &Path) -> Option<&str> {
    p.file_stem()?.to_str()?.strip_prefix("lib")
}

pub fn edition(r: &Recorded) -> &str {
    let all = &r.args;
    all.iter()
        .enumerate()
        .find_map(|(i, a)| a.strip_prefix("--edition=").or_else(|| (a == "--edition").then(|| all[i + 1].as_str())))
        .unwrap_or("2015")
}

/// One line of `fns.tsv`.
pub struct Row {
    pub file: PathBuf,
    pub pos: Pos,
    pub number: u32,
    pub module: String,
    pub flags: String,
    pub symbol: String,
    /// For an `async fn`.
    pub future: Option<Future>,
    /// Lint levels, as attributes.
    pub lints: String,
}

/// Where the future of an `async fn` keeps things, and its functions.
#[derive(Deserialize, Clone)]
pub struct Future {
    pub poll: String,
    pub drop: String,
    /// Offset and size of the state number.
    pub tag: (u64, u64),
    /// Offsets of the arguments before the first poll.
    pub args: Vec<u64>,
    pub send: bool,
}

/// The functions, constants and statics of a crate.
pub fn load_index(dir: &Path, cwd: &Path) -> Result<Vec<Row>> {
    let text = std::fs::read_to_string(dir.join("fns.tsv"))?;
    let mut out = Vec::new();
    for l in text.lines() {
        let f: Vec<&str> = l.split('\t').collect();
        let [file, line, col, module, flags, symbol, future, number, lints] = f[..] else { bail!("bad function index") };
        out.push(Row {
            file: cwd.join(file),
            pos: (line.parse()?, col.parse()?),
            number: number.parse()?,
            module: module.into(),
            flags: flags.into(),
            symbol: symbol.into(),
            future: if future.is_empty() { None } else { Some(serde_json::from_str(future)?) },
            lints: lints.into(),
        });
    }
    Ok(out)
}

pub struct Item {
    pub number: usize,
    pub file: PathBuf,
    pub module: String,
    pub piece: Piece,
    pub future: Option<Future>,
}

impl Item {
    /// The code with every mark filled in.
    fn code(&self) -> String {
        let mut c = self.piece.code.replacen(LINTS, &self.piece.lints, 1).replace("@@", &self.number.to_string());
        if let Some(f) = &self.future {
            for (i, a) in f.args.iter().enumerate() {
                c = c.replace(&format!("@A{i}@"), &a.to_string());
            }
            c = c.replace("@TAG@", &format!("{:?}", f.tag)).replace("@POLL@", if f.send { "poll_send" } else { "poll" });
        }
        c
    }
}

pub enum Failure {
    /// Errors in the edited code itself, such as a type mismatch.
    Definite(Vec<String>),
    /// May be a limit of patching; only a real build can tell.
    Unsure(Vec<String>),
}

pub const HOST: &str = "hotcr";

#[derive(Default)]
struct Node<'a> {
    items: Vec<&'a Item>,
    imports: Vec<&'a String>,
    children: BTreeMap<String, Node<'a>>,
}

impl Node<'_> {
    fn all(&self) -> Vec<&Item> {
        self.items.iter().copied().chain(self.children.values().flat_map(|c| c.all())).collect()
    }

    /// The item whose file this module is written as.
    fn first(&self) -> Option<&Item> {
        self.items.first().copied().or_else(|| self.children.values().find_map(|c| c.first()))
    }

    /// The file of all items, if there is only one.
    fn only_file(&self) -> Option<&PathBuf> {
        let f = &self.first()?.file;
        self.all().iter().all(|i| &i.file == f).then_some(f)
    }
}

struct Writer<'a> {
    dir: &'a Path,
    cwd: &'a Path,
    edition: String,
    remaps: Vec<String>,
    names: Vec<PathBuf>,
    lints: &'a HashMap<String, String>,
    any_async: bool,
    harness: bool,
}

impl Writer<'_> {
    fn lints(&self, path: &str) -> &str {
        self.lints.get(path.trim_start_matches(':')).map_or("", |l| l)
    }

    /// In edition 2015 imports start at the crate root, not where they stand.
    fn use_keyword(&self, code: &str) -> &'static str {
        let own = [" ::", " crate::", " self::", " super::"].iter().any(|p| code.contains(&format!("{USE}{}", p.trim())));
        if self.edition == "2015" && !own { "use self::" } else { "use " }
    }

    /// Writes one module so that every function keeps its original position.
    fn module(&mut self, path: &str, node: &Node, root: Option<&RootInfo>) -> Result<PathBuf> {
        let n = self.remaps.len();
        let dir = self.dir.join(format!("m{n}"));
        let rel = match node.first() {
            Some(i) => i.file.strip_prefix(self.cwd).unwrap_or(i.file.strip_prefix("/").unwrap()).to_path_buf(),
            None => PathBuf::from(format!("hot_module_{n}.rs")),
        };
        let file = dir.join(&rel);
        // rustc takes files of the same name for the same file. Two modules
        // written in one file therefore need two spellings of its name.
        let parent = rel.parent().unwrap();
        let mut shown = parent.to_path_buf();
        for _ in 0..self.names.iter().filter(|x| **x == rel).count() {
            let last = parent.file_name().or(self.cwd.file_name()).context("source file at the root")?;
            shown = shown.join("..").join(last);
        }
        self.names.push(rel.clone());
        self.remaps.push(format!("--remap-path-prefix={}={}", file.parent().unwrap().display(), shown.display()));

        let mut s = String::new();
        if let Some(r) = root {
            s += &self.lints("").replace("#[", "#![");
            for a in &r.attrs {
                s += a;
                s.push(' ');
            }
        }
        self.contents(path, node, root, &mut s, &mut 1)?;
        s.push('\n');
        std::fs::create_dir_all(file.parent().unwrap())?;
        std::fs::write(&file, s)?;
        Ok(file)
    }

    /// `line` is the line of the file that `s` ends in.
    fn contents(&mut self, path: &str, node: &Node, root: Option<&RootInfo>, s: &mut String, line: &mut usize) -> Result<()> {
        write!(s, "#[allow(unused_imports)] pub use {}{HOST}{path}::*; ", if self.edition == "2015" { "" } else { "::" })?;
        if let Some(r) = root {
            if self.any_async {
                write!(s, "#[allow(warnings)] #[path = {:?}] pub mod __hot_async; ", self.dir.join("async_rt.rs").display().to_string())?;
            }
            if self.harness {
                write!(s, "#[allow(warnings)] #[path = {:?}] pub mod __hot_tests; ", self.dir.join("test_rt.rs").display().to_string())?;
            }
            for i in &r.items {
                write!(s, "#[allow(unused)] {i} ")?;
            }
        }
        for i in &node.imports {
            write!(s, "#[allow(unused_imports)] {i} ")?;
        }
        let mut macros = BTreeSet::new();
        for m in node.items.iter().flat_map(|i| &i.piece.macros) {
            macros.insert(m);
        }
        // What this file contains, by line: items, and modules that are
        // written inside of it.
        enum Part<'x> {
            Item(&'x Item),
            Module(&'x str, &'x Node<'x>),
        }
        let mut parts: Vec<(usize, usize, Part)> = Vec::new();
        let lines = |i: &Item| (i.piece.line, i.piece.line + i.piece.code.matches('\n').count());
        let mut others = Vec::new();
        for (name, child) in &node.children {
            let here = node.first().is_some_and(|f| macros.is_empty() && child.only_file() == Some(&f.file));
            let span = child.all().into_iter().map(lines).reduce(|a, b| (a.0.min(b.0), a.1.max(b.1)));
            match span {
                Some((a, b)) if here && !node.items.iter().any(|i| (a..=b).contains(&i.piece.line)) => {
                    parts.push((a, b, Part::Module(name, child)))
                }
                _ => others.push((name, child)),
            }
        }
        // These come before the macros of this file: one that uses such a
        // macro has its own copy, and one that imports it would see it twice.
        for (name, child) in others {
            let p = self.module(&format!("{path}::{name}"), child, None)?;
            write!(s, "{}#[path = {:?}] pub mod {name}; ", self.lints(&format!("{path}::{name}")), p.display().to_string())?;
        }
        for m in macros {
            write!(s, "#[allow(unused)] {m} ")?;
            *line += m.matches('\n').count();
        }
        let main = node.items.first().map(|i| &i.file);
        parts.extend(node.items.iter().map(|i| (i.piece.line, 0, Part::Item(i))));
        parts.sort_by_key(|p| (matches!(p.2, Part::Item(i) if Some(&i.file) != main), p.0));
        for (_, _, part) in parts {
            let i = match part {
                Part::Module(name, child) => {
                    write!(s, "{}pub mod {name} {{ ", self.lints(&format!("{path}::{name}")))?;
                    self.contents(&format!("{path}::{name}"), child, None, s, line)?;
                    s.push_str("} ");
                    continue;
                }
                Part::Item(i) => i,
            };
            // What is added to the code goes on the line before.
            while *line + 1 < i.piece.line {
                s.push('\n');
                *line += 1;
            }
            let start = if *line < i.piece.line { format!("\n{}", " ".repeat(i.piece.column)) } else { String::new() };
            let code = i.code().replace(USE, self.use_keyword(&i.piece.code)).replacen(COLUMN, &start, 1);
            *line += code.matches('\n').count();
            *s += &code;
            s.push(' ');
        }
        Ok(())
    }
}

/// Codegen options that must not be, or need not be, repeated for a patch.
fn skip_codegen(v: &str) -> bool {
    let k = v.split('=').next().unwrap();
    [
        "metadata", "extra-filename", "incremental", "codegen-units", "linker", "linker-flavor", "link-arg",
        "link-args", "link-self-contained", "linker-features", "lto", "embed-bitcode", "debuginfo", "strip",
        "split-debuginfo", "save-temps", "opt-level", "link-dead-code", "relocation-model", "prefer-dynamic",
        "rpath", "instrument-coverage",
    ]
    .contains(&k)
}

/// The recorded arguments that decide how code is compiled.
/// Dependencies in `patched` (store name, file) are replaced by their patch.
fn inherited_args(r: &Recorded, patched: &[(&str, &Path)]) -> Vec<String> {
    let mut out = Vec::new();
    let all: Vec<&String> = r.args[1..].iter().chain(&r.extra_args).collect();
    let mut i = 0;
    while i < all.len() {
        let a = all[i].as_str();
        let next = all.get(i + 1).map(|s| s.as_str()).unwrap_or("");
        match a {
            "-Z" if next.starts_with("threads") => i += 1,
            _ if a.starts_with("-Zthreads") => {}
            "--extern" if let Some((name, path)) = next.split_once('=')
                && let Some(p) = patched.iter().find(|p| store_id(Path::new(path)) == Some(p.0)) =>
            {
                out.extend([a.to_string(), format!("{name}={}", p.1.display())]);
                i += 1;
            }
            "--extern" | "-L" | "--cfg" | "--edition" | "-Z" => {
                out.extend([a.to_string(), next.to_string()]);
                i += 1;
            }
            "-C" => {
                if !skip_codegen(next) {
                    out.push(format!("-C{next}"));
                }
                i += 1;
            }
            _ if a.starts_with("-C") => {
                if !skip_codegen(&a[2..]) {
                    out.push(a.to_string());
                }
            }
            "-Zalways-encode-mir" => {}
            _ if ["--edition=", "--cfg=", "-L", "-Z"].iter().any(|p| a.starts_with(p)) => out.push(a.to_string()),
            _ => {}
        }
        i += 1;
    }
    // Cargo names direct dependencies by path only. They are also needed as
    // indirect dependencies of the crate being extended.
    let dirs: BTreeSet<_> = r.externs().filter_map(|p| p.parent()).collect();
    out.extend(dirs.iter().map(|d| format!("-Ldependency={}", d.display())));
    out
}

/// Errors that say something about the edited code, not about how it was
/// lifted out of its crate.
fn definite(code: &str) -> bool {
    const TYPES_AND_BORROWS: &[&str] = &[
        "E0004", "E0005", "E0023", "E0026", "E0027", "E0040", "E0054", "E0057", "E0060", "E0061", "E0062", "E0063",
        "E0067", "E0069", "E0070", "E0133", "E0267", "E0268", "E0308", "E0368", "E0369", "E0381", "E0382", "E0384", "E0499",
        "E0502", "E0503", "E0505", "E0506", "E0507", "E0515", "E0594", "E0596", "E0597", "E0600", "E0604", "E0605",
        "E0606", "E0607", "E0608", "E0614", "E0618", "E0716",
    ];
    TYPES_AND_BORROWS.contains(&code)
}

/// Where and with what a job is compiled.
pub struct Env<'a> {
    pub driver: &'a Path,
    pub work: PathBuf,
    /// Source files of the crate.
    pub files: Vec<PathBuf>,
    /// Patches of dependencies: store name and metadata.
    pub patched: Vec<(&'a str, &'a Path)>,
    /// Directories with patches that may be needed indirectly.
    pub search: Vec<PathBuf>,
    /// `<crate> <number>` for each definition that must not be found.
    pub hide: String,
    /// Write metadata here for patches of other crates.
    pub metadata: Option<PathBuf>,
    /// Only look for errors and warnings.
    pub check: bool,
    /// Differs after each full build.
    pub session: Option<(i64, u64)>,
}

/// What a patch was made from. Someone who edits several crates before the
/// next full build changes one at a time; the patches of the others are kept.
#[derive(Serialize, Deserialize)]
struct Saved {
    key: u64,
    /// Every crate that the compiler loaded.
    seen: BTreeSet<String>,
    /// Files and variables that the code itself names.
    files: Vec<(PathBuf, u64)>,
    vars: Vec<(String, Option<u64>)>,
    warnings: Vec<String>,
}

/// Everything in a directory, to tell whether it is the same as before.
fn contents(dir: &Path, out: &mut Vec<(PathBuf, u64)>) -> Result<()> {
    for e in std::fs::read_dir(dir)? {
        let p = e?.path();
        if p.is_dir() { contents(&p, out)? } else { out.push((p.clone(), hash_file(&p))) }
    }
    Ok(())
}

pub struct Compiled {
    pub object: Vec<u8>,
    /// What the compiler said when checking.
    pub warnings: Vec<String>,
}

/// Compiles the patch of one crate.
pub fn compile(env: &Env, job: &Job) -> Result<std::result::Result<Compiled, Failure>> {
    let (out_dir, r, items) = (&env.work, &job.rec, &job.items);
    let work = &out_dir.join("src");
    let _ = std::fs::remove_dir_all(work);
    std::fs::create_dir_all(work)?;
    let mut root = Node::default();
    fn at<'a, 'b>(mut n: &'b mut Node<'a>, module: &str) -> &'b mut Node<'a> {
        for part in module.split("::").filter(|p| !p.is_empty()) {
            n = n.children.entry(part.to_string()).or_default();
        }
        n
    }
    for i in items {
        at(&mut root, &i.module).items.push(i);
    }
    for (m, v) in &job.imports {
        at(&mut root, m).imports.extend(v);
    }
    let root_file = r.root_file().context("no crate root")?;
    let mut info = root_info(&std::fs::read_to_string(&root_file)?, HOST);
    for m in &info.macro_mods {
        info.items.extend(file_macros(root_file.parent().unwrap(), m, &|p| env.files.iter().any(|f| **f == *p))?);
    }
    // A macro in scope that is also imported has to be the same one twice.
    info.find_exported();
    let mut by_path = Vec::new();
    for i in items {
        let Some((all, names)) = job.from_root.get(&i.module) else { continue };
        let mut w = Default::default();
        crate::diff::words(&i.piece.code, &mut w);
        for n in info.exported.iter().filter(|n| w.contains(*n) && (*all || names.contains(*n))) {
            by_path.push((&i.module, format!("use crate::{n};")));
        }
    }
    for (m, code) in &by_path {
        let node = at(&mut root, m);
        if !node.imports.contains(&code) {
            node.imports.push(code);
        }
    }
    let inherited = inherited_args(r, &env.patched);
    let any_async = items.iter().any(|i| i.future.is_some());
    if any_async {
        std::fs::write(work.join("async_rt.rs"), include_str!("async_rt.rs"))?;
    }
    // Test macros emit `#[test]`, which removes the function in other builds.
    let test_macro = items.iter().any(|i| i.piece.test_macro);
    if test_macro || job.tests.is_some() {
        info.attrs.push("#![no_main]".into());
    }
    if let Some(gone) = &job.tests {
        info.attrs.extend(
            [
                "#![feature(custom_test_frameworks, test)]",
                "#![test_runner(crate::__hot_tests::run)]",
                "#![reexport_test_harness_main = \"__hot_harness\"]",
            ]
            .map(String::from),
        );
        let rt = include_str!("test_rt.rs")
            .replace("__hot_tests_entry", &harness_entry(job.krate))
            .replace("&[\"GONE\"]", &format!("&{gone:?}"));
        std::fs::write(work.join("test_rt.rs"), rt)?;
    }
    let mut w = Writer {
        dir: work,
        cwd: &r.cwd,
        edition: edition(r).to_string(),
        remaps: vec![format!("--remap-path-prefix={}=", r.cwd.display())],
        names: Vec::new(),
        lints: &job.lints,
        any_async,
        harness: job.tests.is_some(),
    };
    let main = w.module("", &root, Some(&info))?;

    let name = r.crate_name();
    let id = job.dir.file_name().unwrap().to_str().unwrap();
    let meta = if r.exe {
        job.dir.join(format!("lib{name}.rmeta"))
    } else {
        r.cwd.join(&r.out_dir).join(format!("lib{id}.rmeta"))
    };
    let hide = out_dir.join("hide");
    std::fs::write(&hide, &env.hide)?;
    let [obj, deps, seen, saved] = ["patch.o", "patch.d", "seen", "saved.json"].map(|n| out_dir.join(n));
    let mut emit = vec![format!("dep-info={}", deps.display())];
    if !env.check {
        emit.push(format!("obj={}", obj.display()));
    }
    if env.check || env.metadata.is_some() {
        emit.push(format!("metadata={}", env.metadata.clone().unwrap_or(out_dir.join("patch.rmeta")).display()));
    }
    let mut c = Command::new(env.driver);
    c.arg("rustc")
        .args(["--crate-name", name, if test_macro || job.tests.is_some() { "--test" } else { "--crate-type=lib" }])
        .arg(format!("--emit={}", emit.join(",")))
        // The default is the current directory, which is the user's project,
        // where two builds of one crate would also overwrite each other's files.
        .arg(format!("-Ztemps-dir={}", work.display()))
        .arg(&main)
        .arg("--extern")
        .arg(format!("{HOST}={}", meta.display()))
        .args(&inherited)
        .args(&w.remaps)
        .args(env.search.iter().map(|d| format!("-Ldependency={}", d.display())))
        .arg(format!("-Cmetadata=hotpatch-{id}"))
        .args(["-Copt-level=0", "-Crelocation-model=static", "-Ccodegen-units=1"])
        // The compiler remembers `TypeId` hashes per thread, and `open_fields`
        // in the driver relies on them being remembered.
        .args(["-Zunstable-options", "--jobs-frontend=1"])
        .args(["-Zshare-generics=no", "-Zwrite-long-types-to-disk=no", "-Aexplicit_builtin_cfgs_in_flags"])
        .args((!env.check).then_some("--cap-lints=allow"))
        .arg("--error-format=json")
        .args(std::io::stderr().is_terminal().then_some("--json=diagnostic-rendered-ansi"))
        .args((r.test && !test_macro && job.tests.is_none()).then_some("--cfg=test"))
        .current_dir(&r.cwd)
        .envs(&r.env)
        .env("FASTER_PATCH_META", &meta)
        .env("FASTER_HIDE", &hide)
        .env("FASTER_SEEN", &seen)
        .env_remove("FASTER_STORE")
        .env_remove("MAKEFLAGS")
        .env_remove("CARGO_MAKEFLAGS");

    let mut sources = Vec::new();
    contents(work, &mut sources)?;
    sources.sort();
    let patched: Vec<_> = env.patched.iter().map(|p| hash_file(p.1)).collect();
    let command = format!("{c:?}");
    let key = |seen: &BTreeSet<String>| {
        let hidden: Vec<&str> = env.hide.lines().filter(|l| l.split_once(' ').is_some_and(|x| x.0 == "." || seen.contains(x.0))).collect();
        hash((&command, &sources, &patched, hidden, env.session, stat(env.driver)))
    };
    let var = |k: &str| r.env.get(k).map(hash).or_else(|| env_hash(k));
    let known = std::fs::read(&saved).ok().and_then(|b| serde_json::from_slice::<Saved>(&b).ok());
    if let Some(k) = known
        && k.key == key(&k.seen)
        && k.files.iter().all(|f| hash_file(&f.0) == f.1)
        && k.vars.iter().all(|v| var(&v.0) == v.1)
        && env.metadata.as_ref().is_none_or(|m| m.exists())
        && let Some(object) = if env.check { Some(Vec::new()) } else { std::fs::read(&obj).ok() }
    {
        return Ok(Ok(Compiled { object, warnings: k.warnings }));
    }
    for f in [&saved, &seen, &deps] {
        let _ = std::fs::remove_file(f);
    }
    let started = std::time::SystemTime::now();
    let out = c.output().with_context(|| env.driver.display().to_string())?;
    #[derive(Deserialize)]
    struct Code {
        code: String,
    }
    #[derive(Deserialize)]
    struct Msg {
        level: String,
        rendered: Option<String>,
        code: Option<Code>,
    }
    let err = String::from_utf8_lossy(&out.stderr);
    let (mut text, mut all_definite, mut any) = (Vec::new(), true, false);
    let mut warnings = Vec::new();
    let lint = |m: &Msg| env.check && m.code.as_ref().is_some_and(|c| CHECKED.contains(&&*c.code));
    for l in err.lines() {
        match serde_json::from_str::<Msg>(l) {
            Ok(m) if m.level == "error" => {
                let summary = m.code.is_none();
                if !summary {
                    any = true;
                    all_definite &= lint(&m) || definite(&m.code.unwrap().code);
                } else if !m.rendered.as_ref().is_some_and(|r| r.contains("aborting due to")) {
                    all_definite = false;
                }
                text.push(m.rendered.unwrap_or_default());
            }
            Ok(m) => {
                if lint(&m) {
                    warnings.push(m.rendered.unwrap_or_default());
                }
            }
            Err(_) => {
                all_definite = false;
                text.push(format!("{l}\n"));
            }
        }
    }
    if out.status.success() {
        let object = if env.check { Vec::new() } else { std::fs::read(&obj)? };
        if let (Ok(seen), Some((files, vars))) = (std::fs::read_to_string(&seen), dep_info(&deps)) {
            let seen = seen.lines().map(String::from).collect();
            let files: Vec<_> = files.into_iter().map(|f| r.cwd.join(f)).filter(|f| !f.starts_with(work)).collect();
            // One that was written meanwhile may not be what the compiler read.
            let settled = |f: &PathBuf| std::fs::metadata(f).and_then(|m| m.modified()).is_ok_and(|t| t < started);
            let s = Saved {
                key: key(&seen),
                files: files.iter().map(|f| (f.clone(), hash_file(f))).collect(),
                vars: vars.into_iter().map(|v| (v.clone(), var(&v))).collect(),
                warnings: warnings.clone(),
                seen,
            };
            if files.iter().all(settled) {
                std::fs::write(&saved, serde_json::to_vec(&s)?)?;
            }
        }
        return Ok(Ok(Compiled { object, warnings }));
    }
    Ok(Err(if any && all_definite { Failure::Definite([warnings, text].concat()) } else { Failure::Unsure(text) }))
}

/// Symbol of the function that takes the place of the test harness.
pub fn harness_entry(krate: usize) -> String {
    format!("__hot_tests_{krate}")
}

/// The functions of the test binary that the patch for `row` replaces.
pub fn edits_for(number: usize, row: &Row, f: &Piece) -> std::result::Result<Vec<Edit>, String> {
    let new = format!("__hot_{number}");
    if !f.is_async {
        return Ok(vec![Edit { old: row.symbol.clone(), inline: row.flags.contains('n'), new }]);
    }
    let fut = row.future.as_ref().filter(|x| x.args.len() == f.inputs).ok_or("is async in an unusual way")?;
    // Every crate that awaits the function may have its own copies.
    Ok(vec![
        Edit { old: fut.drop.clone(), inline: true, new: format!("{new}d") },
        Edit { old: fut.poll.clone(), inline: true, new },
    ])
}
