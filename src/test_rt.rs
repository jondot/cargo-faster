//! A part of patches that add or remove tests. The entry point takes the place
//! of `test::test_main_env_args`, which the program calls with its own tests.
extern crate std;
extern crate test;
use std::process::ExitCode;
use std::vec::Vec;
use test::TestDescAndFn;

static mut OLD: &[&TestDescAndFn] = &[];
static mut RESULT: ExitCode = ExitCode::SUCCESS;

#[unsafe(no_mangle)]
pub fn __hot_tests_entry(old: &[&TestDescAndFn]) -> ExitCode {
    // Only the main thread gets here, once.
    unsafe {
        OLD = std::mem::transmute(old);
        crate::__hot_harness();
        RESULT
    }
}

/// Called by the harness that the compiler generates for the patch.
pub fn run(new: &[&TestDescAndFn]) {
    let gone: &[&str] = &["GONE"];
    let is_gone = |n: &str| {
        gone.iter().any(|g| n == *g || n.strip_prefix(*g).is_some_and(|r| r.starts_with("::")))
            || new.iter().any(|t| t.desc.name.as_slice() == n)
    };
    let mut all: Vec<&TestDescAndFn> = unsafe { OLD }.iter().copied().filter(|t| !is_gone(t.desc.name.as_slice())).collect();
    all.extend(new);
    all.sort_by(|a, b| a.desc.name.as_slice().cmp(b.desc.name.as_slice()));
    let args: Vec<std::string::String> = std::env::args().collect();
    unsafe { RESULT = test::test_main(&args, &all) };
}
