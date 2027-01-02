//! The compiler driver behind `cargo faster`. It is the real rustc, linked as a
//! library, with two modes:
//!
//! * host mode (as `RUSTC_WORKSPACE_WRAPPER`): a normal build that also saves
//!   what a later patch needs: arguments, a function index, and metadata for
//!   test crates (which rustc does not normally write).
//! * patch mode (`FASTER_PATCH_META` set): compiles a tiny crate that acts as if
//!   it were inside the host crate, so host-private items are visible.
#![feature(rustc_private)]
extern crate rustc_abi;
extern crate rustc_attr_ir;
extern crate rustc_driver;
extern crate rustc_hir;
extern crate rustc_interface;
extern crate rustc_lint;
extern crate rustc_metadata;
extern crate rustc_middle;
extern crate rustc_session;
extern crate rustc_span;
extern crate rustc_trait_selection;

use rustc_driver::{Callbacks, Compilation};
use rustc_attr_ir::InlineAttr;
use rustc_hir::def::DefKind;
use rustc_hir::intravisit::{self, Visitor};
use rustc_interface::interface;
use rustc_middle::hir::nested_filter;
use rustc_middle::middle::codegen_fn_attrs::{CodegenFnAttrs, PatchableFunctionEntry};
use rustc_middle::middle::resolve::ModChild;
use rustc_middle::ty::{self, TyCtxt, Visibility};
use rustc_middle::util::Providers;
use rustc_session::Session;
use rustc_lint::{Level, Lint};
use rustc_hir::def_id::DefIdMap;
use rustc_span::Symbol;
use rustc_span::source_map::{FileLoader, RealFileLoader};
use rustc_span::def_id::{CrateNum, DefId, DefIndex, LocalDefId, LocalModId, ModId};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::{Arc, Mutex, OnceLock};
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

#[path = "../envdiff.rs"]
mod envdiff;
#[path = "../lints.rs"]
mod lints;

fn opt<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter().enumerate().find_map(|(i, a)| {
        if a == name {
            args.get(i + 1).map(|s| s.as_str())
        } else {
            a.strip_prefix(name)?.strip_prefix('=')
        }
    })
}

fn codegen_opt<'a>(args: &'a [String], key: &str) -> Option<&'a str> {
    let mut found = None;
    for (i, a) in args.iter().enumerate() {
        let v = if a == "-C" { args.get(i + 1).map(|s| s.as_str()) } else { a.strip_prefix("-C") };
        if let Some(v) = v.and_then(|v| v.strip_prefix(key)).and_then(|v| v.strip_prefix('=')) {
            found = Some(v);
        }
    }
    found
}

fn main() -> ExitCode {
    // argv: faster-rustc /path/to/rustc args...
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if std::env::var_os("FASTER_PATCH_META").is_some() {
        if std::env::var_os("RUSTC_LOG").is_some() {
            use rustc_session::{EarlyDiagCtxt, output::ErrorOutputType};
            rustc_driver::init_rustc_env_logger(&EarlyDiagCtxt::new(ErrorOutputType::default()));
        }
        return rustc_driver::catch_with_exit_code(|| {
            rustc_driver::compiler_entrypoint(&args, &mut Patch);
        });
    }
    let name = opt(&args, "--crate-name").unwrap_or("___").to_string();
    let is_test = args.iter().any(|a| a == "--test");
    let kind = opt(&args, "--crate-type").unwrap_or("bin").to_string();
    let store = std::env::var_os("FASTER_STORE").map(PathBuf::from);
    let emits = |what: &str| opt(&args, "--emit").is_some_and(|e| e.split(',').any(|x| x == what));
    // `cargo check` makes no code.
    let check = !emits("link") && emits("metadata");
    // Programs and tests: no other crate can depend on them.
    let is_exe = is_test || kind == "bin";
    let (Some(store), true) = (
        store,
        name != "___" && !name.starts_with("build_script_") && (check || emits("link")) && (is_exe || kind == "lib" || kind == "rlib"),
    ) else {
        return passthrough(&args);
    };
    let out_dir = opt(&args, "--out-dir").unwrap_or(".").to_string();

    let extra = codegen_opt(&args, "extra-filename").unwrap_or("").to_string();
    let dir = store.join(format!("{name}{extra}"));
    // Other sets of options may have kept hard links to the last build of this
    // crate. Nothing may be written into those files.
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("creating store dir");
    for old in [format!("{name}{extra}"), format!("lib{name}{extra}.rlib"), format!("lib{name}{extra}.rmeta")] {
        let _ = std::fs::remove_file(Path::new(&out_dir).join(old));
    }
    let metrics = dir.join("metrics");
    std::fs::create_dir_all(&metrics).expect("creating metrics dir");

    let original = args.clone();
    if !check {
        prepare(&mut args, is_exe);
    }
    let crate_name = name.clone();
    let read = Arc::new(Mutex::new(Read::default()));
    let mut cb = Host { dir: dir.clone(), name, is_exe, check, read: read.clone() };
    let run = || rustc_driver::catch_with_exit_code(|| rustc_driver::compiler_entrypoint(&args, &mut cb));
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run));
    let _ = std::fs::remove_dir_all(&metrics);
    let Ok(code) = result else {
        // The compiler crashed. If that was our doing, the project must still build.
        eprintln!("faster: `{crate_name}` cannot be prepared for patches, so it is built the normal way; please report the error above");
        return passthrough(&original);
    };
    if code == ExitCode::SUCCESS {
        let read = read.lock().unwrap();
        let sources = read.code.difference(&read.data).map(|p| format!("{}\n", p.display()));
        std::fs::write(dir.join("sources"), sources.collect::<String>()).expect("writing sources");
        let info = serde_json::json!({
            "args": original,
            "cwd": std::env::current_dir().unwrap(),
            "env": envdiff::changed(),
            "test": is_test,
            "exe": is_exe,
            "out_dir": out_dir,
            "extra_args": args[original.len()..],
        });
        std::fs::write(dir.join("args.json"), info.to_string()).expect("writing args.json");
    }
    code
}

