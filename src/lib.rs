pub mod ast;
pub mod check_backends;
pub mod codegen;
pub mod constraints;
pub mod component_copies;
pub mod component_privacy;
pub mod component_namespace;
pub mod dev_graph;
pub mod diagnostics;
pub mod graph;
pub mod ir;
pub mod learn;
pub mod lexer;
pub(crate) mod exact_int;
mod numeric_semantics;
pub mod parser;
pub mod pretty;
pub mod solver;
pub mod semantic;
pub mod imports;

/// Maximum destination width accepted by the bit-vector width-method
/// intrinsics (`trunc`, `zext`, `sext`, and `resize`).
pub const MAX_WIDTH_METHOD_BITS: u32 = 1024;
