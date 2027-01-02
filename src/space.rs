//! Keeps the build folder from growing without an end. Cargo never removes
//! anything from it, and each set of options adds its own builds.
use crate::patch::Recorded;
use crate::session::Session;
use anyhow::Result;
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const LIMIT_GB: f64 = 15.0;

/// What would be free without a folder. A file with several names counts when
/// its last one goes.
#[derive(Default)]
struct Disk {
    /// For each file: its size and how many names it has in the build folder.
    files: BTreeMap<(u64, u64), (u64, usize)>,
    total: u64,
}

fn walk(dir: &Path, f: &mut impl FnMut(&std::fs::Metadata)) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let Ok(m) = e.metadata() else { continue };
        if m.is_dir() {
            walk(&e.path(), f);
        } else {
            f(&m);
        }
    }
}

impl Disk {
    fn of(dir: &Path) -> Disk {
        let mut d = Disk::default();
        walk(dir, &mut |m| {
            let file = d.files.entry((m.dev(), m.ino())).or_insert((m.blocks() * 512, 0));
            if file.1 == 0 {
                d.total += file.0;
            }
            file.1 += 1;
        });
        d
    }
    fn remove(&mut self, dir: &Path) {
        walk(dir, &mut |m| {
            if let Some(file) = self.files.get_mut(&(m.dev(), m.ino())) {
                file.1 = file.1.saturating_sub(1);
                if file.1 == 0 {
                    self.total -= file.0;
                    file.0 = 0;
                }
            }
        });
        let _ = std::fs::remove_dir_all(dir);
    }
}

fn age(p: &Path) -> Option<SystemTime> {
    std::fs::metadata(p).ok()?.modified().ok()
}

fn folders(dir: &Path) -> impl Iterator<Item = PathBuf> {
    let all = std::fs::read_dir(dir).into_iter().flatten().flatten();
    all.filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).map(|e| e.path())
}

/// Removes what was not used for the longest time until the build folder is
/// below the limit. `own` is the session that was just built.
pub fn clean(target: &Path, own: &str) -> Result<()> {
    let limit = match std::env::var("FASTER_MAX_GB") {
        Ok(v) => match v.trim().parse::<f64>() {
            Ok(n) if n > 0.0 => n,
            Ok(_) => return Ok(()),
            Err(_) => {
                eprintln!("faster: FASTER_MAX_GB is not a number: {v}");
                return Ok(());
            }
        },
        Err(_) => LIMIT_GB,
    };
    let limit = (limit * 1e9) as u64;
    let mut disk = Disk::of(target);
    let before = disk.total;
    if before <= limit {
        return Ok(());
    }
    let dir = target.join(".faster");
    let mut sessions: BTreeMap<String, (SystemTime, BTreeSet<String>)> = BTreeMap::new();
    for e in std::fs::read_dir(dir.join("sessions"))?.flatten() {
        let p = e.path();
        let s: Option<Session> = std::fs::read(&p).ok().and_then(|b| serde_json::from_slice(&b).ok());
        let crates = s.map(|s| s.crates.into_iter().map(|c| c.id).collect()).unwrap_or_default();
        let name = p.file_stem().unwrap_or_default().to_string_lossy().into_owned();
        sessions.insert(name, (age(&p).unwrap_or(SystemTime::UNIX_EPOCH), crates));
    }
    let used = sessions.get(own).map(|s| s.1.clone()).unwrap_or_default();

    // Only the next full build is slower without these.
    let mut caches: Vec<(SystemTime, PathBuf)> = Vec::new();
    for dir in folders(target).chain(folders(target).flat_map(|d| folders(&d).collect::<Vec<_>>())) {
        for d in folders(&dir.join("incremental")) {
            let name = d.file_name().unwrap_or_default().to_string_lossy().into_owned();
            if !used.iter().any(|id| name.starts_with(&**id)) {
                caches.push((age(&d).unwrap_or(SystemTime::UNIX_EPOCH), d));
            }
        }
    }
    caches.sort();
    for (_, d) in caches {
        if disk.total <= limit {
            break;
        }
        disk.remove(&d);
    }

    let mut others: Vec<(SystemTime, String)> =
        sessions.iter().filter(|(k, _)| *k != own).map(|(k, s)| (s.0, k.clone())).collect();
    others.sort();
    let mut gone = 0;
    for (_, key) in others {
        if disk.total <= limit {
            break;
        }
        // Without its session nothing else of it is used.
        std::fs::remove_file(dir.join("sessions").join(format!("{key}.json")))?;
        for part in ["keep", "base", "patch"] {
            disk.remove(&dir.join(part).join(&key));
        }
        gone += 1;
        let (_, crates) = sessions.remove(&key).unwrap_or((SystemTime::UNIX_EPOCH, BTreeSet::new()));
        for id in crates.iter().filter(|id| !sessions.values().any(|s| s.1.contains(*id))) {
            let store = dir.join("store").join(id);
            let Ok(r) = Recorded::load(&store) else { continue };
            // Each build has a folder of its own, which also tells cargo that it
            // is there. In older layouts they share one.
            let out = r.cwd.join(&r.out_dir);
            if let Some(build) = out.parent().filter(|b| out.ends_with("out") && b.starts_with(target)) {
                disk.remove(build);
                disk.remove(&store);
            }
        }
    }
    if disk.total < before {
        let gb = |n: u64| n as f64 / 1e9;
        let s = match gone {
            0 => String::new(),
            1 => ", with the builds of 1 other set of options".into(),
            n => format!(", with the builds of {n} other sets of options"),
        };
        eprintln!("faster: removed {:.1} GB of old build files{s}; {:.1} GB left (FASTER_MAX_GB sets the limit)", gb(before - disk.total), gb(disk.total));
    }
    Ok(())
}
