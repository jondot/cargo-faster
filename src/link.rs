//! A small linker: lays the patch objects out at a fixed address and resolves
//! them against the symbols of an already linked, non-relocatable test binary.
use anyhow::{Context, Result, bail, ensure};
use object::elf::*;
use object::{Object, ObjectSection, ObjectSegment, ObjectSymbol, RelocationFlags, RelocationTarget, SectionFlags, SectionIndex, SymbolFlags, SymbolIndex, SymbolKind};
use std::collections::{HashMap, HashSet};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// A function that was recompiled.
#[derive(Clone, Debug)]
pub struct Edit {
    /// Symbol of the old version, as its own crate names it.
    pub old: String,
    /// Copied into other crates under names of the form `<base><crate>`.
    pub inline: bool,
    /// Exported name in the patch object.
    pub new: String,
}

pub struct Mapped(*const u8, usize);
impl Mapped {
    pub fn open(p: &Path) -> Result<Mapped> {
        use std::os::fd::AsRawFd;
        let f = std::fs::File::open(p).with_context(|| p.display().to_string())?;
        let len = f.metadata()?.len() as usize;
        ensure!(len > 0, "{} is empty", p.display());
        let m = unsafe {
            libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ, libc::MAP_PRIVATE, f.as_raw_fd(), 0)
        };
        ensure!(m != libc::MAP_FAILED, "mmap failed");
        Ok(Mapped(m as *const u8, len))
    }
}
impl std::ops::Deref for Mapped {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.0, self.1) }
    }
}
impl Drop for Mapped {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.0 as *mut _, self.1) };
    }
}

fn is_b62(b: u8) -> bool {
    b.is_ascii_alphanumeric()
}

/// Is `s` exactly one v0-mangled crate path, `C[s<base62>_]<len><name>`?
fn is_crate_path(s: &str) -> bool {
    let Some(mut r) = s.strip_prefix('C') else { return false };
    if let Some(x) = r.strip_prefix('s') {
        let Some(u) = x.find('_') else { return false };
        if !x.as_bytes()[..u].iter().all(|b| is_b62(*b)) {
            return false;
        }
        r = &x[u + 1..];
    }
    let digits = r.bytes().take_while(|b| b.is_ascii_digit()).count();
    let Ok(n) = r[..digits].parse::<usize>() else { return false };
    let name = &r[digits..];
    n > 0 && (name.len() == n || (name.len() == n + 1 && name.starts_with('_')))
}

/// Every way to read `sym` as `<base><instantiating crate>`. The crate is
/// written in full, or as a back-reference if the path already mentioned it.
fn bases(sym: &str) -> impl Iterator<Item = &str> {
    let from = if sym.starts_with("_R") { sym.len().saturating_sub(200) } else { sym.len() };
    let from = (from..=sym.len()).find(|i| sym.is_char_boundary(*i)).unwrap();
    sym[from..].char_indices().filter_map(move |(i, c)| {
        let tail = &sym[from + i..];
        let backref = c == 'B'
            && tail.ends_with('_')
            && tail[1..tail.len() - 1].bytes().all(is_b62);
        (backref || (c == 'C' && is_crate_path(tail))).then_some(&sym[..from + i])
    })
}

/// Maps symbol names onto the edited function they are a copy of.
struct Edited<'a> {
    exact: HashMap<&'a str, usize>,
    base: HashMap<&'a str, usize>,
    harness: Option<usize>,
}
/// How the name of the function ends that a test program's `main` calls.
const HARNESS: &str = "_4test18test_main_env_args";

