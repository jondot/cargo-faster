use crate::Point;
pub trait Area { fn area(&self) -> i32; fn name(&self) -> String { "shape".into() } }
pub struct Square(pub i32);
impl Area for Square { fn area(&self) -> i32 { self.0 * self.0 } }
pub fn total(v: &[Box<dyn Area>]) -> i32 { v.iter().map(|a| a.area()).sum() }
pub fn corner(p: &Point) -> i32 { p.x + p.y }
