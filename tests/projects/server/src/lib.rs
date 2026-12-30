pub const NAME: &str = "one";
pub fn page(path: &str) -> String {
    format!("{NAME} says {path}\n")
}