/// Adds what makes the code of a build patchable.
fn prepare(args: &mut Vec<String>, is_exe: bool) {
    let original = args.clone();
    // Later flags win. Unoptimized code keeps every function a real, separately
    // addressable function; "dead" ones are kept so that patches can call them.
    args.extend(
        // Every function must have room for a five byte jump.
        ["-Clink-dead-code=yes", "-Zalways-encode-mir", "-Cstrip=none", "-Zmin-function-alignment=8"]
            .map(String::from),
    );
    // Light optimization, only where the project asks for some. No caller may
    // come to depend on the body of a function that can be patched, so the
    // pass list has no interprocedural pass except inlining, which `host_queries`
    // forbids for those functions.
    let level = codegen_opt(&original, "opt-level").unwrap_or("0");
    if level == "0" || std::env::var_os("FASTER_NO_OPT").is_some() {
        args.push("-Copt-level=0".into());
    } else {
        args.extend(
            [
                "-Copt-level=1",
                "-Cno-prepopulate-passes",
                PASSES,
                "-Clto=off",
                "-Zmir-opt-level=1",
                "-Zinline-mir=no",
                "-Zcross-crate-inline-threshold=never",
                "-Zshare-generics=yes",
            ]
            .map(String::from),
        );
    }
    // Dropping the optimization level would silently turn these checks on.
    let optimized = codegen_opt(&original, "opt-level").is_some_and(|l| l != "0");
    for check in ["debug-assertions", "overflow-checks"] {
        if optimized && codegen_opt(&original, check).is_none() {
            let inherited = codegen_opt(&original, "debug-assertions").unwrap_or("off");
            args.push(format!("-C{check}={inherited}"));
        }
    }
    if codegen_opt(&original, "lto").is_some() {
        args.push("-Clto=off".into());
    }
    if is_exe {
        args.push("-Crelocation-model=static".into());
    }
}

fn passthrough(args: &[String]) -> ExitCode {
    use std::os::unix::process::CommandExt;
    let e = Command::new(&args[0]).args(&args[1..]).exec();
    eprintln!("faster-rustc: cannot run {}: {e}", args[0]);
    ExitCode::FAILURE
}

// ---------------------------------------------------------------- host mode

/// The files that the compiler read.
#[derive(Default)]
struct Read {
    code: BTreeSet<PathBuf>,
    /// With `include_str!` and `include_bytes!`.
    data: BTreeSet<PathBuf>,
}

struct Files(Arc<Mutex<Read>>);

impl FileLoader for Files {
    fn file_exists(&self, path: &Path) -> bool {
        RealFileLoader.file_exists(path)
    }
    fn read_file(&self, path: &Path) -> std::io::Result<String> {
        self.0.lock().unwrap().code.insert(path.into());
        RealFileLoader.read_file(path)
    }
    fn read_binary_file(&self, path: &Path) -> std::io::Result<Arc<[u8]>> {
        self.0.lock().unwrap().data.insert(path.into());
        RealFileLoader.read_binary_file(path)
    }
    fn current_directory(&self) -> std::io::Result<PathBuf> {
        RealFileLoader.current_directory()
    }
}

const PASSES: &str = "-Cpasses=function(sroa,early-cse,simplifycfg),\
    cgscc(inline,function(sroa,early-cse<memssa>,simplifycfg,instcombine<no-verify-fixpoint>,simplifycfg))";

