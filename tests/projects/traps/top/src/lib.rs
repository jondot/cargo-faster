use base::*;
pub fn wide(w: &Wide) -> i32 { w.x }
pub fn pay() -> String { (Money(1) + Money(2)).to_string() }
pub fn made(x: i32) -> Money { x.into() }
pub fn call(i: usize, x: i32) -> i32 { TABLE[i](x) }
pub fn sum() -> u32 { Count(0).map(|x| x * 2).sum() }
pub fn asked() -> i32 { base::ask_hidden!() }
pub static BUF: [u8; base::size()] = [0; base::size()];
