mod shown;
pub fn greet(name: &str) -> String { format!("hello {name}") }
/// A file of Rust code that is not part of this crate.
pub fn template() -> usize { include_str!("template.rs").len() }
/// One that is.
pub fn source() -> usize { include_str!("shown.rs").len() + shown::zero() }
