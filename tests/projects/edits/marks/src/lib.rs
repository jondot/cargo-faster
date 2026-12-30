use proc_macro::TokenStream;

/// Named like an attribute of Rust itself. Makes a test that passes the value.
#[proc_macro_attribute]
pub fn test_case(value: TokenStream, item: TokenStream) -> TokenStream {
    let name = item.clone().into_iter().skip_while(|t| t.to_string() != "fn").nth(1).unwrap();
    let case = format!("#[cfg(test)] mod {name} {{ #[test] fn case() {{ super::{name}({value}) }} }}");
    item.into_iter().chain(case.parse::<TokenStream>().unwrap()).collect()
}