impl<'a> Edited<'a> {
    fn new(edits: &'a [Edit]) -> Self {
        let mut e = Edited { exact: HashMap::new(), base: HashMap::new(), harness: None };
        for (i, x) in edits.iter().enumerate() {
            if x.old == HARNESS {
                e.harness = Some(i);
                continue;
            }
            e.exact.insert(&x.old, i);
            if x.inline {
                e.base.extend(bases(&x.old).map(|b| (b, i)));
            }
        }
        e
    }
    fn find(&self, name: &str) -> Option<usize> {
        if let Some(i) = self.exact.get(name) {
            return Some(*i);
        }
        if self.harness.is_some() && name.ends_with(HARNESS) {
            return self.harness;
        }
        if self.base.is_empty() {
            return None;
        }
        // A patch crate's own copy carries no crate suffix at all.
        self.base.get(name).copied().or_else(|| bases(name).find_map(|b| self.base.get(b).copied()))
    }
}

#[derive(Clone, Copy, Debug)]
enum Sym {
    Addr(u64),
    /// Offset from the thread pointer.
    Tls(i64),
    /// Lives in a shared library; index into the import list.
    Import(usize),
}

fn copy_of(copies: &HashMap<&str, Option<Sym>>, name: &str) -> Option<Sym> {
    copies.get(name).copied().flatten().or_else(|| bases(name).find_map(|b| copies.get(b).copied().flatten()))
}

struct Image {
    /// Sections in address order: code, read-only data, writable data.
    bytes: Vec<u8>,
}
impl Image {
    fn align(&mut self, a: u64) {
        let a = a.max(1) as usize;
        self.bytes.resize(self.bytes.len().next_multiple_of(a), 0);
    }
    fn put(&mut self, at: usize, b: &[u8]) {
        self.bytes[at..at + b.len()].copy_from_slice(b);
    }
}

#[derive(PartialEq, Clone, Copy)]
enum Part {
    Text,
    Ro,
    Rw,
}

pub struct Linked {
    pub image: Vec<u8>,
    /// Edits that this binary contains, by index.
    pub used: HashSet<usize>,
}

type Obj<'a> = object::File<'a>;

/// Which edited function a symbol of a patch object is an old copy of. Patches
/// contain such copies of whatever they compile again from the crate, and code
/// often refers to them by section: each function has its own.
fn old_copy(oi: usize, s: &object::Symbol, edited: &Edited, old_secs: &HashMap<(usize, SectionIndex), usize>) -> Result<Option<usize>> {
    if s.kind() != SymbolKind::Section {
        return Ok(edited.find(s.name()?));
    }
    Ok(s.section_index().and_then(|i| old_secs.get(&(oi, i)).copied()))
}

fn old_sections(objs: &[Obj], edited: &Edited) -> HashMap<(usize, SectionIndex), usize> {
    let mut m = HashMap::new();
    for (oi, o) in objs.iter().enumerate() {
        for s in o.symbols().filter(|s| s.kind() == SymbolKind::Text) {
            if let (Some(sec), Ok(n)) = (s.section_index(), s.name())
                && let Some(e) = edited.find(n)
            {
                m.insert((oi, sec), e);
            }
        }
    }
    m
}

