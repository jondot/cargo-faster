use base::*;
#[test]
fn operator() { assert_eq!((Money(1) + Money(2)).0, 3); }
#[test]
fn shown() { assert_eq!(top::pay(), "$3"); }
#[test]
fn equal() { assert!(top::made(5) == Money(5)); }
#[test]
fn table() { assert_eq!((top::call(0, 1), top::call(1, 1)), (2, 3)); }
#[test]
fn iterator() { assert_eq!(top::sum(), 12); }
#[test]
fn asked() { assert_eq!(top::asked(), 7); }
#[test]
fn constant() { assert_eq!(top::BUF.len(), 3); }
#[test]
fn text() { assert_eq!(words(), "forty two"); }
#[test]
fn included() { assert_eq!(numbers(), [1, 2, 3]); }
#[test]
fn feature() { assert!(!fancy()); }
#[test]
fn thread() { assert_eq!(std::thread::current().name(), Some("thread")); }
#[test]
fn thread_values() { assert_eq!((seen(), seen()), (1, 2)); }
#[test]
fn result() -> Result<(), String> { Ok(()) }
#[test]
#[should_panic(expected = "overflow")]
fn overflow() { assert_eq!(square(std::hint::black_box(i32::MAX)), 0); }
#[test]
#[should_panic]
fn panics() { panic!("no"); }
#[test]
#[ignore]
fn slow() { panic!("not to be run"); }