/// May this function's body be replaced later?
fn patchable(tcx: TyCtxt<'_>, d: LocalDefId) -> bool {
    matches!(tcx.def_kind(d), DefKind::Fn | DefKind::AssocFn)
        && !tcx.is_const_fn(d.to_def_id())
        && !tcx.generics_of(d).requires_monomorphization(tcx)
}

/// The body of a patchable `async fn`: the poll function of its future.
fn patchable_future(tcx: TyCtxt<'_>, d: LocalDefId) -> bool {
    use rustc_hir::{CoroutineDesugaring::Async, CoroutineKind::Desugared, CoroutineSource::Fn};
    tcx.def_kind(d) == DefKind::Closure
        && matches!(tcx.coroutine_kind(d), Some(Desugared(Async, Fn)))
        && patchable(tcx, tcx.local_parent(d))
}

/// Keeps callers from relying on anything but the signature of a patchable function.
fn host_queries(_: &Session, p: &mut Providers) {
    let _ = CODEGEN_ATTRS.set(p.queries.codegen_fn_attrs);
    p.queries.codegen_fn_attrs = |tcx, d| {
        let mut a = CODEGEN_ATTRS.get().unwrap()(tcx, d);
        if !a.inline.always() && (patchable(tcx, d) || patchable_future(tcx, d)) {
            a.inline = InlineAttr::Never;
        }
        a
    };
    // Dropping a future runs a part of its body, so that must stay a function.
    // The attributes are shared by the drop code of all types.
    let _ = EXTERN_CODEGEN_ATTRS.set(p.extern_queries.codegen_fn_attrs);
    p.extern_queries.codegen_fn_attrs = |tcx, d| {
        let mut a = EXTERN_CODEGEN_ATTRS.get().unwrap()(tcx, d);
        if tcx.lang_items().drop_glue_fn() == Some(d) {
            a.inline = InlineAttr::Never;
            // Leave room for a jump even where there is nothing to drop.
            a.patchable_function_entry = Some(PatchableFunctionEntry::from_prefix_and_entry(0, 5));
        }
        a
    };
    // Otherwise calls to a body that cannot panic *yet* get no cleanup code,
    // and destructors would be skipped once an edit makes it panic.
    p.queries.body_is_nounwind = |_, _| false;
    p.queries.deduced_param_attrs = |_, _| &[];
}

struct Host {
    dir: PathBuf,
    name: String,
    is_exe: bool,
    check: bool,
    read: Arc<Mutex<Read>>,
}

impl Callbacks for Host {
    fn config(&mut self, config: &mut interface::Config) {
        // Short names in messages, as rustc itself prints them.
        config.opts.trimmed_def_paths = true;
        config.file_loader = Some(Box::new(Files(self.read.clone())));
        // The metadata written for a program contains hashes that the compiler only
        // makes when it needs them itself: in incremental builds, which a project,
        // the user or cargo on a CI machine can turn off, or for these metrics.
        if self.is_exe && config.opts.incremental.is_none() && config.opts.unstable_opts.metrics_dir.is_none() {
            config.opts.unstable_opts.metrics_dir = Some(self.dir.join("metrics"));
        }
        if !self.check {
            config.override_queries = Some(host_queries);
        }
    }

    fn after_analysis<'tcx>(&mut self, _c: &interface::Compiler, tcx: TyCtxt<'tcx>) -> Compilation {
        if tcx.dcx().has_errors().is_some() {
            return Compilation::Continue;
        }
        tcx.dep_graph.with_ignore(|| {
            if self.is_exe {
                let p = self.dir.join(format!("lib{}.rmeta", self.name));
                rustc_metadata::encode_metadata(tcx, &p, None);
            }
            std::fs::write(self.dir.join("fns.tsv"), index(tcx, self.check)).expect("writing fns.tsv");
            std::fs::write(self.dir.join("mods.tsv"), modules(tcx, self.check)).expect("writing mods.tsv");
            std::fs::write(self.dir.join("uses.tsv"), uses(tcx, self.dir.parent().unwrap())).expect("writing uses.tsv");
            if self.check {
                std::fs::write(self.dir.join("denied"), denied(tcx)).expect("writing denied");
            }
        });
        Compilation::Continue
    }
}

fn module_path(tcx: TyCtxt<'_>, m: LocalModId) -> String {
    let mut names = Vec::new();
    let mut d: DefId = m.to_def_id();
    while !d.is_crate_root() {
        names.push(match tcx.opt_item_name(d) {
            Some(n) if tcx.def_kind(d) == DefKind::Mod => rustc_span::Ident::with_dummy_span(n).to_string(),
            // A module inside of a function, which no path leads to.
            _ => "{}".to_string(),
        });
        d = tcx.parent(d);
    }
    names.reverse();
    names.join("::")
}

