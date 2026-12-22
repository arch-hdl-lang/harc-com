// Compatibility-renderer driver for the guarded-field benchmark.
fn main() {
    let source = std::fs::read_to_string(std::env::args().nth(1).expect("source path")).unwrap();
    let parsed = harc::parser::parse_source(&source).unwrap();
    print!("{}", harc::codegen::cpp_tb::emit(&parsed).unwrap());
}
