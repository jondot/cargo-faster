//! Compares two versions of a source file and says what a patch must contain:
//! edited functions, new items, and what they take the place of. Anything
//! that a patch cannot express needs a real build.
use proc_macro2::Span;
use quote::ToTokens;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use syn::spanned::Spanned;
use syn::visit::Visit;
use syn::visit_mut::{self, VisitMut};
use syn::{Attribute, Block, File, FnArg, GenericParam, ImplItem, Item, Meta, Signature, UseTree};

/// Code for a patch.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Piece {
    pub name: String,
    /// Line in the current file at which `code` starts.
    pub line: usize,
    /// Code with `@@` standing for a unique number.
    pub code: String,
    /// `macro_rules!` definitions of the same file that may be used by it.
    pub macros: Vec<String>,
    /// An `async fn` edited in place: `code` also has a poll and a drop
    /// function, with marks for what only the compiler knows (`patch::Writer`).
    pub is_async: bool,
    /// Number of arguments, which is also the number of marks for them.
    pub inputs: usize,
    /// Column of what follows `COLUMN` in `code`.
    pub column: usize,
    /// Keeps an attribute macro such as `#[tokio::test]`.
    pub test_macro: bool,
    /// `#[rstest]` may put the function inside of another one of the same name.
    pub nested: bool,
    /// A method in a trait of its own, which its callers must import.
    pub method: bool,
    /// Attributes for `LINTS` in `code`. Only used when checking.
    pub lints: String,
}

/// Line (from 1) and column (from 0) of a name.
pub type Pos = (usize, usize);

#[derive(Debug)]
pub enum Kind {
    /// Only the body of a function changed.
    Edited { old: Pos },
    /// Callers must be compiled again, for `new` or because it is gone.
    Replaced { old: Pos, new: Option<Piece> },
    Added(Piece),
    /// An inline test module is gone.
    TestsRemoved,
}

#[derive(Debug)]
pub struct Change {
    pub name: String,
    /// Inline modules inside of the file.
    pub module: Vec<String>,
    pub kind: Kind,
    pub is_test: bool,
    /// Other code can refer to it by its name alone.
    pub importable: bool,
}

/// One name brought into scope by a `use`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Leaf {
    /// `cfg` and visibility.
    pub before: String,
    pub path: Vec<String>,
    /// `*` for a glob import.
    pub name: String,
}

impl Leaf {
    pub fn code(&self) -> String {
        let Leaf { before, path, name } = self;
        let path = path.join("::");
        if name == "*" {
            format!("{before} use {path}::*;")
        } else if path.rsplit("::").next() == Some(name) {
            format!("{before} use {path};")
        } else {
            format!("{before} use {path} as {name};")
        }
    }
}

pub struct Source {
    pub text: String,
    ast: File,
}

impl Source {
    pub fn parse(text: String) -> Option<Source> {
        let ast = syn::parse_file(&text).ok()?;
        Some(Source { text, ast })
    }
    /// Is this inline module, or one around it, only there for `cfg(test)`?
    pub fn is_test_module(&self, module: &[String]) -> bool {
        let mut items = &self.ast.items;
        for name in module {
            let mut same = items.iter().filter_map(|i| match i {
                Item::Mod(m) if m.ident == name => m.content.as_ref().map(|c| (m, &c.1)),
                _ => None,
            });
            let (Some((m, inner)), None) = (same.next(), same.next()) else { return false };
            if m.attrs.iter().any(|a| text_of(a).replace(' ', "") == "#[cfg(test)]") {
                return true;
            }
            items = inner;
        }
        false
    }
    /// Every `use`, by inline module.
    pub fn uses(&self) -> Vec<(Vec<String>, Leaf)> {
        let mut out = Vec::new();
        each_module(&self.ast.items, &mut Vec::new(), &mut |m, items| {
            out.extend(leaves(items).into_iter().map(|l| (m.to_vec(), l)));
        });
        out
    }
    /// Is something of this name defined in this inline module?
    pub fn defines(&self, module: &[String], name: &str) -> bool {
        let mut found = false;
        each_module(&self.ast.items, &mut Vec::new(), &mut |m, items| {
            let named = |i: &Item| item_name(i).is_some_and(|n| n == name) || matches!(i, Item::Fn(f) if f.sig.ident == name);
            found |= m == module && items.iter().any(named);
        });
        found
    }
}

/// Every identifier in a piece of code.
pub fn words(code: &str, out: &mut HashSet<String>) {
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    out.extend(code.split(|c| !is_word(c)).filter(|w| !w.is_empty()).map(String::from));
}

fn each_module<'a>(items: &'a [Item], path: &mut Vec<String>, f: &mut dyn FnMut(&[String], &'a [Item])) {
    f(path, items);
    for i in items {
        if let Item::Mod(m) = i
            && let Some((_, v)) = &m.content
        {
            path.push(m.ident.to_string());
            each_module(v, path, f);
            path.pop();
        }
    }
}

fn leaves(items: &[Item]) -> BTreeSet<Leaf> {
    fn walk(t: &UseTree, before: &str, path: &mut Vec<String>, out: &mut BTreeSet<Leaf>) {
        let leaf = |path: Vec<String>, name: String| Leaf { before: before.into(), path, name };
        match t {
            UseTree::Path(p) => {
                path.push(p.ident.to_string());
                walk(&p.tree, before, path, out);
                path.pop();
            }
            UseTree::Name(n) if n.ident == "self" => {
                _ = out.insert(leaf(path.clone(), path.last().cloned().unwrap_or_default()))
            }
            UseTree::Name(n) => {
                let mut p = path.clone();
                p.push(n.ident.to_string());
                out.insert(leaf(p, n.ident.to_string()));
            }
            UseTree::Rename(r) => {
                let mut p = path.clone();
                if r.ident != "self" {
                    p.push(r.ident.to_string());
                }
                out.insert(leaf(p, r.rename.to_string()));
            }
            UseTree::Glob(_) => _ = out.insert(leaf(path.clone(), "*".into())),
            UseTree::Group(g) => g.items.iter().for_each(|t| walk(t, before, path, out)),
        }
    }
    let mut out = BTreeSet::new();
    for i in items {
        if let Item::Use(u) = i {
            let cfg: String = u.attrs.iter().filter(|a| a.path().is_ident("cfg")).map(|a| a.to_token_stream().to_string() + " ").collect();
            let mut path = Vec::new();
            if u.leading_colon.is_some() {
                path.push(String::new());
            }
            walk(&u.tree, &format!("{cfg}{}", u.vis.to_token_stream()), &mut path, &mut out);
        }
    }
    out
}

/// Who could use an import.
#[derive(Clone, Copy, PartialEq)]
pub enum Reach {
    /// Its module and the modules inside of it.
    Module,
    Crate,
    Everyone,
}

pub struct Diff {
    pub changes: Vec<Change>,
    /// New imports, by inline module.
    pub uses: Vec<(Vec<String>, Leaf)>,
    /// Removed imports.
    pub gone: Vec<(String, Reach)>,
}

/// Compares two versions of a file, or says why a real build is needed.
pub fn diff(old: &Source, new: &Source) -> Result<Diff, String> {
    let mut d = Differ { new, old_text: None, old, out: Diff { changes: Vec::new(), uses: Vec::new(), gone: Vec::new() } };
    if attrs_key(&old.ast.attrs, true) != attrs_key(&new.ast.attrs, true) {
        return Err("the attributes of the crate or module changed".into());
    }
    d.module(&mut Vec::new(), &old.ast.items, &new.ast.items, &Ctx::default())?;
    Ok(d.out)
}

/// The functions of `old` that still exist, by their old position.
pub fn functions<'a>(old: &'a Source, new: &'a Source) -> HashMap<Pos, (Found<'a>, Found<'a>)> {
    fn go<'a>(a: &'a [Item], b: &'a [Item], ca: &Ctx<'a>, cb: &Ctx<'a>, out: &mut HashMap<Pos, (Found<'a>, Found<'a>)>) {
        let mut fb = found(b, cb);
        for (k, x) in found(a, ca) {
            if let Some(y) = fb.remove(&k) {
                out.insert(pos(&x.sig.ident), (x, y));
            }
        }
        let (ma, mb) = (inline_mods(a, ca), inline_mods(b, cb));
        for (k, (v, c)) in &ma {
            if let Some((w, d)) = mb.get(k) {
                go(v, w, c, d, out);
            }
        }
    }
    let mut out = HashMap::new();
    go(&old.ast.items, &new.ast.items, &Ctx::default(), &Ctx::default(), &mut out);
    out
}

fn pos(i: &proc_macro2::Ident) -> Pos {
    let p = i.span().start();
    (p.line, p.column)
}

fn text_of(t: &impl ToTokens) -> String {
    t.to_token_stream().to_string()
}

/// How often each name is imported or defined in a module.
fn names(items: &[Item]) -> HashMap<String, usize> {
    fn imported(t: &UseTree, parent: &str, add: &mut dyn FnMut(String)) {
        match t {
            UseTree::Path(p) => imported(&p.tree, &p.ident.to_string(), add),
            UseTree::Name(n) if n.ident == "self" => add(parent.into()),
            UseTree::Name(n) => add(n.ident.to_string()),
            UseTree::Rename(r) => add(r.rename.to_string()),
            UseTree::Glob(_) => {}
            UseTree::Group(g) => g.items.iter().for_each(|t| imported(t, parent, add)),
        }
    }
    let mut out = HashMap::new();
    let mut add = |n: String| *out.entry(n).or_default() += 1;
    for i in items {
        match i {
            Item::Use(u) => imported(&u.tree, "", &mut add),
            Item::Fn(f) => add(f.sig.ident.to_string()),
            Item::Impl(i) => {
                let key = impl_key(i);
                for m in &i.items {
                    if let ImplItem::Fn(f) = m {
                        add(format!("{key}::{}", f.sig.ident));
                    }
                }
            }
            // A later `macro_rules!` may replace an earlier one.
            Item::Macro(_) => {}
            i => {
                if let Some(n) = item_name(i) {
                    add(n.to_string());
                }
            }
        }
    }
    out.remove("_");
    out
}