/// What a patch must know about the future of an `async fn`, as JSON.
fn future_info<'tcx>(tcx: TyCtxt<'tcx>, f: LocalDefId, body: LocalDefId) -> Option<String> {
    use rustc_middle::ty::layout::LayoutCx;
    use rustc_trait_selection::infer::{InferCtxtExt, TyCtxtInferExt};
    let env = ty::TypingEnv::fully_monomorphized();
    let ty = tcx.erase_and_anonymize_regions(tcx.type_of(body).instantiate_identity().skip_norm_wip());
    let ty::Coroutine(id, args) = ty.kind() else { return None };
    // The arguments, all of them and in order, are what the future starts with.
    let sig = tcx.fn_sig(f).instantiate_identity().skip_norm_wip();
    let plain = |t: ty::Ty<'tcx>| {
        tcx.try_normalize_erasing_regions(env, ty::Unnormalized::new_wip(tcx.erase_and_anonymize_regions(t))).ok()
    };
    let inputs = tcx.instantiate_bound_regions_with_erased(sig).inputs();
    let upvars = args.as_coroutine().upvar_tys();
    if inputs.len() != upvars.len() || !inputs.iter().zip(upvars).all(|(a, b)| plain(*a).is_some() && plain(*a) == plain(b)) {
        return None;
    }
    let layout = tcx.layout_of(env.as_query_input(ty)).ok()?;
    let rustc_abi::Variants::Multiple { tag, tag_field, .. } = &layout.variants else { return None };
    let cx = LayoutCx::new(tcx, env);
    let offsets: Vec<u64> = (0..upvars.len()).map(|i| layout.fields.offset(i).bytes()).collect();
    let (infcx, param_env) = tcx.infer_ctxt().build_with_typing_env(env);
    let send = tcx
        .get_diagnostic_item(rustc_span::sym::Send)
        .is_some_and(|t| infcx.type_implements_trait(t, [ty], param_env).must_apply_modulo_regions());
    let info = serde_json::json!({
        "poll": tcx.symbol_name(ty::Instance::new_raw(id, args)).name,
        "drop": tcx.symbol_name(ty::Instance::resolve_drop_glue(tcx, ty)).name,
        "tag": (layout.fields.offset(tag_field.as_usize()).bytes(), tag.size(&cx).bytes()),
        "args": offsets,
        "send": send,
    });
    Some(info.to_string())
}

/// The lints whose level differs between two places, as attributes.
fn lint_changes(tcx: TyCtxt<'_>, at: LocalDefId, around: Option<LocalDefId>) -> String {
    static LINTS: OnceLock<Vec<&'static Lint>> = OnceLock::new();
    let all = LINTS.get_or_init(|| {
        let store = rustc_lint::unerased_lint_store(tcx.sess);
        store.get_lints().iter().copied().filter(|l| lints::CHECKED.contains(&&*l.name_lower())).collect()
    });
    let level = |l, d| tcx.lint_level_spec_at_node(l, tcx.local_def_id_to_hir_id(d)).level();
    let mut out = String::new();
    for l in all {
        let new = level(l, at);
        if new == around.map_or(l.default_level(tcx.sess.edition()), |d| level(l, d)) {
            continue;
        }
        let name = match new {
            Level::Allow | Level::Expect => "allow",
            Level::Warn | Level::ForceWarn => "warn",
            Level::Deny | Level::Forbid => "deny",
        };
        write!(out, "#[{name}({})] ", l.name_lower()).unwrap();
    }
    out
}

/// Lints that the crate made errors, and that say nothing in a patch.
fn denied(tcx: TyCtxt<'_>) -> String {
    let root = rustc_hir::CRATE_HIR_ID;
    rustc_lint::unerased_lint_store(tcx.sess)
        .get_lints()
        .iter()
        .filter(|l| l.default_level(tcx.sess.edition()) < Level::Deny && !lints::CHECKED.contains(&&*l.name_lower()))
        .filter(|l| tcx.lint_level_spec_at_node(l, root).level() >= Level::Deny)
        .map(|l| l.name_lower() + "\n")
        .collect()
}

