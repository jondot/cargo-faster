mod inner {
    use std::sync::Arc;
    pub struct Held<T: ?Sized> { pub n: i32, pub v: T }
    pub fn passed<T: Into<i32>>(x: T) -> i32 { x.into() + 1 }
    pub fn local(x: i32) -> i32 { x + 2 }
    impl<T: ?Sized> Held<T> {
        pub fn shared(self: Arc<Self>) -> i32 { self.n + 3 }
        pub fn boxed(self: Box<Self>) -> i32 { self.n + 4 }
    }
}
pub use self::inner::{local, passed, Held};
pub fn near(x: i32) -> i32 { self::passed(x) + self::local(x) }
pub mod below {
    pub fn up(x: i32) -> i32 { super::passed(x) * 10 }
}
pub fn by_scope(x: i32) -> i32 { private!(x) + shared!(x) }
pub mod by_path {
    use crate::shared;
    pub fn twice(x: i32) -> i32 { shared!(x) * 2 }
    pub mod deeper {
        use super::*;
        pub fn thrice(x: i32) -> i32 { shared!(x) * 3 }
    }
}
