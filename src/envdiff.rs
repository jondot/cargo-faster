//! Records the environment cargo adds for a child, without storing the user's
//! own variables on disk (only hashes of those).
use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};

#[allow(dead_code)]
pub const VAR: &str = "FASTER_ENV_BASE";

fn hash(s: &str) -> u64 {
    let mut h = std::hash::DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

#[allow(dead_code)]
pub fn snapshot() -> BTreeMap<String, u64> {
    std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, hash(&v.into_string().ok()?))))
        .collect()
}

/// Variables that differ from the snapshot file named by `FASTER_ENV_BASE`.
#[allow(dead_code)]
pub fn changed() -> BTreeMap<String, String> {
    // Without a baseline nothing is recorded, so that the user's own variables
    // (which may hold credentials) can never end up on disk.
    let Some(base) = std::env::var_os(VAR)
        .and_then(|p| std::fs::read(p).ok())
        .and_then(|b| serde_json::from_slice::<BTreeMap<String, u64>>(&b).ok())
    else {
        return BTreeMap::new();
    };
    std::env::vars()
        .filter(|(k, v)| base.get(k) != Some(&hash(v)))
        .filter(|(k, _)| !k.starts_with("FASTER_") && !k.starts_with("RUSTC_WORKSPACE") && !k.ends_with("_RUNNER") && !k.contains("MAKEFLAGS"))
        .collect()
}