/// One line per hand-written function: file, line, column, module, flags,
/// symbol, for an `async fn` its future, the number of the definition, and
/// (when checking) the lint levels that differ from those of its module.
/// Constants and statics have the flag `s`.
fn index(tcx: TyCtxt<'_>, check: bool) -> String {
    let mut out = String::new();
    let sm = tcx.sess.source_map();
    let futures: HashMap<LocalDefId, LocalDefId> =
        tcx.iter_local_def_id().filter(|d| patchable_future(tcx, *d)).map(|d| (tcx.local_parent(d), d)).collect();
    for d in tcx.iter_local_def_id() {
        let is_fn = matches!(tcx.def_kind(d), DefKind::Fn | DefKind::AssocFn);
        if !is_fn && !matches!(tcx.def_kind(d), DefKind::Const | DefKind::Static { .. }) {
            continue;
        }
        let Some(span) = tcx.def_ident_span(d) else { continue };
        if span.from_expansion() {
            // Attribute macros such as `#[test_case]` keep the original span on
            // the function they re-emit; other generated code is not patchable.
            continue;
        }
        // Functions that a macro generates for a test may borrow its position.
        let name = tcx.item_name(d);
        if !sm.span_to_snippet(span).is_ok_and(|t| t.trim_start_matches("r#") == name.as_str()) {
            continue;
        }
        let pos = sm.lookup_char_pos(span.lo());
        let file = pos.file.name.prefer_local_unconditionally().to_string();
        let m = module_path(tcx, tcx.parent_module_from_def_id(d));
        let number = d.local_def_index.as_u32();
        if !is_fn {
            writeln!(out, "{file}\t{}\t{}\t{m}\ts\t\t\t{number}\t", pos.line, pos.col.0).unwrap();
            continue;
        }
        let generic = tcx.generics_of(d).requires_monomorphization(tcx);
        let sym = if generic {
            String::new()
        } else {
            tcx.symbol_name(ty::Instance::mono(tcx, d.to_def_id())).name.to_string()
        };
        let mut flags = String::new();
        if generic {
            flags.push('g');
        }
        if tcx.is_const_fn(d.to_def_id()) {
            flags.push('c');
        }
        if tcx.codegen_fn_attrs(d).inline.always() {
            flags.push('i');
        }
        // Copied into every crate that uses it, under a crate-specific name.
        if !check && tcx.cross_crate_inlinable(d.to_def_id()) {
            flags.push('n');
        }
        // Written inside the body of another function.
        if !matches!(tcx.def_kind(tcx.local_parent(d)), DefKind::Mod | DefKind::Impl { .. } | DefKind::Trait) {
            flags.push('b');
        }
        let future = futures.get(&d).and_then(|b| future_info(tcx, d, *b)).unwrap_or_default();
        let lints = if check { lint_changes(tcx, d, Some(tcx.parent_module_from_def_id(d).to_local_def_id())) } else { String::new() };
        writeln!(out, "{file}\t{}\t{}\t{m}\t{flags}\t{sym}\t{future}\t{number}\t{lints}", pos.line, pos.col.0).unwrap();
    }
    out
}

/// Every module: file, path and (when checking) lint levels that differ from
/// those around it. The first letter says whether the file is its own.
fn modules(tcx: TyCtxt<'_>, check: bool) -> String {
    let sm = tcx.sess.source_map();
    let file = |m: LocalModId| {
        let span = tcx.hir_get_module(m).0.spans.inner_span;
        sm.lookup_char_pos(span.lo()).file.name.prefer_local_unconditionally().to_string()
    };
    let mut out = String::new();
    for d in tcx.iter_local_def_id().filter(|d| tcx.def_kind(*d) == DefKind::Mod) {
        let m = LocalModId::new_unchecked(d);
        let own = file(m);
        // The module around this one, which may also be inside of a function.
        let mut up = d;
        while !up.to_def_id().is_crate_root() {
            up = tcx.local_parent(up);
            if tcx.def_kind(up) == DefKind::Mod {
                break;
            }
        }
        let inline = up != d && file(LocalModId::new_unchecked(up)) == own;
        let lints = if check { lint_changes(tcx, d, (up != d).then_some(up)) } else { String::new() };
        writeln!(out, "{}\t{own}\t{}\t{lints}", if inline { "i" } else { "f" }, module_path(tcx, m)).unwrap();
    }
    out
}

/// Which functions, constants and statics of the workspace each body refers
/// to. One line per user: its number, or `!` for anything that is not a body.
/// Definitions of other crates are written `<store directory>:<number>`.
struct Uses<'tcx, 'a> {
    tcx: TyCtxt<'tcx>,
    store: &'a Path,
    crates: HashMap<CrateNum, Option<String>>,
    body: Option<(LocalDefId, &'tcx ty::TypeckResults<'tcx>)>,
    found: BTreeMap<Option<u32>, HashSet<DefId>>,
}

