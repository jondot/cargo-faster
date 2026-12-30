//! From what changed in the sources to what each crate's patch contains: the
//! edited code, everything that must be compiled again because it uses
//! something with a new version, and the imports that make new code visible.
use crate::diff::{self, Diff, Found, Kind, Leaf, MOD_DIR, Piece, Pos, Source};
use crate::link::Edit;
use crate::patch::{self, Item, Recorded, Row};
use crate::session::{Session, show};
use anyhow::Result;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

/// More than this is better left to a real build.
const MAX_ITEMS: usize = 400;

/// One crate's share of the patch.
pub struct Job {
    /// For each module: does it import everything from the root of the crate,
    /// and which names?
    pub from_root: BTreeMap<String, (bool, BTreeSet<String>)>,
    /// Index into `Session::crates`.
    pub krate: usize,
    pub dir: PathBuf,
    pub rec: Recorded,
    pub items: Vec<Item>,
    /// `use` items by module.
    pub imports: BTreeMap<String, BTreeSet<String>>,
    /// Crates whose patch this one must be compiled against.
    pub deps: BTreeSet<usize>,
    /// Set if tests were added or removed: names that no longer exist.
    pub tests: Option<Vec<String>>,
    /// Lint levels of modules, when checking.
    pub lints: HashMap<String, String>,
}

pub struct Plan {
    pub jobs: Vec<Job>,
    pub edits: Vec<Edit>,
    /// Definitions that have a new version, by crate.
    pub hidden: BTreeMap<usize, BTreeSet<u32>>,
    /// Functions and items in the patch, counted once.
    pub total: usize,
}

struct Crate {
    dir: PathBuf,
    rec: Recorded,
    rows: Vec<Row>,
    at: HashMap<(PathBuf, Pos), Vec<usize>>,
    by_number: HashMap<u32, usize>,
    /// Module -> its file and the inline modules inside of that.
    mods: HashMap<String, (PathBuf, Vec<String>)>,
    /// Modules that are whole files, by file.
    files: HashMap<PathBuf, Vec<String>>,
    /// Lint levels of modules, when checking.
    lints: HashMap<String, String>,
    /// `<number>` or `<crate>:<number>` -> what refers to it.
    users: Option<HashMap<String, Vec<Option<u32>>>>,
    items: Vec<Item>,
    imports: BTreeMap<String, BTreeMap<(Vec<String>, String), String>>,
    /// Names with a new version, by module.
    defined: HashMap<String, HashSet<String>>,
    /// Traits that carry new methods: module, number, name.
    methods: Vec<(String, usize, String)>,
    /// Has new impls, which are used without a name.
    impls: bool,
    new_uses: bool,
    deps: BTreeSet<usize>,
    tests: Option<Vec<String>>,
    hidden: BTreeSet<u32>,
}

