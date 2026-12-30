use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
pub struct Wide { pub x: i32 }
pub struct Money(pub i32);
impl std::ops::Add for Money {
    type Output = Money;
    fn add(self, o: Money) -> Money { Money(self.0 + o.0) }
}
pub static DROPS: AtomicUsize = AtomicUsize::new(0);
pub struct Guard;
impl Drop for Guard {
    fn drop(&mut self) { DROPS.fetch_add(1, SeqCst); }
}
impl std::fmt::Display for Money {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result { write!(f, "${}", self.0) }
}
impl PartialEq for Money {
    fn eq(&self, o: &Money) -> bool { self.0 == o.0 }
}
impl From<i32> for Money {
    fn from(x: i32) -> Money { Money(x) }
}
fn add_one(x: i32) -> i32 { x + 1 }
fn add_two(x: i32) -> i32 { x + 2 }
pub static TABLE: [fn(i32) -> i32; 2] = [add_one, add_two];
pub struct Count(pub u32);
impl Iterator for Count {
    type Item = u32;
    fn next(&mut self) -> Option<u32> { self.0 += 1; (self.0 < 4).then_some(self.0) }
}
pub fn next_id() -> usize {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    NEXT.fetch_add(1, SeqCst)
}
thread_local!(static SEEN: std::cell::Cell<u32> = const { std::cell::Cell::new(0) });
pub fn seen() -> u32 { SEEN.set(SEEN.get() + 1); SEEN.get() }
pub const fn size() -> usize { 3 }
pub fn hidden() -> i32 { 7 }
#[macro_export]
macro_rules! ask_hidden { () => { $crate::hidden() } }
pub fn words() -> &'static str { include_str!("words.txt") }
pub fn numbers() -> [i32; 3] { include!("numbers.in") }
pub fn fancy() -> bool { cfg!(feature = "fancy") }
pub fn square(x: i32) -> i32 { x * x }
pub mod db { pub fn f() -> i32 { 1 } }
mod with_db { use crate::db; pub fn g() -> i32 { db::f() } }
mod all { pub use crate::with_db::*; }
pub mod user { use crate::all::*; pub fn h() -> i32 { let db = 1; db + g() } }
#[test]
fn user_sees() { assert_eq!(user::h(), 2); }