/// Sections needed by the new versions of the functions in `used`. The rest
/// may refer to code that this test binary never had.
fn reachable(
    objs: &[Obj],
    edits: &[Edit],
    edited: &Edited,
    old_secs: &HashMap<(usize, SectionIndex), usize>,
    used: &HashSet<usize>,
) -> Result<HashSet<(usize, SectionIndex)>> {
    let mut home: HashMap<&str, (usize, SectionIndex)> = HashMap::new();
    // Section of a function -> what its unwind entry refers to.
    let mut unwind: HashMap<(usize, SectionIndex), Vec<SectionIndex>> = HashMap::new();
    for (oi, o) in objs.iter().enumerate() {
        for s in o.symbols().filter(|s| s.is_global() && !s.is_undefined()) {
            if let Some(sec) = s.section_index() {
                home.insert(s.name()?, (oi, sec));
            }
        }
        let Some(eh) = o.section_by_name(".eh_frame") else { continue };
        let data = eh.data()?;
        let mut targets: Vec<(u64, SectionIndex)> = Vec::new();
        for (off, r) in eh.relocations() {
            if let RelocationTarget::Symbol(i) = r.target()
                && let Some(sec) = o.symbol_by_index(i)?.section_index()
            {
                targets.push((off, sec));
            }
        }
        targets.sort_by_key(|x| x.0);
        let (mut at, mut t) = (0usize, 0);
        while let Some(len) = data.get(at..at + 4) {
            let end = at + 4 + u32::from_le_bytes(len.try_into()?) as usize;
            let first = t;
            while targets.get(t).is_some_and(|x| (x.0 as usize) < end) {
                t += 1;
            }
            // The first reference of an entry is its function.
            if data.get(at + 4..at + 8).is_some_and(|id| id != [0; 4])
                && let Some((f, rest)) = targets[first..t].split_first()
            {
                unwind.entry((oi, f.1)).or_default().extend(rest.iter().map(|x| x.1));
            }
            at = end;
        }
    }
    let mut todo: Vec<_> = used.iter().filter_map(|i| home.get(&*edits[*i].new).copied()).collect();
    let mut live = HashSet::new();
    while let Some(id) = todo.pop() {
        if !live.insert(id) {
            continue;
        }
        let (oi, si) = id;
        todo.extend(unwind.get(&id).into_iter().flatten().map(|s| (oi, *s)));
        for (_, r) in objs[oi].section_by_index(si)?.relocations() {
            let RelocationTarget::Symbol(i) = r.target() else { continue };
            let s = objs[oi].symbol_by_index(i)?;
            if let Some(e) = old_copy(oi, &s, edited, old_secs)? {
                todo.extend(home.get(&*edits[e].new));
            } else if let Some(sec) = s.section_index() {
                todo.push((oi, sec));
            } else if s.is_undefined() {
                // Defined by the patch of another crate?
                todo.extend(home.get(s.name()?));
            }
        }
    }
    Ok(live)
}