impl<'tcx> Uses<'tcx, '_> {
    fn add(&mut self, d: DefId) {
        if !matches!(self.tcx.def_kind(d), DefKind::Fn | DefKind::AssocFn | DefKind::Const | DefKind::Static { .. }) {
            return;
        }
        let (store, tcx) = (self.store, self.tcx);
        if !d.is_local()
            && self
                .crates
                .entry(d.krate)
                .or_insert_with(|| crate_id(tcx, d.krate).filter(|id| store.join(id).is_dir()))
                .is_none()
        {
            return;
        }
        // Items inside of a function are a part of it.
        let owner = self.body.map(|(b, _)| {
            let (mut top, mut at) = (b, b);
            while !at.to_def_id().is_crate_root() {
                if matches!(tcx.def_kind(at), DefKind::Fn | DefKind::AssocFn) {
                    top = at;
                }
                at = tcx.local_parent(at);
            }
            top.local_def_index.as_u32()
        });
        self.found.entry(owner).or_default().insert(d);
    }
    fn outside(&mut self, f: impl FnOnce(&mut Self)) {
        let old = self.body.take();
        f(self);
        self.body = old;
    }
}

impl<'tcx> Visitor<'tcx> for Uses<'tcx, '_> {
    type NestedFilter = nested_filter::All;
    fn maybe_tcx(&mut self) -> TyCtxt<'tcx> {
        self.tcx
    }
    fn visit_nested_body(&mut self, id: rustc_hir::BodyId) {
        // A constant in a signature, unlike one in a body, is not a part of
        // what can be replaced.
        let d = self.tcx.hir_body_owner_def_id(id);
        let old = self.body;
        let inside = old.is_some();
        let owner = if inside { old.unwrap().0 } else { d };
        if !inside && self.tcx.def_kind(d) == DefKind::AnonConst {
            intravisit::walk_body(self, self.tcx.hir_body(id));
        } else {
            self.body = Some((owner, self.tcx.typeck_body(id)));
            intravisit::walk_body(self, self.tcx.hir_body(id));
        }
        self.body = old;
    }
    fn visit_item(&mut self, i: &'tcx rustc_hir::Item<'tcx>) {
        if !matches!(i.kind, rustc_hir::ItemKind::Use(..)) {
            self.outside(|v| intravisit::walk_item(v, i));
        }
    }
    fn visit_impl_item(&mut self, i: &'tcx rustc_hir::ImplItem<'tcx>) {
        self.outside(|v| intravisit::walk_impl_item(v, i));
    }
    fn visit_trait_item(&mut self, i: &'tcx rustc_hir::TraitItem<'tcx>) {
        self.outside(|v| intravisit::walk_trait_item(v, i));
    }
    fn visit_expr(&mut self, e: &'tcx rustc_hir::Expr<'tcx>) {
        if let Some(d) = self.body.and_then(|b| b.1.type_dependent_def_id(e.hir_id)) {
            self.add(d);
        }
        intravisit::walk_expr(self, e);
    }
    fn visit_path(&mut self, p: &rustc_hir::Path<'tcx>, _: rustc_hir::HirId) {
        if let rustc_hir::def::Res::Def(_, d) = p.res {
            self.add(d);
        }
        intravisit::walk_path(self, p);
    }
}

/// The name of a crate's directory in the store.
fn crate_id(tcx: TyCtxt<'_>, k: CrateNum) -> Option<String> {
    let p = tcx.used_crate_source(k).paths().next()?;
    Some(p.file_stem()?.to_str()?.strip_prefix("lib")?.to_string())
}

fn uses(tcx: TyCtxt<'_>, store: &Path) -> String {
    let mut u = Uses { tcx, store, crates: HashMap::new(), body: None, found: BTreeMap::new() };
    tcx.hir_walk_toplevel_module(&mut u);
    let mut out = String::new();
    for (owner, refs) in &u.found {
        match owner {
            Some(o) => write!(out, "{o}\t").unwrap(),
            None => out.push_str("!\t"),
        }
        for d in refs {
            match u.crates.get(&d.krate) {
                Some(Some(id)) => write!(out, "{id}:{} ", d.index.as_u32()).unwrap(),
                _ => write!(out, "{} ", d.index.as_u32()).unwrap(),
            }
        }
        out.push('\n');
    }
    out
}

// --------------------------------------------------------------- patch mode

struct Patch;

impl Callbacks for Patch {
    fn config(&mut self, config: &mut interface::Config) {
        // Short names in messages, as rustc itself prints them.
        config.opts.trimmed_def_paths = true;
        config.override_queries = Some(patch_queries);
    }

