//! `cargo faster watch`: does it again whenever a file is saved.
use crate::{SYSROOT, session::{show, stat}};
use anyhow::{Context, Result, ensure};
use std::collections::BTreeMap;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicI32, Ordering::Relaxed};
use std::time::{Duration, Instant};

const WATCHED: &[&str] =
    &["rs", "toml", "yaml", "yml", "html", "hbs", "tera", "jinja", "j2", "sql", "graphql", "proto", "ftl", "css", "js"];
const POLL: Duration = Duration::from_millis(100);

type Files = BTreeMap<PathBuf, Option<(i64, u64)>>;

fn scan(dir: &Path, out: &mut Files) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let (p, name) = (e.path(), e.file_name());
        let name = name.to_string_lossy();
        if e.file_type().is_ok_and(|t| t.is_dir()) {
            // A target directory of any name is marked by cargo.
            if !name.starts_with('.') && name != "node_modules" && !p.join("CACHEDIR.TAG").exists() {
                scan(&p, out);
            }
        } else if p.extension().is_some_and(|x| WATCHED.iter().any(|w| x == *w)) {
            let s = stat(&p);
            out.insert(p, s);
        }
    }
}

static SIGNAL: AtomicI32 = AtomicI32::new(0);
extern "C" fn on_signal(n: i32) {
    SIGNAL.store(n, Relaxed);
}

/// Stops the command and everything that it started.
fn stop(c: &mut Child, signal: i32) {
    let group = -(c.id() as i32);
    let began = Instant::now();
    // SAFETY: only sends signals, to the group made for this child.
    unsafe { libc::kill(group, signal) };
    while matches!(c.try_wait(), Ok(None)) && began.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(5));
    }
    unsafe { libc::kill(group, libc::SIGKILL) };
    let _ = c.wait();
}

pub fn watch(mut args: Vec<String>) -> Result<i32> {
    if !args.first().is_some_and(|a| ["check", "c", "test", "t", "run", "r"].contains(&&**a)) {
        args.insert(0, "test".into());
    }
    let out = Command::new(format!("{SYSROOT}/bin/cargo"))
        .args(["locate-project", "--workspace", "--message-format=plain"])
        .stderr(Stdio::inherit())
        .output()?;
    ensure!(out.status.success(), "no cargo project here");
    let root = PathBuf::from(String::from_utf8(out.stdout)?.trim());
    let root = root.parent().context("no workspace directory")?;
    let scan = || {
        let mut f = Files::new();
        scan(root, &mut f);
        f
    };
    // SAFETY: the handler only stores a number.
    unsafe {
        libc::signal(libc::SIGINT, on_signal as extern "C" fn(i32) as usize);
        libc::signal(libc::SIGTERM, on_signal as extern "C" fn(i32) as usize);
    }
    let mut seen = scan();
    loop {
        let mut child = Command::new(std::env::current_exe()?).args(&args).stdin(Stdio::null()).process_group(0).spawn()?;
        let mut running = true;
        loop {
            std::thread::sleep(POLL);
            let signal = SIGNAL.load(Relaxed);
            if signal != 0 {
                stop(&mut child, signal);
                return Ok(128 + signal);
            }
            if running && let Some(st) = child.try_wait()? {
                running = false;
                let how = if st.success() { "done".to_string() } else { format!("ended with {st}") };
                eprintln!("faster: {how}; waiting for changes");
            }
            let mut now = scan();
            if now == seen {
                continue;
            }
            // Editors and tools may still be writing.
            loop {
                std::thread::sleep(Duration::from_millis(30));
                let next = scan();
                if next == now {
                    break;
                }
                now = next;
            }
            let file = now.iter().find(|(p, s)| seen.get(*p) != Some(s)).map(|x| x.0).or_else(|| seen.keys().find(|p| !now.contains_key(*p)));
            if let Some(f) = file {
                eprintln!("\nfaster: {} changed", show(f));
            }
            seen = now;
            break;
        }
        stop(&mut child, libc::SIGTERM);
    }
}