/// Returns `None` if the binary contains none of the edited functions.
/// `harness` names the function that takes the place of the test harness.
pub fn link(exe_path: &Path, objects: &[Vec<u8>], edits: &[Edit], harness: Option<String>) -> Result<Option<Linked>> {
    let with_harness = harness.is_some();
    let all: Vec<Edit>;
    let edits = match harness {
        None => edits,
        Some(new) => {
            all = edits.iter().cloned().chain([Edit { old: HARNESS.into(), inline: false, new }]).collect();
            &all
        }
    };
    let data = Mapped::open(exe_path)?;
    let exe = object::File::parse(&*data).context("reading the test binary")?;
    ensure!(exe.kind() == object::ObjectKind::Executable, "the test binary is relocatable (PIE)");
    let meta = std::fs::metadata(exe_path)?;
    let edited = Edited::new(edits);

    let objs = objects
        .iter()
        .map(|o| object::File::parse(&**o).context("reading a patch object"))
        .collect::<Result<Vec<_>>>()?;

    // Names the patch needs from the binary.
    let mut want: HashMap<&str, Option<Sym>> = HashMap::new();
    let mut want_base: HashMap<&str, Option<Sym>> = HashMap::new();
    for o in &objs {
        for s in o.symbols().filter(|s| s.is_undefined()) {
            let n = s.name()?;
            if !n.is_empty() && edited.find(n).is_none() {
                want.insert(n, None);
                // Another crate's copy of the same function will do.
                want_base.extend(bases(n).chain(n.starts_with("_R").then_some(n)).map(|b| (b, None)));
            }
        }
    }

    // Walk the binary's symbol table once.
    let tls = exe.raw_tls()?;
    let mut old: Vec<(u64, u64, usize)> = Vec::new(); // address, size, edit
    let mut by_addr: HashMap<u64, bool> = HashMap::new(); // old address -> also something unedited
    let mut n_syms = 0;
    for s in exe.symbols() {
        n_syms += 1;
        if s.is_undefined() || matches!(s.kind(), SymbolKind::File | SymbolKind::Section) {
            continue;
        }
        let Ok(n) = s.name() else { continue };
        if s.kind() == SymbolKind::Text
            && let Some(i) = edited.find(n)
        {
            old.push((s.address(), s.size(), i));
            by_addr.insert(s.address(), false);
            continue;
        }
        let value = || -> Option<Sym> {
            if s.kind() == SymbolKind::Tls {
                let (addr, size, align) = tls?;
                (addr % align == 0).then_some(())?;
                Some(Sym::Tls(s.address() as i64 - size.next_multiple_of(align) as i64))
            } else {
                Some(Sym::Addr(s.address()))
            }
        };
        if let Some(slot) = want.get_mut(n) {
            if slot.is_none() || s.is_global() {
                *slot = value();
            }
        }
        if s.kind() == SymbolKind::Text && n.starts_with("_R") {
            for b in bases(n) {
                if let Some(slot) = want_base.get_mut(b) {
                    *slot = value();
                }
            }
        }
    }
    ensure!(n_syms > 0, "the test binary has no symbol table");
    ensure!(!with_harness || old.iter().any(|o| o.2 == edits.len() - 1), "tests changed, and the program has its own test harness");
    if old.is_empty() {
        return Ok(None);
    }
    let used: HashSet<usize> = old.iter().map(|o| o.2).collect();

    // A jump takes five bytes. Make sure it fits before the next function, and
    // that no unedited function was merged onto the same address.
    let mut addrs: Vec<(u64, usize)> = old.iter().map(|o| (o.0, o.2)).collect();
    addrs.sort();
    for s in exe.symbols().filter(|s| s.kind() == SymbolKind::Text && !s.is_undefined()) {
        let a = s.address();
        if let Some(other) = by_addr.get_mut(&a) {
            if edited.find(s.name().unwrap_or("")).is_none() {
                *other = true;
            }
        }
        let below = addrs.partition_point(|x| x.0 < a);
        if below > 0 && addrs[below - 1].0 + 5 > a {
            bail!("`{}` is too small to redirect", edits[addrs[below - 1].1].old);
        }
    }
    for (a, _, i) in &old {
        ensure!(!by_addr[a], "`{}` shares its code with another function", edits[*i].old);
    }

    // Functions and data that live in shared libraries.
    let mut dynamic: HashMap<&str, bool> = HashMap::new(); // name -> is a function
    for s in exe.dynamic_symbols().filter(|s| s.is_undefined()) {
        let SymbolFlags::Elf { st_info, .. } = s.flags() else { continue };
        dynamic.insert(s.name()?, matches!(st_info & 0xf, STT_FUNC | STT_GNU_IFUNC));
    }

    let old_secs = old_sections(&objs, &edited);
    let live = reachable(&objs, edits, &edited, &old_secs, &used)?;

    // Lay out sections: text, then read-only, then writable data.
    let end = exe.segments().map(|s| s.address() + s.size()).max().unwrap_or(0);
    let base = (end + (1 << 29)).max(0x6000_0000).next_multiple_of(0x1000);
    ensure!(base < 0x7000_0000, "the test binary is too large to patch");
    let mut img = Image { bytes: Vec::new() };
    let mut place: Vec<HashMap<SectionIndex, u64>> = vec![HashMap::new(); objs.len()];
    let mut eh = 0;
    let mut offs = [0u64; 3];
    let mut got: HashMap<(usize, usize, i64), u64> = HashMap::new();
    let mut plt: Vec<u64> = Vec::new();
    let mut slots: Vec<u64> = Vec::new();
    let imports: Vec<&str> = {
        let mut v: Vec<&str> = want
            .iter()
            .filter(|(n, s)| s.is_none() && copy_of(&want_base, n).is_none() && dynamic.contains_key(*n))
            .map(|(n, _)| *n)
            .collect();
        v.sort();
        v
    };
    let mut entries: Vec<(usize, SymbolIndex)> = Vec::new(); // GOT entries needed
    for (oi, o) in objs.iter().enumerate() {
        for sec in o.sections().filter(|s| live.contains(&(oi, s.index()))) {
            for (_, r) in sec.relocations() {
                if let RelocationFlags::Elf { r_type } = r.flags()
                    && matches!(r_type, R_X86_64_GOTPCREL | R_X86_64_GOTPCRELX | R_X86_64_REX_GOTPCRELX | R_X86_64_GOTTPOFF)
                    && let RelocationTarget::Symbol(s) = r.target()
                {
                    entries.push((oi, s));
                }
            }
        }
    }
    for (pi, part) in [Part::Text, Part::Ro, Part::Rw].into_iter().enumerate() {
        img.align(0x1000);
        offs[pi] = img.bytes.len() as u64;
        for (oi, o) in objs.iter().enumerate() {
            for sec in o.sections() {
                let SectionFlags::Elf { sh_flags } = sec.flags() else { continue };
                if sh_flags & u64::from(SHF_ALLOC) == 0 || !live.contains(&(oi, sec.index())) {
                    continue;
                }
                let name = sec.name()?;
                let known = [".text", ".rodata", ".data", ".bss", ".eh_frame", ".gcc_except_table", ".note.", ".ltext", ".lrodata"];
                ensure!(known.iter().any(|k| name.starts_with(k)), "new code needs a `{name}` section");
                if name == ".eh_frame" || name.starts_with(".note.") {
                    continue;
                }
                let kind = if sh_flags & u64::from(SHF_EXECINSTR) != 0 {
                    Part::Text
                } else if sh_flags & u64::from(SHF_WRITE) != 0 {
                    Part::Rw
                } else {
                    Part::Ro
                };
                if kind != part {
                    continue;
                }
                img.align(sec.align());
                place[oi].insert(sec.index(), base + img.bytes.len() as u64);
                let d = sec.data()?;
                let at = img.bytes.len();
                img.bytes.resize(at + sec.size() as usize, 0);
                img.put(at, d);
            }
        }
        match part {
            Part::Text => {
                img.align(16);
                for _ in &imports {
                    plt.push(base + img.bytes.len() as u64);
                    img.bytes.extend([0u8; 8]);
                }
            }
            Part::Ro => {
                // Unwind tables, joined without gaps and ended by a zero word.
                img.align(8);
                eh = base + img.bytes.len() as u64;
                for (oi, o) in objs.iter().enumerate() {
                    if let Some(sec) = o.section_by_name(".eh_frame") {
                        ensure!(sec.size() % 8 == 0, "oddly sized unwind table");
                        place[oi].insert(sec.index(), base + img.bytes.len() as u64);
                        img.bytes.extend(sec.data()?);
                    }
                }
                img.bytes.extend([0u8; 8]);
            }
            Part::Rw => {
                img.align(8);
                for _ in &imports {
                    slots.push(base + img.bytes.len() as u64);
                    img.bytes.extend([0u8; 8]);
                }
                for (oi, s) in &entries {
                    got.entry((*oi, s.0, 0)).or_insert_with(|| {
                        let a = base + img.bytes.len() as u64;
                        img.bytes.extend([0u8; 8]);
                        a
                    });
                }
            }
        }
    }
    // Trampolines: jmp *slot(%rip)
    for (p, s) in plt.iter().zip(&slots) {
        let rel = (*s as i64 - (*p as i64 + 6)) as i32;
        let at = (p - base) as usize;
        img.put(at, &[0xff, 0x25]);
        img.put(at + 2, &rel.to_le_bytes());
    }

    // New versions of the edited functions.
    let mut new_addr: HashMap<&str, u64> = HashMap::new();
    for (oi, o) in objs.iter().enumerate() {
        for s in o.symbols().filter(|s| s.is_global() && !s.is_undefined()) {
            if let Some(sec) = s.section_index()
                && let Some(p) = place[oi].get(&sec)
            {
                new_addr.insert(s.name()?, p + s.address());
            }
        }
    }
    let target = |i: usize| {
        new_addr.get(&*edits[i].new).copied().with_context(|| format!("`{}` was not compiled", edits[i].old))
    };

    let resolve = |oi: usize, idx: SymbolIndex| -> Result<Sym> {
        let s = objs[oi].symbol_by_index(idx)?;
        let n = s.name()?;
        if let Some(i) = old_copy(oi, &s, &edited, &old_secs)? {
            return Ok(Sym::Addr(target(i)?));
        }
        if !s.is_undefined() {
            let sec = s.section_index().with_context(|| format!("unsupported symbol `{n}`"))?;
            let p = place[oi].get(&sec).with_context(|| format!("`{n}` is in a skipped section"))?;
            return Ok(Sym::Addr(p + s.address()));
        }
        if let Some(a) = new_addr.get(n) {
            return Ok(Sym::Addr(*a));
        }
        if let Some(Some(a)) = want.get(n) {
            return Ok(*a);
        }
        if let Some(a) = copy_of(&want_base, n) {
            return Ok(a);
        }
        if let Ok(i) = imports.binary_search(&n) {
            return Ok(Sym::Import(i));
        }
        bail!("new code uses `{n}`, which is not in the test binary yet")
    };

    // Apply relocations.
    for (oi, o) in objs.iter().enumerate() {
        for sec in o.sections() {
            let Some(at) = place[oi].get(&sec.index()).copied() else { continue };
            let is_unwind = sec.name()? == ".eh_frame";
            for (off, r) in sec.relocations() {
                let RelocationFlags::Elf { r_type } = r.flags() else { bail!("unknown relocation") };
                let p = at + off;
                let a = r.addend();
                let RelocationTarget::Symbol(idx) = r.target() else { bail!("unknown relocation target") };
                if is_unwind
                    && let Some(sec) = objs[oi].symbol_by_index(idx)?.section_index()
                    && !place[oi].contains_key(&sec)
                {
                    // The entry of a dropped function.
                    // The unwinder skips entries that start at zero.
                    img.put((p - base) as usize, &[0; 4]);
                    continue;
                }
                let sym = resolve(oi, idx)?;
                let name = || objs[oi].symbol_by_index(idx).and_then(|s| s.name()).unwrap_or("?").to_string();
                let addr = |calls_only: bool| -> Result<i64> {
                    match sym {
                        Sym::Addr(v) => Ok(v as i64),
                        Sym::Import(i) if calls_only || dynamic[imports[i]] => Ok(plt[i] as i64),
                        _ => bail!("unsupported reference to `{}`", name()),
                    }
                };
                let w = (p - base) as usize;
                let put32 = |img: &mut Image, v: i64, signed: bool| -> Result<()> {
                    let fits = if signed { i32::try_from(v).is_ok() } else { u32::try_from(v).is_ok() };
                    ensure!(fits, "`{}` is out of range", name());
                    img.put(w, &(v as u32).to_le_bytes());
                    Ok(())
                };
                match r_type {
                    R_X86_64_NONE => {}
                    R_X86_64_64 => img.put(w, &(addr(false)? + a).to_le_bytes()),
                    R_X86_64_32 => put32(&mut img, addr(false)? + a, false)?,
                    R_X86_64_32S => put32(&mut img, addr(false)? + a, true)?,
                    R_X86_64_PC32 => put32(&mut img, addr(false)? + a - p as i64, true)?,
                    R_X86_64_PLT32 => put32(&mut img, addr(true)? + a - p as i64, true)?,
                    R_X86_64_PC64 => img.put(w, &(addr(false)? + a - p as i64).to_le_bytes()),
                    R_X86_64_TPOFF32 => {
                        let Sym::Tls(t) = sym else { bail!("`{}` is not thread-local", name()) };
                        put32(&mut img, t + a, true)?
                    }
                    R_X86_64_GOTPCREL | R_X86_64_GOTPCRELX | R_X86_64_REX_GOTPCRELX | R_X86_64_GOTTPOFF => {
                        let slot = match sym {
                            Sym::Import(i) if r_type != R_X86_64_GOTTPOFF => slots[i],
                            _ => {
                                let g = got[&(oi, idx.0, 0)];
                                let v = match sym {
                                    Sym::Addr(v) if r_type != R_X86_64_GOTTPOFF => v as i64,
                                    Sym::Tls(t) if r_type == R_X86_64_GOTTPOFF => t,
                                    _ => bail!("unsupported reference to `{}`", name()),
                                };
                                img.put((g - base) as usize, &v.to_le_bytes());
                                g
                            }
                        };
                        put32(&mut img, slot as i64 + a - p as i64, true)?
                    }
                    t => bail!("unsupported relocation type {t} for `{}`", name()),
                }
            }
        }
    }

    // Write the file read by loader.c.
    img.align(0x1000);
    let redirects = old.iter().map(|(a, _, i)| Ok([*a, target(*i)?])).collect::<Result<Vec<_>>>()?;
    let mut names = Vec::new();
    let header = 8 + 14 * 8;
    let red_off = header as u64;
    let imp_off = red_off + redirects.len() as u64 * 16;
    let names_off = imp_off + imports.len() as u64 * 16;
    let mut tail: Vec<u8> = redirects.iter().flatten().flat_map(|v| v.to_le_bytes()).collect();
    for (n, s) in imports.iter().zip(&slots) {
        tail.extend(s.to_le_bytes());
        tail.extend((names_off + names.len() as u64).to_le_bytes());
        names.extend(n.as_bytes());
        names.push(0);
    }
    tail.extend(names);
    let file_off = (header + tail.len()).next_multiple_of(16) as u64;
    let size = img.bytes.len() as u64;
    let mtime = meta.mtime() as u64 * 1_000_000_000 + meta.mtime_nsec() as u64;
    let mut out = b"HOTIMG1\0".to_vec();
    for v in [
        base, size, file_off, size, offs[1], offs[2], eh,
        redirects.len() as u64, red_off, imports.len() as u64, imp_off,
        meta.dev(), meta.ino(), mtime,
    ] {
        out.extend(v.to_le_bytes());
    }
    debug_assert_eq!(out.len(), header);
    out.extend(tail);
    out.resize(file_off as usize, 0);
    out.extend(&img.bytes);
    Ok(Some(Linked { image: out, used }))
}

