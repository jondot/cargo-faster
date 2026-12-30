//! Imports whose names Rust itself also has.
use core_lib::same as assert_eq;
use marks::test_case;

#[test_case(2)]
fn doubled(x: i32) { assert_eq!(core_lib::quad(x), 8); }
