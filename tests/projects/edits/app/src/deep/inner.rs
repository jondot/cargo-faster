fn times(n: i32) -> i32 { core_lib::quad(n) }
pub fn e() -> i32 { times(1) }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn t_e() { assert_eq!(e(), 4); }

    #[test]
    fn t_times() { assert_eq!(times(2), 8); }
}