    fn after_expansion<'tcx>(&mut self, _: &interface::Compiler, tcx: TyCtxt<'tcx>) -> Compilation {
        open_fields(tcx);
        Compilation::Continue
    }

    /// Tells which crates the patch can see, for `Saved` in `patch.rs`.
    fn after_analysis<'tcx>(&mut self, _: &interface::Compiler, tcx: TyCtxt<'tcx>) -> Compilation {
        if let Some(p) = std::env::var_os("FASTER_SEEN") {
            let seen: Vec<String> = tcx.crates(()).iter().filter_map(|k| crate_id(tcx, *k)).collect();
            let _ = std::fs::write(p, seen.join("\n"));
        }
        Compilation::Continue
    }
}

macro_rules! saved {
    ($($name:ident: $t:ty;)*) => { $(static $name: OnceLock<$t> = OnceLock::new();)* };
}
saved! {
    CODEGEN_ATTRS: for<'tcx> fn(TyCtxt<'tcx>, LocalDefId) -> CodegenFnAttrs;
    EXTERN_CODEGEN_ATTRS: for<'tcx> fn(TyCtxt<'tcx>, DefId) -> CodegenFnAttrs;
    TRIMMED: for<'tcx> fn(TyCtxt<'tcx>, ()) -> DefIdMap<Symbol>;
    VISIBILITY: for<'tcx> fn(TyCtxt<'tcx>, DefId) -> Visibility<ModId>;
    CHILDREN: for<'tcx> fn(TyCtxt<'tcx>, DefId) -> &'tcx [ModChild];
    ITEMS: for<'tcx> fn(TyCtxt<'tcx>, DefId) -> &'tcx [DefId];
    REACHABLE: for<'tcx> fn(TyCtxt<'tcx>, DefId) -> bool;
}

/// Is this the crate being patched?
fn is_host(tcx: TyCtxt<'_>, krate: CrateNum) -> bool {
    static KNOWN: AtomicU32 = AtomicU32::new(u32::MAX);
    static META: OnceLock<PathBuf> = OnceLock::new();
    if KNOWN.load(Relaxed) != u32::MAX {
        return krate.as_u32() == KNOWN.load(Relaxed);
    }
    let meta = META.get_or_init(|| {
        std::fs::canonicalize(std::env::var_os("FASTER_PATCH_META").unwrap()).unwrap()
    });
    let hit = tcx.used_crate_source(krate).paths().any(|p| p.as_path() == Path::new(meta));
    if hit {
        KNOWN.store(krate.as_u32(), Relaxed);
    }
    hit
}

/// Has the patch a new version of this item, or does it no longer exist? The
/// old one must then not be found by name.
fn is_hidden(tcx: TyCtxt<'_>, d: DefId) -> bool {
    // Lines of `<crate> <number>`, with `.` for the crate being patched.
    static ALL: OnceLock<HashMap<String, HashSet<u32>>> = OnceLock::new();
    let all = ALL.get_or_init(|| {
        let mut m: HashMap<String, HashSet<u32>> = HashMap::new();
        let text = std::env::var_os("FASTER_HIDE").map(|p| std::fs::read_to_string(p).expect("reading FASTER_HIDE"));
        for (k, n) in text.iter().flat_map(|t| t.lines()).filter_map(|l| l.split_once(' ')) {
            m.entry(k.into()).or_default().insert(n.parse().unwrap());
        }
        m
    });
    if all.is_empty() || d.is_local() {
        return false;
    }
    let k = if is_host(tcx, d.krate) { Some(".".to_string()) } else { crate_id(tcx, d.krate) };
    k.and_then(|k| all.get(&k)).is_some_and(|s| s.contains(&d.index.as_u32()))
}

/// Makes every field of the host's types public and its variants exhaustive.
///
/// Field visibility is stored inside type definitions, which are interned by
/// id alone, so a changed copy would lose to one that was loaded earlier.
/// Changing the interned definition is the only way that always works.
fn open_fields(tcx: TyCtxt<'_>) {
    let Some(host) = tcx.crates(()).iter().copied().find(|c| is_host(tcx, *c)) else { return };
    for i in 0..tcx.num_extern_def_ids(host) {
        let d = DefId { krate: host, index: DefIndex::from_usize(i) };
        if !matches!(tcx.def_kind(d), DefKind::Struct | DefKind::Union | DefKind::Enum) {
            continue;
        }
        let adt = tcx.adt_def(d);
        // `TypeId`s depend on field visibility. The compiler computes that part
        // once per definition, so have it done before the definition changes.
        tcx.type_id_hash(ty::Ty::new_adt(tcx, adt, ty::GenericArgs::empty()));
        for v in adt.variants().iter().filter(|v| v.is_field_list_non_exhaustive()) {
            let id = adt.is_enum().then_some(v.def_id);
            // SAFETY: as below. The fields move over; the old value is not dropped.
            unsafe {
                let fields = (&raw const v.fields).read();
                let open = ty::VariantDef::new(v.name, id, v.ctor, v.discr, fields, d, None, false);
                (&raw const *v).cast_mut().write(open);
            }
        }
        if adt.is_variant_list_non_exhaustive() {
            close_variants(adt);
        }
        for f in adt.all_fields() {
            // SAFETY: definitions live in the compiler's writable arena, are
            // never freed, and nothing else runs between callbacks.
            unsafe { (&raw const f.vis).cast_mut().write_volatile(Visibility::Public) };
        }
    }
}

