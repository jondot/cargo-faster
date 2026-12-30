#[macro_export]
macro_rules! shared { ($x:expr) => { $crate::double($x) + 1 }; }
macro_rules! private { ($x:expr) => { shared!($x) + 1 }; }
