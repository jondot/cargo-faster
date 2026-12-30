use std::io::{Read, Write};
fn answer(path: &str) -> String {
    srv::page(path)
}
fn main() {
    let port = std::env::args().nth(1).unwrap();
    let l = std::net::TcpListener::bind(format!("127.0.0.1:{port}")).unwrap();
    println!("listening pid {}", std::process::id());
    for s in l.incoming() {
        let mut s = s.unwrap();
        let mut b = [0; 1000];
        let n = s.read(&mut b).unwrap();
        let t = String::from_utf8_lossy(&b[..n]).into_owned();
        let p = t.split(' ').nth(1).unwrap_or("?");
        if p == "/child" {
            std::process::Command::new(std::env::current_exe().unwrap().with_file_name("other")).status().unwrap();
        }
        let a = answer(p);
        write!(s, "HTTP/1.0 200 OK\r\n\r\n{a}").unwrap();
    }
}