impl Crate {
    fn load(dir: PathBuf) -> Result<Crate> {
        let rec = Recorded::load(&dir)?;
        let rows = patch::load_index(&dir, &rec.cwd)?;
        let mut at: HashMap<_, Vec<usize>> = HashMap::new();
        let mut by_number = HashMap::new();
        for (i, r) in rows.iter().enumerate() {
            at.entry((r.file.clone(), r.pos)).or_default().push(i);
            by_number.insert(r.number, i);
        }
        let (mut mods, mut files): (HashMap<_, _>, HashMap<_, Vec<String>>) = Default::default();
        let text = std::fs::read_to_string(dir.join("mods.tsv"))?;
        let all: Vec<Vec<&str>> = text.lines().map(|l| l.split('\t').collect()).collect();
        let whole: HashSet<(&str, &str)> = all.iter().filter(|f| f[0] == "f").map(|f| (f[1], f[2])).collect();
        let lints = all.iter().filter(|f| !f[3].is_empty()).map(|f| (f[2].to_string(), f[3].to_string())).collect();
        for f in &all {
            let path = rec.cwd.join(f[1]);
            let (mut m, mut inline) = (f[2], Vec::new());
            while !whole.contains(&(f[1], m)) && !m.is_empty() {
                let (up, last) = m.rsplit_once("::").unwrap_or(("", m));
                inline.insert(0, last.to_string());
                m = up;
            }
            if inline.is_empty() {
                files.entry(path.clone()).or_default().push(f[2].to_string());
            }
            mods.insert(f[2].to_string(), (path, inline));
        }
        Ok(Crate {
            dir, rec, rows, at, by_number, mods, files, lints,
            users: None,
            items: Vec::new(),
            imports: BTreeMap::new(),
            defined: HashMap::new(),
            methods: Vec::new(),
            impls: false,
            new_uses: false,
            deps: BTreeSet::new(),
            tests: None,
            hidden: BTreeSet::new(),
        })
    }
    fn load_users(&mut self) -> Result<()> {
        if self.users.is_some() {
            return Ok(());
        }
        let mut m: HashMap<String, Vec<Option<u32>>> = HashMap::new();
        for l in std::fs::read_to_string(self.dir.join("uses.tsv"))?.lines() {
            let (owner, refs) = l.split_once('\t').unwrap_or((l, ""));
            for r in refs.split(' ').filter(|r| !r.is_empty()) {
                m.entry(r.to_string()).or_default().push(owner.parse().ok());
            }
        }
        self.users = Some(m);
        Ok(())
    }
    fn is_active(&self) -> bool {
        !self.items.is_empty() || !self.imports.is_empty() || self.tests.is_some()
    }
    fn edition_2015(&self) -> bool {
        patch::edition(&self.rec) == "2015"
    }
}

fn join(m: &str, name: &str) -> String {
    if m.is_empty() { name.to_string() } else { format!("{m}::{name}") }
}

type Fns = HashMap<Pos, (Found<'static>, Found<'static>)>;

struct Planner<'a> {
    s: &'a Session,
    /// Nothing is going to run.
    check: bool,
    crates: Vec<Crate>,
    /// Old and new version of each source file. The program ends soon, so
    /// they are never freed.
    sources: HashMap<PathBuf, (&'static Source, &'static Source)>,
    fns: HashMap<PathBuf, Fns>,
    edits: Vec<Edit>,
    /// How many numbers each crate has used.
    numbers: HashMap<usize, usize>,
    /// Functions already dealt with.
    done: HashSet<(usize, PathBuf, Pos)>,
    /// Definitions whose users are still to be found: crate, number, name.
    /// The last is set for tests, which generated code refers to.
    todo: Vec<(usize, u32, String, bool)>,
    names: HashSet<String>,
    imported: HashMap<(usize, String, String), bool>,
    counted: HashSet<(PathBuf, usize, String)>,
}

/// What `build` was asked to do cannot be done by a patch.
type Can<T> = std::result::Result<T, String>;

pub struct Changed {
    pub path: PathBuf,
    pub old: Source,
    pub new: Source,
    pub diff: Diff,
}

pub fn plan(s: &Session, store: &Path, changed: Vec<Changed>, check: bool) -> Result<Can<Plan>> {
    let mut crates = Vec::new();
    let loaded: Vec<_> = std::thread::scope(|sc| {
        let hs: Vec<_> = s.crates.iter().map(|c| sc.spawn(|| Crate::load(store.join(&c.id)))).collect();
        hs.into_iter().map(|h| h.join().expect("load thread")).collect()
    });
    for c in loaded {
        crates.push(c?);
    }
    let mut p = Planner {
        s,
        check,
        crates,
        sources: HashMap::new(),
        fns: HashMap::new(),
        edits: Vec::new(),
        numbers: HashMap::new(),
        done: HashSet::new(),
        todo: Vec::new(),
        names: HashSet::new(),
        imported: HashMap::new(),
        counted: HashSet::new(),
    };
    let mut diffs = Vec::new();
    for c in changed {
        p.sources.insert(c.path.clone(), (Box::leak(Box::new(c.old)), Box::leak(Box::new(c.new))));
        diffs.push((c.path, c.diff));
    }
    for (path, d) in &diffs {
        if let Err(why) = p.changes(path, d) {
            return Ok(Err(format!("{}: {why}", show(path))));
        }
    }
    if !p.todo.is_empty() {
        for c in &mut p.crates {
            c.load_users()?;
        }
    }
    Ok(p.finish())
}

