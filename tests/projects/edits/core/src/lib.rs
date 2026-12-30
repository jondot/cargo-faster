use std::fmt;
use std::sync::Mutex;
#[macro_use]
mod macros;
pub mod shapes;
pub mod pass;
pub const LIMIT: usize = 10;
pub static GREETING: &str = "hello";
#[derive(Debug, Clone, PartialEq)]
pub struct Point { pub x: i32, y: i32 }
impl Point {
    pub fn new(x: i32, y: i32) -> Self { Point { x, y } }
    pub fn sum(&self) -> i32 { self.x + self.y }
    fn secret(&self) -> i32 { self.y * 100 }
    pub fn show_secret(&self) -> String { format!("s{}", self.secret()) }
}
impl fmt::Display for Point {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { write!(f, "<{},{}>", self.x, self.y) }
}
pub fn double(x: i32) -> i32 { x * 2 }
pub fn quad(x: i32) -> i32 { double(double(x)) }
pub fn largest<T: PartialOrd + Copy>(v: &[T]) -> Option<T> {
    let mut it = v.iter().copied();
    let mut m = it.next()?;
    for x in it { if x > m { m = x } }
    Some(m)
}
pub fn over(n: usize) -> bool { n > LIMIT }
#[inline]
pub fn tiny(x: i32) -> i32 { x + 1 }
pub async fn later() -> i32 { double(2) }
fn unused_helper() -> i32 { 5 }
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn t_quad() { assert_eq!(quad(3), 12); }
    #[test]
    fn t_over() { assert!(over(11)); assert!(!over(10)); }
    #[test]
    fn t_largest() { assert_eq!(largest(&[1, 5, 2]), Some(5)); }
    #[test]
    fn t_secret() { assert_eq!(Point::new(1, 2).show_secret(), "s200"); }
    #[test]
    #[should_panic(expected = "boom")]
    fn t_panic() { panic!("boom"); }
    macro_rules! made { ($n:ident) => { #[test] fn $n() {} } }
    made!(t_made);
}

/// A test imports this under the name of a macro of Rust itself.
#[macro_export]
macro_rules! same {
    ($a:expr, $b:expr) => { if $a != $b { panic!("different") } };
}
