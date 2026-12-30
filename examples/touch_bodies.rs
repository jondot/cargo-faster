//! Stress test helper: adds a statement that does nothing to every function
//! that `cargo faster` claims it can patch. Async functions get one more `.await`. Usage:
//!   touch_bodies <store dir> <crate root dir> <file>...
#[path = "../src/diff.rs"]
#[allow(dead_code)]
mod diff;
use std::collections::HashMap;
use syn::visit::{self, Visit};

#[derive(Default)]
struct Fns(Vec<(usize, usize, usize, bool)>); // line, column, offset after `{`, async
impl Fns {
    fn add(&mut self, s: &syn::Signature, b: &syn::Block) {
        let p = s.ident.span().start();
        self.0.push((p.line, p.column, b.brace_token.span.open().byte_range().end, s.asyncness.is_some()));
    }
}
impl<'a> Visit<'a> for Fns {
    fn visit_item_fn(&mut self, f: &'a syn::ItemFn) {
        self.add(&f.sig, &f.block);
    }
    fn visit_impl_item_fn(&mut self, f: &'a syn::ImplItemFn) {
        self.add(&f.sig, &f.block);
        visit::visit_impl_item_fn(self, f);
    }
}

fn text(is_async: bool) -> &'static str {
    if is_async { " ::std::future::ready(()).await;" } else { " ();" }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let (store, root) = (args.next().unwrap(), args.next().unwrap());
    let mut flags: HashMap<(String, usize, usize), (String, bool)> = HashMap::new();
    for d in std::fs::read_dir(store).unwrap().flatten() {
        for l in std::fs::read_to_string(d.path().join("fns.tsv")).unwrap_or_default().lines() {
            let f: Vec<&str> = l.split('\t').collect();
            if f[4].contains('s') {
                continue; // a constant or static
            }
            let e = flags.entry((f[0].into(), f[1].parse().unwrap(), f[2].parse().unwrap())).or_default();
            e.0.push_str(f[4]);
            e.1 |= !f[6].is_empty();
        }
    }
    let (mut all, mut touched, mut touched_async, mut why) = (0, 0, 0, HashMap::<String, usize>::new());
    for path in args {
        let old = std::fs::read_to_string(&path).unwrap();
        let Ok(ast) = syn::parse_file(&old) else { continue };
        let rel = path.strip_prefix(&root).unwrap().trim_start_matches('/').to_string();
        let mut fns = Fns::default();
        fns.visit_file(&ast);
        let mut at = Vec::new();
        for (line, col, off, is_async) in fns.0 {
            let Some((f, future)) = flags.get(&(rel.clone(), line, col)) else { continue };
            all += 1;
            if f.contains(['g', 'c', 'i']) {
                *why.entry(format!("flag {f}")).or_default() += 1;
                continue;
            }
            at.push((line, col, off, is_async, *future));
        }
        let mut new = old.clone();
        for (_, _, off, is_async, _) in at.iter().rev() {
            new.insert_str(*off, text(*is_async));
        }
        let (Some(a), Some(b)) = (diff::Source::parse(old.clone()), diff::Source::parse(new)) else { continue };
        let mut good = std::collections::HashSet::new();
        for (pos, (_, f)) in &diff::functions(&a, &b) {
            match diff::in_place(f, &b.text, false) {
                Ok(p) => _ = good.insert((*pos, p.is_async)),
                Err(w) => *why.entry(w).or_default() += 1,
            }
        }
        let at: Vec<_> = at.iter().filter(|a| good.contains(&((a.0, a.1), false)) || a.4 && good.contains(&((a.0, a.1), true))).map(|a| (a.2, a.3)).collect();
        touched += at.len();
        touched_async += at.iter().filter(|a| a.1).count();
        let mut new = old.clone();
        for (off, is_async) in at.iter().rev() {
            new.insert_str(*off, text(*is_async));
        }
        if !at.is_empty() {
            std::fs::write(&path, new).unwrap();
        }
    }
    println!("touched {touched} of {all} compiled functions, {touched_async} of them async");
    let mut why: Vec<_> = why.into_iter().collect();
    why.sort_by_key(|x| std::cmp::Reverse(x.1));
    for (w, n) in why.iter().take(12) {
        println!("{n:6} {w}");
    }
}