/// `#[non_exhaustive]` on an enum means nothing inside of the defining crate.
/// The flag is a private field: find it by its value, and check the effect.
fn close_variants(adt: ty::AdtDef<'_>) {
    let new = adt.flags() - ty::AdtFlags::IS_VARIANT_LIST_NON_EXHAUSTIVE;
    let (old, new) = (adt.flags().bits(), new.bits());
    let data = (&raw const *adt.0.0).cast_mut().cast::<u16>();
    for i in 0..size_of_val(adt.0.0) / 2 {
        // SAFETY: in bounds and aligned; as in `open_fields`. A field that
        // turns out to be another one gets its value back.
        unsafe {
            let p = data.add(i);
            if p.cast::<std::mem::MaybeUninit<u16>>().read_volatile().assume_init() != old {
                continue;
            }
            p.write_volatile(new);
            if !std::hint::black_box(adt).is_variant_list_non_exhaustive() {
                return;
            }
            p.write_volatile(old);
        }
    }
}

/// The compiler prints full paths for whatever a `use ...::*` could shadow,
/// and a patch has one for everything around it.
fn trimmed_def_paths(tcx: TyCtxt<'_>, (): ()) -> DefIdMap<Symbol> {
    let mut map = TRIMMED.get().unwrap()(tcx, ());
    for name in ["String", "Vec", "Option", "Result", "HashMap", "HashSet", "Arc", "Rc", "From", "Into", "Clone", "Copy", "Default", "Iterator", "IntoIterator", "Send", "Sync"] {
        let name = Symbol::intern(name);
        if let Some(d) = tcx.get_diagnostic_item(name).or_else(|| tcx.lang_items().iter().map(|x| x.1).find(|d| tcx.opt_item_name(*d) == Some(name))) {
            map.entry(d).or_insert(name);
        }
    }
    map
}

fn patch_queries(_: &Session, p: &mut Providers) {
    let _ = TRIMMED.set(p.queries.trimmed_def_paths);
    p.queries.trimmed_def_paths = trimmed_def_paths;
    let q = &mut p.extern_queries;
    let _ = VISIBILITY.set(q.visibility);
    let _ = CHILDREN.set(q.module_children);
    let _ = ITEMS.set(q.associated_item_def_ids);
    let _ = REACHABLE.set(q.is_reachable_non_generic);

    q.visibility = |tcx, d| {
        if is_host(tcx, d.krate) { Visibility::Public } else { VISIBILITY.get().unwrap()(tcx, d) }
    };
    q.module_children = |tcx, m| {
        let v = CHILDREN.get().unwrap()(tcx, m);
        let host = is_host(tcx, m.krate);
        let hidden = |c: &ModChild| c.res.opt_def_id().is_some_and(|d| is_hidden(tcx, d));
        if !host && !v.iter().any(hidden) {
            return v;
        }
        tcx.arena.alloc_from_iter(v.iter().filter(|c| !hidden(c)).map(|c| ModChild {
            ident: c.ident,
            res: c.res,
            vis: if host { Visibility::Public } else { c.vis },
            reexport_chain: c.reexport_chain.clone(),
        }))
    };
    q.associated_item_def_ids = |tcx, d| {
        let v = ITEMS.get().unwrap()(tcx, d);
        if v.iter().any(|i| is_hidden(tcx, *i)) {
            return tcx.arena.alloc_from_iter(v.iter().copied().filter(|i| !is_hidden(tcx, *i)));
        }
        v
    };
    // Every ordinary function in the host already exists in the test binary.
    q.is_reachable_non_generic = |tcx, d| {
        if is_host(tcx, d.krate)
            && matches!(tcx.def_kind(d), DefKind::Fn | DefKind::AssocFn)
            && !tcx.generics_of(d).requires_monomorphization(tcx)
        {
            return true;
        }
        REACHABLE.get().unwrap()(tcx, d)
    };
    // The host crate was privacy-checked already; the patch only borrows its view.
    p.queries.check_mod_privacy = |_, _| {};
    p.queries.check_private_in_public = |_, _| {};
    // Impls for types of the host crate are at home here.
    p.queries.orphan_check_impl = |_, _| Ok(());
    p.queries.body_is_nounwind = |_, _| false;
    p.extern_queries.body_is_nounwind = |_, _| false;
}
