use app::*;
mod common;
#[test]
fn i_run() { assert_eq!(run(1), "<2,2> 4 1"); common::check(big(&[1, 2]), 2); }
#[test]
fn i_deep() { assert_eq!(deep::d(), 5); }
#[allow(unused_imports)]
use deep::five;
