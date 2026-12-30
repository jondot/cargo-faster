pub mod deep;
use core_lib::{double, Point};
use core_lib::pass;
pub fn run(x: i32) -> String {
    let p = Point::new(double(x), core_lib::tiny(x));
    format!("{} {} {}", p, p.sum(), helper(&p))
}
fn helper(p: &Point) -> i32 { p.x - 1 }
pub fn big(v: &[i32]) -> i32 { core_lib::largest(v).unwrap_or(-1) }
pub fn over() -> bool { core_lib::over(core_lib::LIMIT + 1) }
pub fn via(x: i32) -> i32 { pass::passed(x) + core_lib::pass::local(x) }
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn t_via() { assert_eq!((via(1), pass::near(1), pass::below::up(1)), (5, 5, 20)); }
    #[test]
    fn t_shared() { assert_eq!((pass::by_scope(1), pass::by_path::twice(1), pass::by_path::deeper::thrice(1)), (7, 6, 9)); }
    #[test]
    fn t_held() {
        let h = pass::Held { n: 1, v: 5u8 };
        assert_eq!(std::sync::Arc::new(h).shared(), 4);
        let h: Box<pass::Held<[u8]>> = Box::new(pass::Held { n: 1, v: [1, 2] });
        assert_eq!(h.boxed(), 5);
    }
    #[test]
    fn t_run() { assert_eq!(run(2), "<4,3> 7 3"); }
    #[test]
    fn t_big() { assert_eq!(big(&[3, 9, 4]), 9); }
}