/// Something that fewer places may use than before. Patches do not notice.
pub fn hidden(old: &Source, new: &Source) -> Option<String> {
    fn rank(v: &syn::Visibility) -> u8 {
        match v {
            syn::Visibility::Public(_) => 2,
            syn::Visibility::Restricted(_) => 1,
            syn::Visibility::Inherited => 0,
        }
    }
    fn go(items: &[Item], module: &str, out: &mut BTreeMap<String, Vec<(u8, String)>>) {
        let mut add = |key: String, v: &syn::Visibility| out.entry(module.to_string() + &key).or_default().push((rank(v), text_of(v)));
        for i in items {
            match i {
                Item::Fn(f) => add(format!("fn {}", f.sig.ident), &f.vis),
                Item::Use(u) => add(format!("use {}", text_of(&u.tree)), &u.vis),
                Item::Impl(i) => {
                    for m in &i.items {
                        match m {
                            ImplItem::Fn(f) => add(format!("{} {}", text_of(&i.self_ty), f.sig.ident), &f.vis),
                            ImplItem::Const(c) => add(format!("{} {}", text_of(&i.self_ty), c.ident), &c.vis),
                            _ => {}
                        }
                    }
                }
                i => {
                    if let (Some(n), Some(v)) = (item_name(i), vis_of(&mut i.clone())) {
                        add(n.to_string(), v);
                    }
                }
            }
        }
        for i in items {
            if let Item::Mod(m) = i
                && let Some((_, v)) = &m.content
            {
                go(v, &format!("{module}{}::", m.ident), out);
            }
        }
    }
    let all = |s: &Source| {
        let mut out = BTreeMap::new();
        go(&s.ast.items, "", &mut out);
        out
    };
    let new = all(new);
    let less = |(k, a): &(String, Vec<(u8, String)>)| {
        new.get(k).is_some_and(|b| a.iter().zip(b).any(|(a, b)| b.0 < a.0 || a.0 == 1 && b.0 == 1 && a.1 != b.1))
    };
    all(old).into_iter().find(less).map(|(k, _)| k)
}

/// The lint levels set on an item itself.
fn own_lints(attrs: &[Attribute]) -> String {
    let set = |a: &&Attribute| ["allow", "warn", "deny", "expect", "forbid"].iter().any(|n| a.path().is_ident(n));
    // What is forbidden cannot be set again further in, which patches do.
    attrs.iter().filter(set).map(|a| text_of(a).replacen("forbid", "deny", 1) + " ").collect()
}

/// Whether lint levels changed that a patch would not notice.
pub fn same_lints(old: &Source, new: &Source) -> bool {
    #[derive(Default)]
    struct Outside(String);
    impl<'a> Visit<'a> for Outside {
        fn visit_attribute(&mut self, a: &'a Attribute) {
            self.0 += &own_lints(std::slice::from_ref(a));
        }
        fn visit_item_fn(&mut self, _: &'a syn::ItemFn) {}
        fn visit_impl_item_fn(&mut self, _: &'a syn::ImplItemFn) {}
    }
    let outside = |s: &Source| {
        let mut o = Outside::default();
        o.visit_file(&s.ast);
        o.0
    };
    outside(old) == outside(new)
        && functions(old, new).values().all(|(a, b)| own_lints(a.attrs) == own_lints(b.attrs) || text_of(a.block) != text_of(b.block))
}

/// Attributes that change nothing about the code.

fn is_note(a: &Attribute) -> bool {
    ["doc", "allow", "warn", "deny", "expect", "forbid", "must_use", "deprecated"].iter().any(|n| a.path().is_ident(n))
        || a.path().segments.first().is_some_and(|s| s.ident == "clippy" || s.ident == "rustfmt")
}

fn attrs_key(v: &[Attribute], no_docs: bool) -> String {
    v.iter().filter(|a| !is_note(a) || (!no_docs && a.path().is_ident("doc"))).map(text_of).collect()
}

fn cfg_key(v: &[Attribute]) -> String {
    v.iter().filter(|a| a.path().is_ident("cfg")).map(text_of).collect()
}

fn impl_key(i: &syn::ItemImpl) -> String {
    text_of(&syn::ItemImpl {
        attrs: i.attrs.iter().filter(|a| !is_note(a)).cloned().collect(),
        generics: i.generics.clone(),
        trait_: i.trait_.clone(),
        self_ty: i.self_ty.clone(),
        items: Vec::new(),
        ..*i
    })
}

fn inline_mods<'a>(items: &'a [Item], ctx: &Ctx<'a>) -> BTreeMap<String, (&'a [Item], Ctx<'a>)> {
    let mut ctx = ctx.clone();
    let mut out = BTreeMap::new();
    for i in items {
        match i {
            Item::Macro(m) => ctx.macros.extend(macro_text(m)),
            Item::Mod(m) => {
                if let Some((_, v)) = &m.content {
                    let mut c = ctx.clone();
                    c.attrs.extend(&m.attrs);
                    out.insert(format!("{} {}", m.ident, attrs_key(&m.attrs, true)), (&v[..], c));
                }
            }
            _ => {}
        }
    }
    out
}

#[derive(Default, Clone)]
struct Ctx<'a> {
    attrs: Vec<&'a Attribute>,
    macros: Vec<String>,
}

pub struct Found<'a> {
    ctx: Ctx<'a>,
    attrs: &'a [Attribute],
    sig: &'a Signature,
    block: &'a Block,
    imp: Option<&'a syn::ItemImpl>,
}

impl Found<'_> {
    pub fn name(&self) -> String {
        self.sig.ident.to_string()
    }
    pub fn is_test(&self) -> bool {
        is_test(self.attrs)
    }
    /// Everything that callers of the function depend on.
    fn outside(&self) -> String {
        format!("{} {}", attrs_key(self.attrs, true), declaration(self.sig, "f"))
    }
    fn body(&self) -> String {
        // Names of the arguments are private to the function.
        let args: String = self.sig.inputs.iter().map(|a| text_of(a) + ",").collect();
        format!("{args} {}", text_of(self.block))
    }
    /// Can only change along with its callers, so it stays what it is.
    fn in_trait_impl(&self) -> bool {
        self.imp.is_some_and(|i| i.trait_.is_some())
    }
}