impl Planner<'_> {
    fn source(&mut self, path: &Path) -> Can<(&'static Source, &'static Source)> {
        if let Some(s) = self.sources.get(path) {
            return Ok(*s);
        }
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", show(path)))?;
        let s: &'static Source = Box::leak(Box::new(Source::parse(text).ok_or("a source file has unusual syntax")?));
        self.sources.insert(path.to_path_buf(), (s, s));
        Ok((s, s))
    }

    fn changes(&mut self, path: &Path, d: &Diff) -> Can<()> {
        for change in &d.changes {
            let mut found = false;
            for ci in 0..self.crates.len() {
                let Some(mods) = self.crates[ci].files.get(path).cloned() else { continue };
                for file_mod in mods {
                    let module = change.module.iter().fold(file_mod, |m, n| join(&m, n));
                    match &change.kind {
                        Kind::Edited { old } => found |= self.recompile(ci, path, *old)?,
                        Kind::Replaced { old, new } => {
                            let key = (path.to_path_buf(), *old);
                            let Some(rows) = self.crates[ci].at.get(&key).cloned() else { continue };
                            found = true;
                            if !self.done.insert((ci, key.0, key.1)) {
                                continue;
                            }
                            self.hide(ci, &rows, &change.name, change.is_test);
                            if change.is_test {
                                self.test_gone(ci, &module, &change.name)?;
                            }
                            if let Some(new) = new {
                                let mut new = new.clone();
                                new.lints.insert_str(0, &self.crates[ci].rows[rows[0]].lints);
                                self.add(ci, &module, path, new, change.importable)?;
                            }
                        }
                        Kind::Added(new) => {
                            if !self.crates[ci].mods.contains_key(&module) {
                                continue;
                            }
                            found = true;
                            if change.is_test && self.crates[ci].rec.test {
                                self.test_gone(ci, &module, &change.name)?;
                            }
                            self.add(ci, &module, path, new.clone(), change.importable)?;
                        }
                        Kind::TestsRemoved => {
                            found |= self.crates[ci].mods.contains_key(&join(&module, &change.name));
                            self.test_gone(ci, &module, &change.name)?;
                        }
                    }
                }
            }
            if !found {
                // Tests of a crate that this run has only as a dependency.
                let absent = |c: &Crate, m: &String| {
                    c.mods.contains_key(m) && !c.mods.contains_key(&change.module.iter().fold(m.clone(), |m, n| join(&m, n)))
                };
                if self.crates.iter().all(|c| c.files.get(path).is_none_or(|v| v.iter().all(|m| absent(c, m))))
                    && self.source(path)?.1.is_test_module(&change.module)
                {
                    continue;
                }
                return Err(format!("`{}` is not compiled in this configuration", change.name));
            }
        }
        for (inline, leaf) in &d.uses {
            for c in &mut self.crates {
                for file_mod in c.files.get(path).cloned().unwrap_or_default() {
                    let module = inline.iter().fold(file_mod, |m, n| join(&m, n));
                    if c.mods.contains_key(&module) {
                        c.imports.entry(module).or_default().insert((leaf.path.clone(), leaf.name.clone()), leaf.code());
                        c.new_uses = true;
                    }
                }
            }
        }
        Ok(())
    }

    /// The test harness has to forget this test, or everything in this module.
    fn test_gone(&mut self, ci: usize, module: &str, name: &str) -> Can<()> {
        let c = &mut self.crates[ci];
        if !c.rec.test {
            return Ok(());
        }
        if c.rec.args.iter().any(|a| a.contains("panic-abort-tests")) {
            return Err("tests changed, and they abort on panics".into());
        }
        c.tests.get_or_insert_default().push(join(module, name));
        Ok(())
    }

    /// Whatever uses these definitions must be compiled again.
    fn hide(&mut self, ci: usize, rows: &[usize], name: &str, is_test: bool) {
        for r in rows {
            let n = self.crates[ci].rows[*r].number;
            if self.crates[ci].hidden.insert(n) {
                self.todo.push((ci, n, name.to_string(), is_test));
            }
        }
    }

    /// The first of `n` new numbers. They do not depend on what is edited in
    /// other crates, whose patches can then be used again.
    fn number(&mut self, ci: usize, n: usize) -> usize {
        let used = self.numbers.entry(ci).or_default();
        *used += n;
        ci * 1_000_000 + *used - n
    }

    fn count(&mut self, path: &Path, p: &Piece) -> Can<()> {
        self.counted.insert((path.to_path_buf(), p.line, p.name.clone()));
        if self.counted.len() > MAX_ITEMS && std::env::var_os("FASTER_NO_LIMIT").is_none() {
            return Err("too much code depends on the change".into());
        }
        Ok(())
    }

    /// Adds a new item under its own name.
    fn add(&mut self, ci: usize, module: &str, path: &Path, mut p: Piece, importable: bool) -> Can<()> {
        self.count(path, &p)?;
        let number = self.number(ci, 1);
        let c = &mut self.crates[ci];
        if p.code.contains(MOD_DIR) {
            // Where the file of a new module must be.
            let (file, inline) = &c.mods[module];
            let mut dir = file.parent().unwrap().to_path_buf();
            let root = c.rec.root_file().is_some_and(|r| r == *file);
            if !root && !file.ends_with("mod.rs") {
                dir.push(file.file_stem().unwrap());
            }
            dir.extend(inline);
            if !dir.join(format!("{}.rs", p.name)).exists() {
                p.code = p.code.replace(&format!("{}.rs\"", p.name), &format!("{}/mod.rs\"", p.name));
            }
            p.code = p.code.replace(MOD_DIR, &dir.display().to_string());
        }
        if p.method {
            c.methods.push((module.to_string(), number, p.name.clone()));
        } else if importable && !p.name.is_empty() {
            c.defined.entry(module.to_string()).or_default().insert(p.name.clone());
        } else {
            c.impls = true;
        }
        if c.rec.test && p.code.contains("#[path =") {
            // The new file may have tests in it.
            c.tests.get_or_insert_default();
        }
        self.names.insert(p.name.clone());
        c.items.push(Item { number, file: path.to_path_buf(), module: module.to_string(), piece: p, future: None });
        Ok(())
    }

    /// Compiles the function that was at this position again: in place if its
    /// callers can stay as they are. False if it is not in this crate.
    fn recompile(&mut self, ci: usize, path: &Path, pos: Pos) -> Can<bool> {
        let Some(all) = self.crates[ci].at.get(&(path.to_path_buf(), pos)).cloned() else { return Ok(false) };
        if !self.done.insert((ci, path.to_path_buf(), pos)) {
            return Ok(true);
        }
        let (old, new) = self.source(path)?;
        let fns = self.fns.entry(path.to_path_buf()).or_insert_with(|| diff::functions(old, new));
        let row = &self.crates[ci].rows[all[0]];
        let Some((_, f)) = fns.get(&pos) else { return Err(format!("code made by a macro in `{}` must change", row.module)) };
        let name = f.name();
        let flagged = |r: &Row| {
            let bad = [('c', "is const"), ('g', "is generic"), ('i', "is always inlined")];
            bad[..if self.check { 1 } else { 3 }].iter().find(|(k, _)| r.flags.contains(*k)).map(|x| x.1.to_string())
        };
        let attempt = || -> Can<Vec<(Piece, usize)>> {
            let rows = &self.crates[ci].rows;
            if let Some(why) = all.iter().find_map(|r| flagged(&rows[*r])) {
                return Err(why);
            }
            let p = diff::in_place(f, &new.text, self.check)?;
            // Macros can make several functions of one name.
            let nested = p.nested && all.iter().any(|r| rows[*r].flags.contains('b'));
            Ok(all.iter().filter(|r| rows[**r].flags.contains('b') == nested).map(|r| (p.clone(), *r)).collect())
        };
        let why = match attempt() {
            Ok(v) => {
                let first = self.number(ci, v.len());
                let mut edits = Vec::new();
                let mut items = Vec::new();
                let mut bad = None;
                for (i, (mut p, r)) in v.into_iter().enumerate() {
                    let row = &self.crates[ci].rows[r];
                    p.lints.insert_str(0, &row.lints);
                    match patch::edits_for(first + i, row, &p) {
                        Ok(e) => edits.extend(e),
                        Err(w) => bad = Some(w),
                    }
                    let future = row.future.clone().filter(|_| p.is_async);
                    let module = row.module.clone();
                    items.push(Item { number: first + i, file: path.to_path_buf(), module, piece: p, future });
                }
                match bad {
                    None => {
                        for i in &items {
                            self.count(path, &i.piece)?;
                        }
                        self.edits.extend(edits);
                        self.crates[ci].items.extend(items);
                        return Ok(true);
                    }
                    Some(w) => w,
                }
            }
            Err(w) => w,
        };
        let f = &self.fns[path][&pos].1;
        let mut p = diff::copy(f, &new.text).map_err(|w| format!("`{name}` {why} and {w}"))?;
        let is_test = f.is_test();
        let importable = !p.method;
        let plain = all.iter().find(|r| !self.crates[ci].rows[**r].flags.contains('b'));
        let row = &self.crates[ci].rows[*plain.unwrap_or(&all[0])];
        p.lints.insert_str(0, &row.lints);
        let mut module = row.module.clone();
        if plain.is_none() {
            module = module.rsplit_once("::").map_or(String::new(), |x| x.0.to_string());
        }
        self.hide(ci, &all, &name, is_test);
        if is_test {
            self.test_gone(ci, &module, &name)?;
        }
        self.add(ci, &module, path, p, importable)?;
        Ok(true)
    }

    fn users(&mut self) -> Can<()> {
        while let Some((ci, number, name, is_test)) = self.todo.pop() {
            for user in 0..self.crates.len() {
                let key = if user == ci { number.to_string() } else { format!("{}:{number}", self.s.crates[ci].id) };
                let c = &self.crates[user];
                let Some(owners) = c.users.as_ref().unwrap().get(&key) else { continue };
                for o in owners.clone() {
                    let Some(o) = o else { return Err(format!("`{name}` is used outside of functions")) };
                    let Some(r) = self.crates[user].by_number.get(&o) else {
                        if is_test {
                            continue; // its entry in the list of tests
                        }
                        return Err(format!("`{name}` is used by code that a macro made"));
                    };
                    let r = &self.crates[user].rows[*r];
                    if r.flags.contains('s') {
                        if self.done.contains(&(user, r.file.clone(), r.pos)) {
                            continue;
                        }
                        return Err(format!("`{name}` is used by a constant"));
                    }
                    let (file, pos) = (r.file.clone(), r.pos);
                    self.recompile(user, &file, pos).map_err(|w| format!("`{name}` changed for its users: {w}"))?;
                }
            }
        }
        Ok(())
    }

    /// Follows a path from a `use` in `module` to a crate and module.
    fn resolve(&self, ci: usize, module: &str, path: &[String]) -> Option<(usize, String)> {
        let c = &self.crates[ci];
        let mut it = path.iter().peekable();
        let first = it.peek()?.as_str();
        let external = |name: &str| -> Option<usize> {
            let id = c.rec.extern_id(name)?;
            self.s.crates.iter().position(|x| x.id == id)
        };
        let (mut k, mut m) = (ci, module.to_string());
        match first {
            "crate" => m = String::new(),
            "self" => {}
            "super" => {
                while it.next_if(|s| *s == "super").is_some() {
                    m = m.rsplit_once("::").map_or(String::new(), |x| x.0.to_string());
                }
                for s in it {
                    m = join(&m, s);
                    c.mods.contains_key(&m).then_some(())?;
                }
                return Some((k, m));
            }
            "" => {
                it.next();
                k = external(it.peek()?)?;
                m = String::new();
            }
            _ => {
                let from = if c.edition_2015() { "" } else { module };
                let child = join(from, first);
                if c.mods.contains_key(&child) {
                    m = child;
                } else {
                    k = external(first)?;
                    m = String::new();
                }
            }
        }
        it.next();
        for s in it {
            m = join(&m, s);
            self.crates[k].mods.contains_key(&m).then_some(())?;
        }
        Some((k, m))
    }

    /// If `name` in this module now means something new, imports that in the
    /// patch, the way the sources do.
    fn import(&mut self, ci: usize, module: &str, name: &str) -> Can<bool> {
        if self.crates[ci].defined.get(module).is_some_and(|d| d.contains(name)) {
            return Ok(true);
        }
        let key = (ci, module.to_string(), name.to_string());
        if let Some(r) = self.imported.get(&key) {
            return Ok(*r);
        }
        self.imported.insert(key.clone(), false);
        let Some((file, inline)) = self.crates[ci].mods.get(module).cloned() else { return Ok(false) };
        let (_, src) = self.source(&file)?;
        let leaves: Vec<Leaf> = src.uses().into_iter().filter(|(m, _)| *m == inline).map(|x| x.1).collect();
        let add = |p: &mut Self, l: &Leaf| {
            let imports = p.crates[ci].imports.entry(module.to_string()).or_default();
            imports.insert((l.path.clone(), l.name.clone()), l.code());
        };
        let mut result = false;
        let mut explicit = false;
        for l in leaves.iter().filter(|l| l.name == name) {
            explicit = true;
            let Some((orig, path)) = l.path.split_last() else { continue };
            let Some((k, m)) = self.resolve(ci, module, if path.is_empty() { &[] } else { path }).or_else(|| {
                // `use name;` of a crate or of a sibling.
                None
            }) else {
                continue;
            };
            if self.import(k, &m, orig)? {
                self.uses_crate(ci, k);
                add(self, l);
                result = true;
            }
        }
        if !explicit && !src.defines(&inline, name) {
            for l in leaves.iter().filter(|l| l.name == "*") {
                let Some((k, m)) = self.resolve(ci, module, &l.path) else { continue };
                if self.passes_on(k, &m, name, (k == ci).then_some(module))? && self.import(k, &m, name)? {
                    self.uses_crate(ci, k);
                    let mut path = l.path.clone();
                    path.push(name.to_string());
                    add(self, &Leaf { before: l.before.clone(), path, name: name.to_string() });
                    result = true;
                    break;
                }
            }
        }
        self.imported.insert(key, result);
        Ok(result)
    }

    /// Does a glob import of the module `m`, written in `from` or in another
    /// crate, get what `m` itself imports as `name`?
    fn passes_on(&mut self, k: usize, m: &str, name: &str, from: Option<&str>) -> Can<bool> {
        if self.crates[k].defined.get(m).is_some_and(|d| d.contains(name)) {
            return Ok(true);
        }
        if from.is_some_and(|f| m.is_empty() || f == m || f.strip_prefix(m).is_some_and(|r| r.starts_with("::"))) {
            return Ok(true); // Modules see what those around them import.
        }
        let Some((file, inline)) = self.crates[k].mods.get(m).cloned() else { return Ok(false) };
        let (_, src) = self.source(&file)?;
        let leaves: Vec<Leaf> = src.uses().into_iter().filter(|(p, _)| *p == inline).map(|x| x.1).collect();
        let named = leaves.iter().any(|l| l.name == name);
        Ok(leaves.iter().any(|l| l.name == if named { name } else { "*" } && l.before.contains("pub")))
    }

    /// Names that a module gets from the root of its own crate by `use`, and
    /// whether it gets all of them.
    fn from_root(&mut self, ci: usize, module: &str, seen: &mut HashSet<String>) -> Can<(bool, BTreeSet<String>)> {
        let mut r = (false, BTreeSet::new());
        if !seen.insert(module.to_string()) {
            return Ok(r);
        }
        let Some((file, inline)) = self.crates[ci].mods.get(module).cloned() else { return Ok(r) };
        let (_, src) = self.source(&file)?;
        for l in src.uses().into_iter().filter(|(p, _)| *p == inline).map(|x| x.1) {
            let glob = l.name == "*";
            let path = if glob { &l.path[..] } else { &l.path[..l.path.len().saturating_sub(1)] };
            let Some((k, m)) = self.resolve(ci, module, path) else { continue };
            if k != ci || (!glob && l.path.last() != Some(&l.name)) {
                continue;
            }
            if m.is_empty() {
                if glob { r.0 = true } else { r.1.insert(l.name.clone()); }
                continue;
            }
            let (all, names) = self.from_root(ci, &m, seen)?;
            if glob {
                r.0 |= all;
                r.1.extend(names);
            } else if all || names.contains(&l.name) {
                r.1.insert(l.name.clone());
            }
        }
        Ok(r)
    }

    fn uses_crate(&mut self, ci: usize, k: usize) {
        if ci != k {
            self.crates[ci].deps.insert(k);
        }
    }

    fn finish(mut self) -> Can<Plan> {
        self.users()?;
        // A module with something new in it is itself new to who imports it.
        for c in &mut self.crates {
            let with: Vec<String> = c.items.iter().map(|i| i.module.clone()).collect();
            for m in with {
                let mut m = m.as_str();
                while !m.is_empty() {
                    let (up, last) = m.rsplit_once("::").unwrap_or(("", m));
                    if c.defined.entry(up.to_string()).or_default().insert(last.to_string()) {
                        self.names.insert(last.to_string());
                    }
                    m = up;
                }
            }
        }
        let mut words: Vec<HashSet<String>> = Vec::new();
        let mut from_root: Vec<BTreeMap<String, (bool, BTreeSet<String>)>> = Vec::new();
        for ci in 0..self.crates.len() {
            let mut by_mod: BTreeMap<String, HashSet<String>> = BTreeMap::new();
            for i in &self.crates[ci].items {
                let w = by_mod.entry(i.module.clone()).or_default();
                diff::words(&i.piece.code, w);
                i.piece.macros.iter().for_each(|m| diff::words(m, w));
            }
            from_root.push(BTreeMap::new());
            for (m, w) in &by_mod {
                if !m.is_empty() {
                    let f = self.from_root(ci, m, &mut HashSet::new())?;
                    from_root[ci].insert(m.clone(), f);
                }
                let Some((file, inline)) = self.crates[ci].mods.get(m).cloned() else { continue };
                let mut names: BTreeSet<String> = w.intersection(&self.names).cloned().collect();
                // `module::name`, where the module only passes the name on.
                for k in 0..self.crates.len() {
                    if names.is_empty() || (k != ci && self.crates[ci].rec.extern_name(&self.s.crates[k].id).is_none()) {
                        continue;
                    }
                    let near = |x: &str| k == ci && (m == x || m.strip_prefix(x).is_some_and(|r| r.starts_with("::")));
                    let named = |x: &str| x.is_empty() || near(x) || w.contains(x.rsplit("::").next().unwrap());
                    let mods: Vec<String> = self.crates[k].mods.keys().filter(|x| named(x)).cloned().collect();
                    for x in mods {
                        for n in &names {
                            if self.import(k, &x, n)? {
                                self.uses_crate(ci, k);
                            }
                        }
                    }
                }
                let (_, src) = self.source(&file)?;
                names.extend(src.uses().into_iter().filter(|(p, l)| *p == inline && w.contains(&l.name)).map(|x| x.1.name));
                for n in names {
                    if !self.import(ci, m, &n)? && diff::PRELUDE_MACROS.contains(&&*n) {
                        // The patch gets this name from a glob import, which
                        // is ambiguous with what Rust itself defines.
                        let (_, src) = self.source(&file)?;
                        let Some(l) = src.uses().into_iter().find(|(p, l)| *p == inline && l.name == n).map(|x| x.1) else { continue };
                        let root = if self.crates[ci].edition_2015() { patch::HOST.to_string() } else { format!("::{}", patch::HOST) };
                        let path = [root, m.clone(), n.clone()].into_iter().filter(|x| !x.is_empty()).collect();
                        let code = Leaf { before: l.before, path, name: n }.code();
                        self.crates[ci].imports.entry(m.clone()).or_default().insert((l.path, l.name), code);
                    }
                }
            }
            words.push(by_mod.into_values().flatten().collect());
        }
        // Which patches need which others?
        for ci in 0..self.crates.len() {
            if !self.crates[ci].is_active() {
                continue;
            }
            for k in 0..self.crates.len() {
                if k == ci || self.crates[ci].rec.extern_name(&self.s.crates[k].id).is_none() {
                    continue;
                }
                let (c, d) = (&self.crates[ci], &self.crates[k]);
                let mut new = d.defined.values().flatten().chain(d.methods.iter().map(|m| &m.2));
                if d.is_active() && (d.impls || (c.new_uses && new.next().is_some()) || new.any(|n| words[ci].contains(n))) {
                    self.uses_crate(ci, k);
                }
            }
        }
        // New methods live in traits, which must be in scope everywhere.
        let mut jobs = Vec::new();
        let methods: Vec<Vec<(String, usize)>> =
            self.crates.iter().map(|c| c.methods.iter().map(|m| (m.0.clone(), m.1)).collect()).collect();
        let hidden = self.crates.iter().enumerate().map(|(i, c)| (i, c.hidden.clone())).filter(|x| !x.1.is_empty()).collect();
        for (ci, c) in self.crates.into_iter().enumerate() {
            if !c.is_active() {
                continue;
            }
            let mut traits = Vec::new();
            let mut from = |root: &str, k: usize| {
                traits.extend(methods[k].iter().map(|(m, n)| format!("use {root}::{} as _;", join(m, &format!("__HotM{n}")))));
            };
            from("crate", ci);
            for k in &c.deps {
                if let Some(n) = c.rec.extern_name(&self.s.crates[*k].id) {
                    from(&if patch::edition(&c.rec) == "2015" { n } else { format!("::{n}") }, *k);
                }
            }
            let mut imports: BTreeMap<String, BTreeSet<String>> =
                c.imports.into_iter().map(|(m, v)| (m, v.into_values().collect())).collect();
            for i in &c.items {
                imports.entry(i.module.clone()).or_default().extend(traits.iter().cloned());
            }
            jobs.push(Job { from_root: std::mem::take(&mut from_root[ci]), krate: ci, dir: c.dir, rec: c.rec, items: c.items, imports, deps: c.deps, tests: c.tests, lints: c.lints });
        }
        Ok(Plan { jobs, edits: self.edits, hidden, total: self.counted.len() })
    }
}
