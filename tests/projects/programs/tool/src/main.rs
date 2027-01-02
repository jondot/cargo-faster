fn shout(s: String) -> String { s + "!" }
fn main() {
    let name = std::env::args().nth(1).unwrap();
    println!("{}", shout(tool::greet(&name)));
}