trait RawTls {
    fn raw_tls(&self) -> Result<Option<(u64, u64, u64)>>;
}
impl RawTls for object::File<'_> {
    /// Address, size and alignment of the thread-local segment.
    fn raw_tls(&self) -> Result<Option<(u64, u64, u64)>> {
        use object::read::elf::ProgramHeader;
        let object::File::Elf64(e) = self else { bail!("not a 64-bit ELF file") };
        let en = e.endian();
        Ok(e.elf_program_headers()
            .iter()
            .find(|p| p.p_type(en) == PT_TLS)
            .map(|p| (p.p_vaddr(en), p.p_memsz(en), p.p_align(en).max(1))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crate_suffixes() {
        let b = |s: &'static str| bases(s).collect::<Vec<_>>();
        assert_eq!(b("_RNvCs1_1a1fB2_"), ["_RNvCs1_1a1f"]);
        assert_eq!(b("_RNvCs1_1a1fCsjce_11ruff_linter"), ["_RNvCs1_1a1f"]);
        assert!(b("_RNvCs1_1a1f").is_empty());
        assert!(b("memcpy").is_empty());
    }

    #[test]
    fn inline_copies_match_but_similar_names_do_not() {
        let e = [Edit { old: "_RNvCs1_1a1fB2_".into(), inline: true, new: "x".into() }];
        let m = Edited::new(&e);
        assert_eq!(m.find("_RNvCs1_1a1fCsjce_1b"), Some(0));
        assert_eq!(m.find("_RNvCs1_1a1f"), Some(0));
        assert_eq!(m.find("_RNvCs1_1a1g"), None);
        assert_eq!(m.find("_RNvNvCs1_1a1f1g"), None);
    }
}
