pub mod inner;
pub fn d() -> i32 { inner::e() + 1 }
pub use inner::e as five;