/// The functions of one module, by what identifies them.
fn found<'a>(items: &'a [Item], ctx: &Ctx<'a>) -> BTreeMap<String, Found<'a>> {
    let mut ctx = ctx.clone();
    let mut out = BTreeMap::new();
    let mut add = |key: String, f: Found<'a>| {
        let mut k = key.clone();
        let mut n = 0;
        while out.contains_key(&k) {
            n += 1;
            k = format!("{key} {n}");
        }
        out.insert(k, f);
    };
    for i in items {
        match i {
            Item::Macro(m) => ctx.macros.extend(macro_text(m)),
            Item::Fn(f) => {
                let key = format!("fn {} {}", f.sig.ident, cfg_key(&f.attrs));
                add(key, Found { ctx: ctx.clone(), attrs: &f.attrs, sig: &f.sig, block: &f.block, imp: None });
            }
            Item::Impl(i) => {
                let header = impl_key(i);
                for m in &i.items {
                    if let ImplItem::Fn(f) = m {
                        let key = format!("{header} fn {} {}", f.sig.ident, cfg_key(&f.attrs));
                        add(key, Found { ctx: ctx.clone(), attrs: &f.attrs, sig: &f.sig, block: &f.block, imp: Some(i) });
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// The name in `A<B>`.
fn type_name(t: &syn::Type) -> Option<String> {
    match t {
        syn::Type::Path(p) => Some(p.path.segments.last()?.ident.to_string()),
        syn::Type::Reference(r) => type_name(&r.elem),
        _ => None,
    }
}

fn item_name(i: &Item) -> Option<&proc_macro2::Ident> {
    Some(match i {
        Item::Const(x) => &x.ident,
        Item::Static(x) => &x.ident,
        Item::Struct(x) => &x.ident,
        Item::Enum(x) => &x.ident,
        Item::Union(x) => &x.ident,
        Item::Trait(x) => &x.ident,
        Item::Type(x) => &x.ident,
        Item::Mod(x) => &x.ident,
        Item::Macro(x) => x.ident.as_ref()?,
        _ => return None,
    })
}

fn describe(i: &Item) -> String {
    let what = match i {
        Item::Struct(_) => "the struct",
        Item::Enum(_) => "the enum",
        Item::Union(_) => "the union",
        Item::Trait(_) => "the trait",
        Item::Type(_) => "the type",
        Item::Mod(_) => "the module",
        Item::Macro(m) if m.ident.is_some() => "the macro",
        Item::Macro(m) => return format!("`{}!`", path_text(&m.mac.path)),
        Item::Impl(i) => return format!("`impl {} for {}`", i.trait_.as_ref().map(|t| path_text(&t.1)).unwrap_or_default(), text_of(&i.self_ty)),
        Item::ExternCrate(_) => "an `extern crate`",
        _ => "an item",
    };
    format!("{what} `{}`", item_name(i).map(|n| n.to_string()).unwrap_or_default())
}

fn vis_of(i: &mut Item) -> Option<&mut syn::Visibility> {
    Some(match i {
        Item::Const(x) => &mut x.vis,
        Item::Static(x) => &mut x.vis,
        Item::Struct(x) => &mut x.vis,
        Item::Enum(x) => &mut x.vis,
        Item::Union(x) => &mut x.vis,
        Item::Trait(x) => &mut x.vis,
        Item::Type(x) => &mut x.vis,
        Item::Mod(x) => &mut x.vis,
        _ => return None,
    })
}

fn attrs_of(i: &Item) -> &[Attribute] {
    match i {
        Item::Const(x) => &x.attrs,
        Item::Static(x) => &x.attrs,
        Item::Struct(x) => &x.attrs,
        Item::Enum(x) => &x.attrs,
        Item::Union(x) => &x.attrs,
        Item::Trait(x) => &x.attrs,
        Item::Type(x) => &x.attrs,
        Item::Mod(x) => &x.attrs,
        Item::Macro(x) => &x.attrs,
        Item::Impl(x) => &x.attrs,
        _ => &[],
    }
}

/// An item as text, without what makes no difference: who may see it, and
/// comments unless a macro may read them.
fn item_key(i: &Item) -> String {
    struct NoNotes;
    impl VisitMut for NoNotes {
        fn visit_attributes_mut(&mut self, v: &mut Vec<Attribute>) {
            v.retain(|a| !is_note(a));
        }
    }
    const STD: &[&str] = &["Debug", "Clone", "Copy", "PartialEq", "Eq", "PartialOrd", "Ord", "Hash", "Default"];
    let mut i = i.clone();
    if let Some(v) = vis_of(&mut i) {
        *v = syn::Visibility::Inherited;
    }
    let simple = attrs_of(&i).iter().all(|a| match &a.meta {
        Meta::List(l) if a.path().is_ident("derive") => {
            l.tokens.to_string().split(',').map(str::trim).all(|d| d.is_empty() || STD.contains(&d))
        }
        _ => a.path().is_ident("repr") || a.path().is_ident("macro_export") || harmless(&path_text(a.path())),
    });
    if simple && !matches!(i, Item::Macro(_)) {
        NoNotes.visit_item_mut(&mut i);
    }
    text_of(&i)
}

fn is_test(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|a| is(a, &["test", "rstest", "test_case", "bench", "quickcheck"]))
}

/// Attributes of functions and statics that are known by their symbol.
fn has_fixed_symbol(attrs: &[Attribute]) -> bool {
    const BAD: &[&str] = &["no_mangle", "export_name", "link_section", "used", "global_allocator", "panic_handler", "proc_macro", "proc_macro_derive", "proc_macro_attribute"];
    attrs.iter().any(|a| {
        let t = a.to_token_stream();
        BAD.iter().any(|b| mentions(t.clone(), b)) || a.path().is_ident("naked")
    })
}

fn no_includes(code: &str) -> Result<(), String> {
    for m in ["include", "include_str", "include_bytes"] {
        if code.contains(&format!("{m} !")) || code.contains(&format!("{m}!")) {
            return Err(format!("uses `{m}!`"));
        }
    }
    Ok(())
}

struct Differ<'a> {
    old: &'a Source,
    new: &'a Source,
    /// Names that the old file uses without a path, once looked for: all of
    /// them, and those that are called.
    old_text: Option<(HashSet<String>, HashSet<String>)>,
    out: Diff,
}

impl<'a> Differ<'a> {
    /// Was `name` already used before it was defined or imported here? It then
    /// came from elsewhere, and code that looks unchanged has a new meaning.
    fn check_new_name(&mut self, name: &str, function: bool) -> Result<(), String> {
        let (all, called) = self.old_text.get_or_insert_with(|| {
            use proc_macro2::{TokenStream, TokenTree};
            fn walk(t: TokenStream, all: &mut HashSet<String>, called: &mut HashSet<String>) {
                let mut before = [' '; 2];
                let mut last: Option<String> = None;
                for t in t {
                    let c = match &t {
                        TokenTree::Punct(p) => p.as_char(),
                        TokenTree::Group(g) if g.delimiter() == proc_macro2::Delimiter::Parenthesis => {
                            called.extend(last.take());
                            ' '
                        }
                        _ => ' ',
                    };
                    last = None;
                    if let TokenTree::Ident(i) = &t {
                        if before[1] != '.' && before != [':', ':'] {
                            all.insert(i.to_string());
                            last = Some(i.to_string());
                        }
                        if i == "fn" {
                            before = ['.', '.'];
                            continue;
                        }
                    }
                    if let TokenTree::Group(g) = t {
                        walk(g.stream(), all, called);
                    }
                    before = [before[1], c];
                }
            }
            let (mut all, mut called) = (HashSet::new(), HashSet::new());
            let mut f = self.old.ast.clone();
            f.items.retain(|i| !matches!(i, Item::Use(_)));
            walk(f.to_token_stream(), &mut all, &mut called);
            (all, called)
        });
        if (if function { called } else { all }).contains(name) {
            return Err(format!("`{name}` may now mean something else in code that did not change"));
        }
        Ok(())
    }

    fn module(&mut self, path: &mut Vec<String>, a: &'a [Item], b: &'a [Item], ctx: &Ctx<'a>) -> Result<(), String> {
        let before = names(a);
        if let Some((n, _)) = names(b).into_iter().find(|(n, c)| *c > 1 && *c > before.get(n).copied().unwrap_or(0)) {
            return Err(format!("`{n}` is there more than once"));
        }

        // Imports.
        let (ua, ub) = (leaves(a), leaves(b));
        for l in ua.iter().filter(|l| l.name != "_" && !ub.iter().any(|m| (&m.path, &m.name) == (&l.path, &l.name))) {
            if l.name == "*" {
                return Err("a glob import was removed".into());
            }
            let reach = match () {
                _ if !l.before.contains("pub") => Reach::Module,
                _ if l.before.contains('(') => Reach::Crate,
                _ => Reach::Everyone,
            };
            self.out.gone.push((l.name.clone(), reach));
        }
        let strip = |u: &BTreeSet<Leaf>| -> BTreeMap<(Vec<String>, String), Leaf> {
            u.iter().map(|l| ((l.path.clone(), l.name.clone()), l.clone())).collect()
        };
        let (ua, ub) = (strip(&ua), strip(&ub));
        let gone: HashSet<&String> = ua.keys().filter(|k| !ub.contains_key(k)).map(|k| &k.1).collect();
        for (_, l) in ub.iter().filter(|(k, _)| !ua.contains_key(k)) {
            if l.name == "*" {
                return Err("a glob import was added".into());
            }
            if gone.contains(&l.name) && l.name != "_" {
                return Err(format!("`{}` is imported from elsewhere now", l.name));
            }
            if l.name != "_" {
                self.check_new_name(&l.name, false)?;
            }
            self.out.uses.push((path.clone(), l.clone()));
        }
        for name in gone.iter().filter(|n| **n != "*" && **n != "_") {
            // Code that is compiled again must not find it any more, but the
            // old crate still has it. Unused imports are what gets removed.
            let mut rest: Vec<Item> = b.iter().filter(|i| !matches!(i, Item::Use(_))).cloned().collect();
            struct NoNotes;
            impl VisitMut for NoNotes {
                fn visit_attributes_mut(&mut self, v: &mut Vec<Attribute>) {
                    v.retain(|a| !a.path().is_ident("doc"));
                }
            }
            rest.iter_mut().for_each(|i| NoNotes.visit_item_mut(i));
            let defines = rest.iter().any(|i| item_name(i).is_some_and(|n| n == *name) || matches!(i, Item::Fn(f) if f.sig.ident == *name));
            if !defines && mentions(rest.iter().map(|i| i.to_token_stream()).collect(), name) {
                return Err(format!("the import of `{name}` was removed, but the name is still there"));
            }
        }

        // Functions and methods.
        let (mut fa, fb) = (found(a, ctx), found(b, ctx));
        let new_types: HashSet<String> = {
            let names = |v: &[Item]| -> HashSet<String> {
                v.iter().filter(|i| matches!(i, Item::Struct(_) | Item::Enum(_) | Item::Union(_))).filter_map(item_name).map(|n| n.to_string()).collect()
            };
            let old = names(a);
            names(b).into_iter().filter(|n| !old.contains(n)).collect()
        };
        let whole = |i: &syn::ItemImpl| type_name(&i.self_ty).is_some_and(|n| new_types.contains(&n));
        let trait_impls: HashSet<String> =
            a.iter().filter_map(|i| if let Item::Impl(i) = i { i.trait_.is_some().then(|| impl_key(i)) } else { None }).collect();
        let mut added = Vec::new();
        for (k, y) in &fb {
            let change = |kind| Change {
                name: y.name(),
                module: path.clone(),
                kind,
                is_test: is_test(y.attrs),
                importable: y.imp.is_none(),
            };
            match fa.remove(k) {
                Some(x) if x.outside() == y.outside() => {
                    if x.body() != y.body() {
                        self.out.changes.push(change(Kind::Edited { old: pos(&x.sig.ident) }));
                    }
                }
                Some(_) if y.in_trait_impl() => return Err(format!("the signature of `{}` changed", y.name())),
                Some(x) => {
                    let new = Some(copy(y, &self.new.text).map_err(|w| format!("`{}` {w}", y.name()))?);
                    let mut c = change(Kind::Replaced { old: pos(&x.sig.ident), new });
                    c.is_test |= is_test(x.attrs);
                    self.out.changes.push(c);
                }
                None => match y.imp {
                    Some(i) if whole(i) => {}
                    Some(i) if i.trait_.is_some() => {
                        if trait_impls.contains(&impl_key(i)) {
                            return Err(format!("`{}` was added to {}", y.name(), describe(&Item::Impl(i.clone()))));
                        }
                    }
                    _ => added.push((k, change(Kind::Added(copy(y, &self.new.text).map_err(|w| format!("`{}` {w}", y.name()))?)))),
                },
            }
        }
        for (_, c) in added {
            let replaces = fa.values().any(|x| x.imp.is_none() && x.name() == c.name);
            if c.importable && !replaces {
                self.check_new_name(&c.name, true)?;
            }
            self.out.changes.push(c);
        }
        for x in fa.values() {
            if x.in_trait_impl() {
                return Err(format!("`{}` was removed from {}", x.name(), describe(&Item::Impl(x.imp.unwrap().clone()))));
            }
            if has_fixed_symbol(x.attrs) {
                return Err(format!("`{}` was removed", x.name()));
            }
            self.out.changes.push(Change {
                name: x.name(),
                module: path.clone(),
                kind: Kind::Replaced { old: pos(&x.sig.ident), new: None },
                is_test: is_test(x.attrs),
                importable: x.imp.is_none(),
            });
        }

        // What else impls contain.
        let rest = |v: &[Item]| -> BTreeSet<String> {
            v.iter()
                .filter_map(|i| if let Item::Impl(i) = i { Some(i) } else { None })
                .filter(|i| i.trait_.is_none() && !whole(i))
                .flat_map(|i| i.items.iter().filter(|m| !matches!(m, ImplItem::Fn(_))).map(|m| impl_key(i) + &text_of(m)))
                .collect()
        };
        if rest(a) != rest(b) {
            return Err("a constant or type inside of an `impl` changed".into());
        }

        // Constants.
        let consts = |v: &'a [Item]| -> BTreeMap<String, &'a Item> {
            v.iter()
                .filter(|i| matches!(i, Item::Const(_) | Item::Static(_)))
                .map(|i| (format!("{} {}", item_name(i).unwrap(), cfg_key(attrs_of(i))), i))
                .collect()
        };
        let (mut ca, cb) = (consts(a), consts(b));
        for (k, y) in cb {
            let x = ca.remove(&k);
            if x.is_some_and(|x| item_key(x) == item_key(y)) {
                continue;
            }
            if has_fixed_symbol(attrs_of(y)) || item_name(y).unwrap() == "_" {
                return Err(format!("the constant `{}` changed", item_name(y).unwrap()));
            }
            let name = item_name(y).unwrap().to_string();
            let new = self.verbatim(y, ctx, b)?;
            let kind = match x {
                Some(x) => Kind::Replaced { old: pos(item_name(x).unwrap()), new: Some(new) },
                None => {
                    self.check_new_name(&name, false)?;
                    Kind::Added(new)
                }
            };
            self.out.changes.push(Change { name, module: path.clone(), kind, is_test: false, importable: true });
        }
        for x in ca.values() {
            let n = item_name(x).unwrap();
            if has_fixed_symbol(attrs_of(x)) || n == "_" {
                return Err(format!("the constant `{n}` was removed"));
            }
            self.out.changes.push(Change {
                name: n.to_string(),
                module: path.clone(),
                kind: Kind::Replaced { old: pos(n), new: None },
                is_test: false,
                importable: true,
            });
        }

        // Inline modules, and then everything that is left.
        let (ma, mb) = (inline_mods(a, ctx), inline_mods(b, ctx));
        for (k, (v, _)) in &ma {
            let name = k.split(' ').next().unwrap().to_string();
            match mb.get(k) {
                Some((w, c)) => {
                    path.push(name);
                    self.module(path, v, w, c)?;
                    path.pop();
                }
                None if k.contains("cfg (test)") && !mb.keys().any(|m| m.split(' ').next() == Some(&name)) => {
                    self.out.changes.push(Change { name, module: path.clone(), kind: Kind::TestsRemoved, is_test: true, importable: false });
                }
                None => return Err(format!("the module `{name}` changed")),
            }
        }
        let other = |i: &&Item| match i {
            Item::Fn(_) | Item::Use(_) | Item::Const(_) | Item::Static(_) => false,
            Item::Mod(m) => m.content.is_none(),
            _ => true,
        };
        let key = |i: &Item, matched: &dyn Fn(&syn::ItemImpl) -> bool| match i {
            // Functions were compared already.
            Item::Impl(i) if matched(i) => {
                let mut i = i.clone();
                i.items.retain(|m| !matches!(m, ImplItem::Fn(_)));
                i.attrs.retain(|a| !is_note(a));
                text_of(&i)
            }
            i => item_key(i),
        };
        let all_b: HashSet<String> = b.iter().filter_map(|i| if let Item::Impl(i) = i { Some(impl_key(i)) } else { None }).collect();
        let mut left: HashMap<String, Vec<&Item>> = HashMap::new();
        for i in a.iter().filter(other) {
            if matches!(i, Item::Impl(x) if x.trait_.is_none()) {
                continue;
            }
            left.entry(key(i, &|i| all_b.contains(&impl_key(i)))).or_default().push(i);
        }
        let mut fresh = Vec::new();
        for i in b.iter().filter(other) {
            let known = |i: &syn::ItemImpl| trait_impls.contains(&impl_key(i));
            if let Item::Impl(x) = i
                && x.trait_.is_none()
            {
                if whole(x) {
                    fresh.push(i);
                }
                continue;
            }
            match left.get_mut(&key(i, &known)) {
                Some(v) if !v.is_empty() => _ = v.pop(),
                Some(_) => return Err(format!("{} is there more than once", describe(i))),
                _ => fresh.push(i),
            }
        }
        if let Some(i) = left.values().flatten().next() {
            return Err(format!("{} changed", describe(i)));
        }
        for (_, (v, _)) in mb.iter().filter(|(k, _)| !ma.contains_key(*k)) {
            fresh.extend(b.iter().filter(|i| matches!(i, Item::Mod(m) if m.content.as_ref().is_some_and(|c| std::ptr::eq(&c.1[..], *v)))));
        }
        for i in fresh {
            let name = item_name(i).map(|n| n.to_string()).unwrap_or_default();
            match i {
                Item::Struct(_) | Item::Enum(_) | Item::Union(_) | Item::Trait(_) | Item::Type(_) | Item::Mod(_) => {
                    self.check_new_name(&name, false)?
                }
                Item::Impl(x) => {
                    // These change how values of the type are used everywhere.
                    const FAR: &[&str] = &["Drop", "Copy", "Send", "Sync", "Unpin", "UnwindSafe", "RefUnwindSafe"];
                    if let Some((_, t, _)) = &x.trait_
                        && FAR.iter().any(|f| t.segments.last().unwrap().ident == f)
                        && !whole(x)
                    {
                        return Err(format!("{} was added", describe(i)));
                    }
                }
                Item::Macro(m) if m.ident.is_some() => {
                    if m.attrs.iter().any(|a| a.path().is_ident("macro_export")) {
                        return Err(format!("{} was added", describe(i)));
                    }
                    // `Ctx::macros` brings it along.
                    continue;
                }
                Item::Macro(m) => {
                    // Often the name of what the macro makes.
                    let first = |m: &syn::ItemMacro| m.mac.tokens.clone().into_iter().next().map(|t| (text_of(&m.mac.path), t.to_string()));
                    let same = |i: &&Item| matches!(i, Item::Macro(x) if x.ident.is_none() && first(x).is_some() && first(x) == first(m));
                    if b.iter().filter(same).count() > 1 {
                        return Err(format!("{} may make something that exists already", describe(i)));
                    }
                }
                _ => return Err(format!("{} was added", describe(i))),
            }
            let piece = self.verbatim(i, ctx, b)?;
            let is_test = piece.code.contains("test");
            let importable = !name.is_empty();
            self.out.changes.push(Change { name, module: path.clone(), kind: Kind::Added(piece), is_test, importable });
        }
        Ok(())
    }

    /// An item as it stands in the file.
    fn verbatim(&self, i: &Item, ctx: &Ctx, all: &[Item]) -> Result<Piece, String> {
        let r = i.span().byte_range();
        let mut code = self.new.text.get(r.clone()).ok_or("unusual source layout")?.to_string();
        no_includes(&code).map_err(|w| format!("{} {w}", describe(i)))?;
        let name = item_name(i).map(|n| n.to_string()).unwrap_or_default();
        if let Item::Mod(m) = i
            && m.content.is_none()
        {
            if m.attrs.iter().any(|a| a.path().is_ident("path")) {
                return Err(format!("the module `{name}` was added with a path"));
            }
            code = format!("#[path = \"{MOD_DIR}/{name}.rs\"] {code}");
        }
        if let (Item::Const(_) | Item::Static(_), Some(n)) = (i, item_name(i)) {
            // From the keyword on, to put another visibility in front.
            let mut j = i.clone();
            let vis = vis_of(&mut j).unwrap().span().byte_range();
            let from = if vis.is_empty() { None } else { Some(vis) };
            if let Some(v) = from {
                code.replace_range(v.start - r.start..v.end - r.start, "pub");
            } else {
                let kw = match i {
                    Item::Const(c) => c.const_token.span(),
                    Item::Static(c) => c.static_token.span(),
                    _ => unreachable!(),
                };
                code.insert_str(kw.byte_range().start - r.start, "pub ");
            }
            debug_assert!(code.contains(&n.to_string()));
        }
        code.insert_str(0, COLUMN);
        let mut macros = ctx.macros.clone();
        for x in all {
            if std::ptr::eq(x, i) {
                break;
            }
            if let Item::Macro(m) = x {
                macros.extend(macro_text(m));
            }
        }
        let at = i.span().start();
        Ok(Piece { name, line: at.line, column: at.column, code, macros, ..Piece::default() })
    }
}

/// Placed where the code of the file starts, which has this column.
pub const COLUMN: &str = "@COLUMN@";

/// Stands for the directory with the files of a module's children.
pub const MOD_DIR: &str = "@MODDIR@";

/// Macros, attributes and derives that need no import.
pub const PRELUDE_MACROS: &[&str] = &[
    "assert", "assert_eq", "assert_ne", "debug_assert", "debug_assert_eq", "debug_assert_ne", "matches", "assert_matches",
    "debug_assert_matches", "panic", "todo", "unimplemented", "unreachable", "print", "println", "eprint", "eprintln", "dbg",
    "format", "format_args", "write", "writeln", "vec", "r#try", "thread_local", "concat", "stringify", "cfg", "env", "option_env",
    "include", "include_str", "include_bytes", "line", "column", "file", "module_path", "compile_error", "test", "test_case",
    "bench", "derive", "global_allocator", "cfg_eval", "cfg_accessible", "Clone", "Copy", "Debug", "Default", "Eq", "PartialEq",
    "Ord", "PartialOrd", "Hash",
];

pub fn mentions(t: proc_macro2::TokenStream, name: &str) -> bool {
    t.into_iter().any(|t| match t {
        proc_macro2::TokenTree::Ident(i) => i == name,
        proc_macro2::TokenTree::Group(g) => mentions(g.stream(), name),
        _ => false,
    })
}

/// The new version of a function under its own name. Callers must be compiled
/// again to use it.
pub fn copy(f: &Found, text: &str) -> Result<Piece, String> {
    let (sig, attrs) = (f.sig, f.attrs);
    if has_fixed_symbol(attrs) {
        return Err("has a fixed symbol".into());
    }
    if f.in_trait_impl() {
        return Err("belongs to a trait".into());
    }
    let entry = sig.ident == "main" && f.imp.is_none() && !attrs.iter().any(|a| a.path().is_ident("cfg"));
    if entry {
        return Err("is where the program starts".into());
    }
    no_includes(&text_of(f.block))?;
    for a in &f.ctx.attrs {
        check_attr(a)?;
    }
    let slice = |a: usize, b: usize| text.get(a..b).ok_or("has an unusual source layout".to_string());
    let (id, end) = (sig.ident.span().byte_range(), f.block.span().byte_range().end);
    let list = |only_cfg: bool| -> String {
        attrs.iter().filter(|a| !is_note(a) && (!only_cfg || a.path().is_ident("cfg"))).map(|a| text_of(a) + " ").collect()
    };
    let start = sig_start(sig);
    let (code, at) = match f.imp {
        None => {
            let start = sig.constness.map_or(start, |c| c.span());
            (format!("{LINTS}{}pub {COLUMN}{}", list(false), slice(start.byte_range().start, end)?), start.start())
        }
        Some(i) => {
            for a in &i.attrs {
                check_attr(a)?;
            }
            let Header { params, args, ty, wher, .. } = impl_header(i)?;
            let decl = declaration(sig, &sig.ident.to_string());
            let sized = if needs_size(sig, i, &decl) { "Sized" } else { "" };
            let (cfg, all) = (list(true), list(false));
            let quals = slice(start.byte_range().start, id.start)?;
            (
                format!(
                    "{cfg}#[allow(unused)] pub trait __HotM@@{params}: {sized} {wher} {{ {decl} }} \
                     {cfg}impl{params} __HotM@@{args} for {ty} {wher} {{ {LINTS}{all}{quals}{COLUMN}{} }}",
                    slice(id.start, end)?
                ),
                sig.ident.span().start(),
            )
        }
    };
    Ok(Piece {
        name: f.name(),
        line: at.line,
        column: at.column,
        code,
        macros: f.ctx.macros.clone(),
        inputs: sig.inputs.len(),
        method: f.imp.is_some(),
        lints: f.imp.map_or(String::new(), |i| own_lints(&i.attrs)) + &own_lints(attrs),
        ..Piece::default()
    })
}

/// `str` and `Path` have no size, but must have methods too.
fn needs_size(sig: &Signature, i: &syn::ItemImpl, decl: &str) -> bool {
    sig.inputs.iter().any(|a| match a {
        FnArg::Receiver(r) => r.reference.is_none() && text_of(&r.ty) == "Self",
        FnArg::Typed(t) => text_of(&t.ty) == text_of(&i.self_ty),
    }) || ["& Self", "& mut Self", "Self ::", "Arc < Self >", "Rc < Self >", "Box < Self >"]
        .iter()
        .fold(decl.to_string(), |d, x| d.replace(x, ""))
        .contains("Self")
}

pub fn macro_text(m: &syn::ItemMacro) -> Option<String> {
    m.ident.as_ref()?;
    m.mac.path.is_ident("macro_rules").then_some(())?;
    let mut m = m.clone();
    m.attrs.retain(|a| a.path().is_ident("cfg"));
    Some(m.to_token_stream().to_string())
}

/// Attributes that do not rewrite the function they are placed on.
fn harmless(path: &str) -> bool {
    const OK: &[&str] = &[
        "doc", "allow", "warn", "deny", "expect", "forbid", "must_use", "cold", "test", "should_panic",
        "ignore", "track_caller", "deprecated", "test_case", "cfg", "path", "macro_use", "inline",
        "automatically_derived", "non_exhaustive",
    ];
    OK.contains(&path)
        || path == "test_case::test_case"
        || path.starts_with("clippy::")
        || path.starts_with("rustfmt::")
        || path.starts_with("diagnostic::")
        // Only adds checks next to the function.
        || path.rsplit("::").next() == Some("debug_handler")
}

fn is(a: &Attribute, names: &[&str]) -> bool {
    a.path().segments.last().is_some_and(|s| names.iter().any(|n| s.ident == n))
}

/// An attribute macro that turns the function into a plain test, such as
/// `#[tokio::test]`. The patch runs the same macro again.
fn is_test_macro(a: &Attribute) -> bool {
    a.path().segments.len() > 1 && is(a, &["test"])
}

/// `#[tokio::main]` and the like, which also only need to run again.
fn is_main_macro(a: &Attribute) -> bool {
    a.path().segments.len() > 1 && is(a, &["main"])
}

/// A macro that wraps the body of a test but keeps the signature. It is also
/// run again.
fn wraps_test(a: &Attribute) -> bool {
    is(a, &["serial", "parallel", "file_serial", "file_parallel"])
}

/// `#[rstest]` leaves the function as it is, apart from its attributes, and
/// generates tests that call it.
fn is_rstest(a: &Attribute) -> bool {
    is(a, &["rstest"])
}

/// `#[async_trait]` on an impl, which turns every `async fn` into a plain
/// function that returns a boxed future.
fn is_async_trait(a: &Attribute) -> bool {
    is(a, &["async_trait"])
}

fn check_attr(a: &Attribute) -> Result<(), String> {
    let path = path_text(a.path());
    let args = match &a.meta {
        Meta::List(l) => l.tokens.to_string(),
        _ => String::new(),
    };
    if path == "cfg_attr" {
        // Allow the common cases that only add documentation or lint levels.
        let rest = args.split_once(',').map_or("", |x| x.1).trim_start();
        let first: String = rest.chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
        let plain = ["doc", "allow", "warn", "deny", "expect", "ignore", "should_panic", "must_use"];
        if plain.contains(&&*first) && !rest.contains("track_caller") {
            return Ok(());
        }
    } else if path == "inline" && args.contains("always") {
        return Err("is always inlined into its callers".into());
    } else if harmless(&path) {
        return Ok(());
    }
    Err(format!("has the attribute `{path}`"))
}

fn path_text(p: &syn::Path) -> String {
    p.to_token_stream().to_string().replace(' ', "")
}

/// The new body of a function whose callers stay as they are.
/// With `check` the code is never run, and its symbol does not matter.
pub fn in_place(new: &Found, text: &str, check: bool) -> Result<Piece, String> {
    let sig = new.sig;
    let rstest = new.imp.is_none() && new.attrs.iter().any(is_rstest);
    // Attributes that belong to the macros handled here.
    let known = |a: &Attribute| {
        if rstest {
            is_rstest(a)
                || is_test_macro(a)
                || wraps_test(a)
                || is(a, &["case", "trace", "timeout"])
                // `#[case::name(..)]`
                || a.path().segments[0].ident == "case"
        } else {
            new.imp.is_none() && (is_test_macro(a) || is_main_macro(a) || wraps_test(a))
        }
    };
    let imp_attrs = new.imp.iter().flat_map(|i| &i.attrs).filter(|a| !is_async_trait(a));
    for a in new.attrs.iter().filter(|a| !known(a)).chain(new.ctx.attrs.iter().copied()).chain(imp_attrs) {
        check_attr(a)?;
    }
    let macros: Vec<_> =
        new.attrs.iter().filter(|a| !rstest && new.imp.is_none() && (is_test_macro(a) || is_main_macro(a) || wraps_test(a))).collect();
    let test_macro = macros.iter().any(|a| is_test_macro(a));
    let main_macro = macros.iter().any(|a| is_main_macro(a));
    if sig.asyncness.is_some() && !macros.is_empty() && !test_macro && !main_macro {
        return Err("is async and has a macro".into());
    }
    let boxed: Vec<_> = new.imp.iter().flat_map(|i| &i.attrs).filter(|a| is_async_trait(a)).collect();
    // `#[test]` on an async function must be an imported macro.
    if sig.asyncness.is_some() && !test_macro && !rstest && new.attrs.iter().any(|a| a.path().is_ident("test")) {
        return Err("is async and has an unknown `#[test]`".into());
    }
    let is_async = sig.asyncness.is_some() && !test_macro && !main_macro && boxed.is_empty();
    let mut on_args = sig.inputs.iter().flat_map(input_attrs).peekable();
    let strip_args = rstest && on_args.peek().is_some();
    if strip_args {
        if let Some(a) = on_args.find(|a| !is(a, &["case", "values", "from", "with", "default"])) {
            return Err(format!("has the attribute `{}` on an argument", path_text(a.path())));
        }
    } else if (is_async || !macros.is_empty()) && on_args.peek().is_some() {
        return Err("has attributes on its arguments".into());
    }
    if sig.constness.is_some() {
        return Err("is const and may have been evaluated at compile time".into());
    }
    if sig.variadic.is_some() {
        return Err("is variadic".into());
    }
    if !check && (has_type_params(&sig.generics) || new.imp.is_some_and(|i| has_type_params(&i.generics))) {
        return Err("is generic".into());
    }
    if mentions_impl_trait(sig) {
        return Err("has `impl Trait` in its signature".into());
    }
    no_includes(&text_of(new.block))?;

    let start = sig_start(sig);
    let id = sig.ident.span();
    let slice = |a: usize, b: usize| text.get(a..b).ok_or("has an unusual source layout".to_string());
    let end = new.block.span().byte_range().end;
    // The poll function of an `async fn` is exported in its place.
    let mut pre = LINTS.to_string();
    if !is_async && !check {
        pre.push_str("#[unsafe(export_name = \"__hot_@@\")] ");
    }
    for a in &macros {
        pre.push_str(&a.to_token_stream().to_string());
        pre.push(' ');
    }
    if new.attrs.iter().any(|a| a.path().is_ident("track_caller")) {
        pre.push_str("#[track_caller] ");
    }
    let first = start.byte_range().start;
    let quals = slice(first, id.byte_range().start)?;
    let mut rest = slice(id.byte_range().end, end)?.to_string();
    if strip_args {
        // From the last to the first, so that positions stay valid. Line
        // breaks stay as well.
        let spans: Vec<_> = sig.inputs.iter().flat_map(input_attrs).map(|a| a.span().byte_range()).collect();
        for r in spans.into_iter().rev() {
            let lines = "\n".repeat(slice(r.start, r.end)?.matches('\n').count());
            rest.replace_range(r.start - id.byte_range().end..r.end - id.byte_range().end, &lines);
        }
    }
    let code = match new.imp {
        None => {
            let extra = if is_async { format!(" {}", async_parts(sig, &sig.ident.to_string()).1) } else { String::new() };
            format!("{pre}pub {COLUMN}{quals}{}{rest}{extra}", sig.ident)
        }
        Some(i) => {
            // A method becomes the only method of a private trait, so that it
            // can be written outside the crate that defines the type.
            let Header { params, args, supertrait, ty, wher } = impl_header(i)?;
            let decl = declaration(sig, "__hot_fn_HOTNUM").replace("HOTNUM", "@@");
            let sized = if needs_size(sig, i, &decl) { "Sized +" } else { "" };
            let open = new.block.brace_token.span.open().byte_range().end;
            let (head, body) = (slice(id.byte_range().end, open)?, slice(open, end)?);
            // Inside of `impl Tr for A`, `Tr` is in scope without an import.
            let import = match &i.trait_ {
                Some((_, p, _)) if !body.trim_start().starts_with("#!") => {
                    let names: Vec<String> = p.segments.iter().map(|s| s.ident.to_string()).collect();
                    let lead = if p.leading_colon.is_some() { "::" } else { "" };
                    format!("{USE}{lead}{} as _;", names.join("::"))
                }
                _ => String::new(),
            };
            let (more_decl, more) =
                if is_async { async_parts(sig, "Self::__hot_fn_@@") } else { Default::default() };
            let boxed: String = boxed.iter().map(|a| a.to_token_stream().to_string() + " ").collect();
            format!(
                "{boxed}#[allow(unused)] pub trait __Hot@@{params}: {sized} {supertrait} {wher} {{ {decl} {more_decl} }} \
                 {boxed}impl{params} __Hot@@{args} for {ty} {wher} {{ {pre}{quals}__hot_fn_@@{COLUMN}{head}{import}{body} {more} }}"
            )
        }
    };
    Ok(Piece {
        name: sig.ident.to_string(),
        line: if new.imp.is_some() { id.end().line } else { start.start().line },
        column: if new.imp.is_some() { id.end().column } else { start.start().column },
        code,
        macros: new.ctx.macros.clone(),
        is_async,
        inputs: sig.inputs.len(),
        test_macro,
        nested: rstest,
        method: false,
        lints: own_lints(new.attrs),
    })
}

fn input_attrs(a: &FnArg) -> &[Attribute] {
    match a {
        FnArg::Receiver(r) => &r.attrs,
        FnArg::Typed(t) => &t.attrs,
    }
}

/// Declarations and definitions of the functions that replace the poll and
/// drop code of an `async fn`. Callers keep the future they were compiled for;
/// the new code only takes the arguments out of it (see `async_rt.rs`).
fn async_parts(sig: &Signature, call: &str) -> (String, String) {
    let out = match &sig.output {
        syn::ReturnType::Default => "()".to_string(),
        syn::ReturnType::Type(_, t) => t.to_token_stream().to_string(),
    };
    let params = if sig.generics.params.is_empty() { String::new() } else { sig.generics.to_token_stream().to_string() };
    let wher = sig.generics.where_clause.as_ref().map_or(String::new(), |w| w.to_token_stream().to_string());
    // The last argument takes no space. Its lifetime is the one that any left
    // out of the return type refers to.
    let poll = format!(
        "unsafe fn __hot_poll_@@{params}(o: *mut u8, c: *mut u8, _: ::core::marker::PhantomData<&()>) \
         -> ::core::task::Poll<{out}> {wher}"
    );
    let drop = format!("unsafe fn __hot_drop_@@{params}(o: *mut u8) {wher}");
    let args: String = (0..sig.inputs.len()).map(|i| format!("::core::ptr::read(o.add(@A{i}@) as *const _),")).collect();
    let make = format!("|o: *mut u8| unsafe {{ {call}({args}) }}");
    let (decl, vis) = if call.starts_with("Self::") { (format!("{poll}; {drop};"), "") } else { (String::new(), "pub ") };
    let def = format!(
        "#[allow(warnings)] #[unsafe(export_name = \"__hot_@@\")] {vis}{poll} {{ unsafe {{ crate::__hot_async::@POLL@(@@, @TAG@, o, c, {make}) }} }} \
         #[allow(warnings)] #[unsafe(export_name = \"__hot_@@d\")] {vis}{drop} {{ unsafe {{ crate::__hot_async::cancel(@@, @TAG@, o, {make}) }} }}"
    );
    (decl, def)
}

fn sig_start(s: &Signature) -> Span {
    if let Some(a) = &s.asyncness {
        a.span()
    } else if let Some(u) = &s.unsafety {
        u.span()
    } else if let Some(a) = &s.abi {
        a.extern_token.span()
    } else {
        s.fn_token.span()
    }
}

fn has_type_params(g: &syn::Generics) -> bool {
    g.params.iter().any(|p| !matches!(p, GenericParam::Lifetime(_)))
}

fn mentions_impl_trait(s: &Signature) -> bool {
    struct V(bool);
    impl<'a> syn::visit::Visit<'a> for V {
        fn visit_type_impl_trait(&mut self, _: &'a syn::TypeImplTrait) {
            self.0 = true;
        }
    }
    let mut v = V(false);
    syn::visit::visit_signature(&mut v, s);
    v.0
}

/// The signature as a trait item: patterns are not allowed there.
fn declaration(s: &Signature, name: &str) -> String {
    let mut s = s.clone();
    for a in &mut s.inputs {
        match a {
            FnArg::Receiver(r) => {
                r.attrs.clear();
                if r.reference.is_none() {
                    r.mutability = None;
                }
            }
            FnArg::Typed(t) => {
                t.attrs.clear();
                *t.pat = syn::parse_quote!(_);
            }
        }
    }
    s.constness = None;
    s.ident = quote::format_ident!("{name}");
    format!("{};", s.to_token_stream())
}

/// Stands for lint levels.
pub const LINTS: &str = "@LINTS@";

/// Stands for the `use` keyword, which needs another path in edition 2015.
pub const USE: &str = "@USE@";

struct Header {
    params: String,
    /// The same without bounds.
    args: String,
    supertrait: String,
    ty: String,
    wher: String,
}

/// The parts of an impl header. Lifetimes that were left out are given names,
/// and bounds that follow from `&'a T<'b>` are written out: the new trait
/// needs both.
fn impl_header(i: &syn::ItemImpl) -> Result<Header, String> {
    /// New lifetime names and implied bounds.
    struct Name(Vec<String>, BTreeSet<String>);
    impl Name {
        fn fresh(&mut self) -> syn::Lifetime {
            let n = format!("'__l{}", self.0.len());
            self.0.push(n.clone());
            syn::Lifetime::new(&n, Span::call_site())
        }
    }
    impl VisitMut for Name {
        fn visit_lifetime_mut(&mut self, l: &mut syn::Lifetime) {
            if l.ident == "_" {
                *l = self.fresh();
            }
        }
        fn visit_type_reference_mut(&mut self, r: &mut syn::TypeReference) {
            if r.lifetime.is_none() {
                r.lifetime = Some(self.fresh());
            }
            visit_mut::visit_type_reference_mut(self, r);
            struct Inner(BTreeSet<String>);
            impl<'a> syn::visit::Visit<'a> for Inner {
                fn visit_lifetime(&mut self, l: &'a syn::Lifetime) {
                    self.0.insert(l.to_string());
                }
                fn visit_type_bare_fn(&mut self, _: &'a syn::TypeBareFn) {}
                fn visit_type_trait_object(&mut self, _: &'a syn::TypeTraitObject) {}
            }
            let mut inner = Inner(BTreeSet::new());
            syn::visit::Visit::visit_type(&mut inner, &r.elem);
            let outer = r.lifetime.as_ref().unwrap().to_string();
            inner.0.remove(&outer);
            self.1.extend(inner.0.iter().map(|l| format!("{l}: {outer}")));
        }
        fn visit_type_bare_fn_mut(&mut self, _: &mut syn::TypeBareFn) {}
        fn visit_parenthesized_generic_arguments_mut(&mut self, _: &mut syn::ParenthesizedGenericArguments) {}
    }
    let mut n = Name(Vec::new(), BTreeSet::new());
    let mut ty = (*i.self_ty).clone();
    n.visit_type_mut(&mut ty);
    let sup = match &i.trait_ {
        None => String::new(),
        Some((Some(_), ..)) => return Err("is in a negative impl".into()),
        Some((None, p, _)) => {
            let mut p = p.clone();
            n.visit_path_mut(&mut p);
            p.to_token_stream().to_string()
        }
    };
    let list = |v: Vec<String>| if v.is_empty() { String::new() } else { format!("<{}>", v.join(", ")) };
    // Lifetimes come first.
    let is_lifetime = |p: &&GenericParam| matches!(p, GenericParam::Lifetime(_));
    let sorted = || i.generics.params.iter().filter(is_lifetime);
    let others = || i.generics.params.iter().filter(|p| !is_lifetime(p));
    let args = list(
        sorted().map(|p| if let GenericParam::Lifetime(l) = p { l.lifetime.to_string() } else { unreachable!() })
            .chain(n.0.iter().cloned())
            .chain(others().map(|p| match p {
                GenericParam::Type(t) => t.ident.to_string(),
                GenericParam::Const(c) => c.ident.to_string(),
                GenericParam::Lifetime(_) => unreachable!(),
            }))
            .collect(),
    );
    let params = list(sorted().map(text_of).chain(n.0).chain(others().map(text_of)).collect());
    let mut bounds: Vec<String> = n.1.into_iter().collect();
    if let Some(w) = &i.generics.where_clause {
        bounds.extend(w.predicates.iter().map(|p| p.to_token_stream().to_string()));
    }
    let wher = if bounds.is_empty() { String::new() } else { format!("where {}", bounds.join(", ")) };
    Ok(Header { params, args, supertrait: sup, ty: ty.to_token_stream().to_string(), wher })
}

/// What a patch crate must repeat from the root of the crate it extends.
#[derive(Default, Debug)]
pub struct RootInfo {
    pub attrs: Vec<String>,
    pub items: Vec<String>,
    /// Modules declared with `#[macro_use]`, whose macros are visible everywhere.
    pub macro_mods: BTreeSet<String>,
    /// Names of macros that can also be imported by their path.
    pub exported: BTreeSet<String>,
}

pub fn root_info(text: &str, host: &str) -> RootInfo {
    let mut r = RootInfo::default();
    let Ok(f) = syn::parse_file(text) else { return r };
    for a in &f.attrs {
        let p = path_text(a.path());
        if ["feature", "recursion_limit", "type_length_limit", "no_std"].contains(&&*p)
            || (p == "cfg_attr" && a.to_token_stream().to_string().contains("feature ("))
        {
            r.attrs.push(a.to_token_stream().to_string());
        }
    }
    for i in f.items {
        match i {
            Item::ExternCrate(mut e) => {
                e.vis = syn::Visibility::Inherited;
                if e.ident == "self" {
                    e.ident = quote::format_ident!("{host}");
                }
                r.items.push(e.to_token_stream().to_string());
            }
            Item::Macro(m) => r.items.extend(shared_macro(&m)),
            Item::Mod(m) if m.attrs.iter().any(|a| a.path().is_ident("macro_use")) => match &m.content {
                Some((_, v)) => {
                    for i in v {
                        if let Item::Macro(m) = i {
                            r.items.extend(shared_macro(m));
                        }
                    }
                }
                None => {
                    r.macro_mods.insert(m.ident.to_string());
                }
            },
            _ => {}
        }
    }
    r
}

impl RootInfo {
    pub fn find_exported(&mut self) {
        for i in self.items.iter().filter(|i| i.starts_with("# [macro_export")) {
            if let Some(n) = syn::parse_str::<syn::ItemMacro>(i).ok().and_then(|m| m.ident) {
                self.exported.insert(n.to_string());
            }
        }
    }
}

/// The macros in the file `dir/name.rs` or `dir/name/mod.rs`, and in the
/// `#[macro_use]` modules inside of it.
pub fn file_macros(dir: &Path, name: &str, known: &dyn Fn(&Path) -> bool) -> std::io::Result<Vec<String>> {
    fn collect(items: &[Item], dir: &Path, known: &dyn Fn(&Path) -> bool, out: &mut Vec<String>) -> std::io::Result<()> {
        for i in items {
            match i {
                Item::Macro(m) => out.extend(shared_macro(m)),
                Item::Mod(m) if m.attrs.iter().any(|a| a.path().is_ident("macro_use")) => {
                    let name = m.ident.to_string();
                    match &m.content {
                        Some((_, v)) => collect(v, &dir.join(name), known, out)?,
                        None => out.extend(file_macros(dir, &name, known)?),
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    let files = [dir.join(format!("{name}.rs")), dir.join(name).join("mod.rs")];
    if let Some(p) = files.iter().find(|p| known(p)) {
        if let Ok(f) = syn::parse_file(&std::fs::read_to_string(p)?) {
            collect(&f.items, &dir.join(name), known, &mut out)?;
        }
    }
    Ok(out)
}

/// Like `macro_text`, for one that may also be imported by its path. Both ways
/// have to lead to the same macro.
fn shared_macro(m: &syn::ItemMacro) -> Option<String> {
    let export = m.attrs.iter().find(|a| a.path().is_ident("macro_export"));
    Some(format!("{} {}", export.map(|a| a.to_token_stream().to_string()).unwrap_or_default(), macro_text(m)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn src(s: &str) -> Source {
        Source::parse(s.into()).unwrap()
    }
    fn changes(a: &str, b: &str) -> Vec<Change> {
        let mut v = diff(&src(a), &src(b)).unwrap().changes;
        for c in &mut v {
            if let Kind::Added(p) | Kind::Replaced { new: Some(p), .. } = &mut c.kind {
                assert_eq!(p.code.matches(COLUMN).count(), 1);
                p.code = p.code.replace(COLUMN, "");
            }
        }
        v
    }
    fn bodies_or(a: &str, b: &str) -> Result<Vec<(Pos, Piece)>, String> {
        let (a, b) = (src(a), src(b));
        let fns = functions(&a, &b);
        diff(&a, &b)?
            .changes
            .iter()
            .map(|c| match &c.kind {
                Kind::Edited { old } => Ok((*old, in_place(&fns[old].1, &b.text, false)?)),
                k => Err(format!("{k:?}")),
            })
            .collect()
    }
    fn bodies(a: &str, b: &str) -> Vec<Piece> {
        let v = bodies_or(a, b).unwrap();
        assert!(!v.is_empty());
        v.into_iter().map(|(_, p)| Piece { code: p.code.replace(COLUMN, ""), ..p }).collect()
    }
    fn refused(a: &str, b: &str) -> String {
        bodies_or(a, b).unwrap_err()
    }
    fn rebuilt(a: &str, b: &str) -> String {
        diff(&src(a), &src(b)).err().unwrap_or_else(|| panic!("not rebuilt: {b}"))
    }

    #[test]
    fn body_edit_keeps_its_line() {
        let v = bodies("fn a() {}\n\nfn b() -> u8 { 1 }", "fn a() {}\n\n\n/// hi\nfn b() -> u8 { 2 }");
        assert_eq!((v.len(), v[0].line), (1, 5));
        assert!(v[0].code.ends_with("pub fn b() -> u8 { 2 }"), "{}", v[0].code);
    }

    #[test]
    fn comments_and_formatting_are_no_change() {
        assert!(changes("fn a() { 1; }", "// x\nfn a() {\n 1; // y\n}").is_empty());
        assert!(changes("/// a\n#[derive(Debug)] struct A;", "/// b\n#[derive(Debug)] pub struct A;").is_empty());
        rebuilt("/// a\n#[derive(Parser)] struct A;", "/// b\n#[derive(Parser)] struct A;");
    }

    #[test]
    fn some_changes_rebuild() {
        for (a, b) in [
            ("struct A { x: u8 }", "struct A { x: u16 }"),
            ("trait T { fn f() { 1; } }", "trait T { fn f() { 2; } }"),
            ("mac! { fn f() { 1; } }", "mac! { fn f() { 2; } }"),
            ("impl T for A { fn f(&self) {} }", "impl T for A { fn f(&self) {} fn g(&self) {} }"),
            ("impl T for A { fn f(&self) {} }", "impl T for A { fn f(&mut self) {} }"),
            ("impl T for A { fn f(&self) {} }", ""),
            ("struct A;", "struct A; impl Drop for A { fn drop(&mut self) {} }"),
            ("impl A { const X: u8 = 1; }", "impl A { const X: u8 = 2; }"),
            ("macro_rules! m { () => {} }", "macro_rules! m { () => { 1 } }"),
            // The meaning of unchanged code changes.
            ("use a::X; fn f(x: X) {}", "use b::X; fn f(x: X) {}"),
            ("fn f() -> Result<()> { g() }", "fn f() -> Result<()> { g() } type Result<T> = Option<T>;"),
            ("use super::*; fn f() { g() }", "use super::*; fn f() { g() } fn g() {}"),
            ("use a::X; fn f() { X; }", "fn f() { X; 1; }"),
            ("", "#[unsafe(no_mangle)] fn f() {}"),
            ("", "#[cfg_attr(x, unsafe(no_mangle))] fn f() {}"),
            ("", "#[proc_macro_derive(X)] pub fn f() {}"),
        ] {
            rebuilt(a, b);
        }
    }

    #[test]
    fn new_and_changed_items() {
        let show = |a: &str, b: &str| -> Vec<String> {
            changes(a, b)
                .iter()
                .map(|c| {
                    let k = match &c.kind {
                        Kind::Edited { .. } => "edited",
                        Kind::Replaced { new: Some(_), .. } => "replaced",
                        Kind::Replaced { new: None, .. } => "removed",
                        Kind::Added(_) => "added",
                        Kind::TestsRemoved => "no tests",
                    };
                    format!("{k} {}{}", c.name, if c.is_test { "!" } else { "" })
                })
                .collect()
        };
        assert_eq!(show("fn a() {}", "fn a() {} #[test] fn b() {}"), ["added b!"]);
        // Has "used" in it, which is an attribute that forces a rebuild.
        assert_eq!(show("", "#[tokio::test(start_paused = true)] async fn b() {}"), ["added b!"]);
        assert_eq!(show("", "/// Can be used once.\nfn b() {}"), ["added b"]);
        assert_eq!(show("fn a(x: u8) {}", "fn a(x: u16) {}"), ["replaced a"]);
        assert_eq!(show("fn a(x: u8) {}", "pub fn a(y: u8) {}"), ["edited a"]);
        assert_eq!(show("fn a() {}", "fn b() {}"), ["added b", "removed a"]);
        assert_eq!(show("const A: u8 = 1;", "const A: u8 = 2;"), ["replaced A"]);
        assert_eq!(show("struct A;", "struct A; impl A { fn f(&self) {} }"), ["added f"]);
        assert_eq!(show("", "struct A; impl A { fn f(&self) {} }"), ["added A", "added "]);
        assert_eq!(show("struct A;", "struct A; impl T for A { fn f(&self) {} }"), ["added "]);
        assert_eq!(show("#[cfg(test)] mod t { fn a() {} }", ""), ["no tests t!"]);
        assert_eq!(show("mod t { fn a() {} }", "mod t { fn a() {} fn b() {} }"), ["added b"]);
        let d = diff(&src("use a::X;"), &src("use a::{X, y::{self, Z as W}};")).unwrap();
        let v: Vec<String> = d.uses.iter().map(|u| u.1.code()).collect();
        assert_eq!(v, [" use a::y;", " use a::y::Z as W;"]);
    }

    #[test]
    fn copies_parse() {
        let old = "struct A<T>(T);";
        let new = format!("{old} impl<T: Fn(u8, u8) -> u8, const N: usize> A<[T; N]> {{ #[inline] pub const fn f<U>(self, mut u: U) -> impl Sized {{ 1 }} }}");
        let c = changes(old, &new);
        let Kind::Added(p) = &c[0].kind else { panic!() };
        assert!(p.method && p.code.contains("__HotM@@<T, N> for A < [T ; N] >"), "{}", p.code);
        syn::parse_file(&p.code.replace(LINTS, "").replace("@@", "0")).unwrap();
        let c = changes("pub(crate) const A: u8 = 1; static B: u8 = 1;", "pub(crate) const A: u8 = 2; static B: u8 = 2;");
        let code: Vec<_> = c.iter().map(|c| if let Kind::Replaced { new: Some(p), .. } = &c.kind { &*p.code } else { "" }).collect();
        assert_eq!(code, ["pub const A: u8 = 2;", "pub static B: u8 = 2;"]);
    }

    #[test]
    fn modules_only_for_tests() {
        let s = src("mod a { #[cfg(test)] mod t { mod u {} } mod v {} } #[cfg(all(test, x))] mod w {}");
        let is = |m: &str| s.is_test_module(&m.split(' ').map(String::from).collect::<Vec<_>>());
        assert!(is("a t") && is("a t u"));
        assert!(!is("a") && !is("a v") && !is("w") && !is("nothing"));
    }

    #[test]
    fn repeated_items_and_imports_rebuild() {
        for (old, new) in [
            ("use a::B;", "use a::B; use a::B;"),
            ("use a::B;", "use a::B; use c::D as B;"),
            ("m!(x, 1);", "m!(x, 1); m!(x, 1);"),
            ("fn a() {}", "fn a() {} fn a() {}"),
            ("mod t { use super::*; }", "mod t { }"),
        ] {
            assert!(diff(&src(old), &src(new)).is_err(), "{new}");
        }
        assert_eq!(diff(&src("use a::B; pub use a::C; pub(crate) use a::D;"), &src("")).unwrap().gone.len(), 3);
    }

    #[test]
    fn risky_functions_rebuild() {
        for f in [
            "fn a<T>() { @; }",
            "const fn a() { @; }",
            "#[test] async fn a() { @; }",
            "async fn a<T>() { @; }",
            "async fn a() -> impl Sized { @; }",
            "async fn a(#[cfg(x)] b: u8) { @; }",
            "#[instrument] async fn a() { @; }",
            "fn a() -> impl Sized { @; }",
            "fn a(x: impl Sized) { @; }",
            "#[inline(always)] fn a() { @; }",
            "#[instrument] fn a() { @; }",
            "impl<T> A<T> { fn a() { @; } }",
            "#[automock] impl A { fn a() { @; } }",
            "#[mockall] mod m { fn a() { @; } }",
            "#[cfg_attr(x, instrument)] fn a() { @; }",
            "fn a() { @; include_str!(\"x\"); }",
        ] {
            refused(&f.replace('@', "1"), &f.replace('@', "2"));
        }
    }

    #[test]
    fn async_functions_get_poll_and_drop() {
        for f in ["async fn f<'a>(x: &'a str, (a, b): P) -> &'a str { @ }", "impl A<'_> { pub async fn f(&self, x: u8) -> &str { @ } }"] {
            let v = bodies(&f.replace('@', "1;"), &f.replace('@', "2;"));
            assert!(v[0].is_async && v[0].inputs == 2 && !v[0].test_macro);
            let c = v[0].code.replace("@A0@", "0").replace("@A1@", "8").replace("@TAG@", "(0, 1)").replace("@POLL@", "poll");
            syn::parse_file(&c.replace(LINTS, "").replace("@@", "0")).unwrap();
        }
    }

    #[test]
    fn test_macros_run_again() {
        let v = bodies("#[tokio::test(start_paused = true)]\nasync fn f() { 1; }", "#[tokio::test(start_paused = true)]\nasync fn f() { 2; }");
        assert!(v[0].test_macro && !v[0].is_async && v[0].line == 2);
        assert!(v[0].code.contains("start_paused = true"), "{}", v[0].code);
    }

    #[test]
    fn rstest_attributes_go_away() {
        let f = |n: u8| format!("#[rstest]\n#[case::a(1)]\n#[tokio::test]\nasync fn f(\n    #[case]\n    x: u8,\n    #[values(1, 2)] y: u8,\n) {{ {n}; }}");
        let v = bodies(&f(1), &f(2));
        assert!(v[0].is_async && v[0].nested && v[0].inputs == 2 && !v[0].test_macro && v[0].line == 4);
        assert!(!v[0].code.contains("case") && !v[0].code.contains("values"), "{}", v[0].code);
        assert!(v[0].code.contains("x: u8,\n     y: u8,\n) { 2; }"), "{}", v[0].code);
        let g = f(1).replace("[case]", "[future]");
        refused(&g, &g.replace("1; }", "2; }"));
    }

    #[test]
    fn async_trait_runs_again() {
        let v = bodies(
            "#[async_trait::async_trait(?Send)] impl T for A { async fn f(&self) { 1; } }",
            "#[async_trait::async_trait(?Send)] impl T for A { async fn f(&self) { 2; } }",
        );
        assert!(!v[0].is_async && v[0].code.matches("(? Send)").count() == 2, "{}", v[0].code);
        syn::parse_file(&v[0].code.replace(LINTS, "").replace(USE, "use ").replace("@@", "0")).unwrap();
    }

    #[test]
    fn serial_runs_again() {
        let v = bodies("#[test] #[serial(a)] fn f() { 1; }", "#[test] #[serial(a)] fn f() { 2; }");
        assert!(v[0].code.contains("# [serial (a)]"), "{}", v[0].code);
    }

    #[test]
    fn methods_become_traits() {
        let v = bodies(
            "impl Tr<'_> for A<'_> { fn f(&self, (a, b): P, mut c: u8) { 1; } }",
            "impl Tr<'_> for A<'_> { fn f(&self, (a, b): P, mut c: u8) { 2; } }",
        );
        let c = &v[0].code;
        assert!(c.contains("impl<'__l0, '__l1> __Hot@@<'__l0, '__l1> for A < '__l0 >"), "{c}");
        assert!(c.contains(":  Tr < '__l1 >"), "{c}");
        assert!(c.contains("{@USE@Tr as _; 2; }"), "{c}");
        syn::parse_file(&c.replace(LINTS, "").replace(USE, "use ").replace("@@", "0")).unwrap();
    }

    #[test]
    fn implied_lifetime_bounds_are_written_out() {
        let v = bodies(
            "impl<'a> From<&'a B<'_>> for A<'a> { fn from(b: &'a B) -> Self { 1; } }",
            "impl<'a> From<&'a B<'_>> for A<'a> { fn from(b: &'a B) -> Self { 2; } }",
        );
        assert_eq!(v[0].code.matches("where '__l0: 'a").count(), 2, "{}", v[0].code);
    }

    #[test]
    fn earlier_macros_are_carried() {
        let v = bodies(
            "macro_rules! m { () => { 1 } } mod t { fn a() { 1; } }",
            "macro_rules! m { () => { 1 } } mod t { fn a() { m!(); } }",
        );
        assert_eq!(v[0].macros.len(), 1);
    }
}
