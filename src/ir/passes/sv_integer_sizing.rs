//! Read-only, assignment-scoped preview of the #941 SV integer contract.
//!
//! This pass does not rewrite executable TB-IR. Every local assignment is
//! reported, including unresolved expressions; other statement kinds and
//! terminators are outside this first integration stage.

use crate::ir::integer_semantics::{resolve, SizingError, TypedExpr};
use crate::ir::{BlockId, Expr, FunctionId, IrType, LocalId, Stmt, TbProgram};
use std::fmt::{self, Display, Formatter};

#[derive(Debug)]
pub struct AssignmentSizing {
    pub function: FunctionId,
    pub block: BlockId,
    pub statement: usize,
    pub destination: LocalId,
    pub result: Result<TypedExpr, SizingError>,
}

#[derive(Debug, Default)]
pub struct SizingReport {
    pub assignments: Vec<AssignmentSizing>,
}

fn source_provenance(expr: &Expr) -> Result<(), SizingError> {
    crate::ir::visit::try_walk_expr(expr, &mut |node| match node {
        Expr::Literal { .. } | Expr::WideLiteral(_) | Expr::WidthCast { .. } => Err(SizingError(
            "literal/conversion source provenance unavailable in legacy IR",
        )),
        _ => Ok(()),
    })
}

pub fn run(program: &TbProgram) -> SizingReport {
    let mut report = SizingReport::default();
    for function in &program.functions {
        let leaf_type = |expr: &Expr| match expr {
            Expr::Local(id) if id.index() < function.params.len() => function
                .locals
                .get(id.index())
                .map(|local| local.ty.clone()),
            // Port metadata does not carry a complete signedness contract here.
            // Fail closed instead of fabricating unsigned types for port reads.
            _ => None,
        };
        for (block_index, block) in function.blocks.iter().enumerate() {
            for (statement, stmt) in block.stmts.iter().enumerate() {
                if let Stmt::Assign(destination, expr) = stmt {
                    let target = function
                        .locals
                        .get(destination.index())
                        .map(|local| local.ty.clone())
                        .unwrap_or(IrType::Unknown);
                    report.assignments.push(AssignmentSizing {
                        function: function.id,
                        block: BlockId(block_index as u32),
                        statement,
                        destination: *destination,
                        // Legacy local inference is not SV source inference.
                        // Return slots have a declared signature context; other
                        // locals need declaration provenance before this pass
                        // may use their type as an authoritative SV context.
                        result: if function.ret == Some(*destination) {
                            source_provenance(expr).and_then(|()| resolve(expr, &leaf_type, Some(target)))
                        } else {
                            Err(SizingError("source declaration provenance unavailable; only declared return-slot contexts are supported"))
                        },
                    });
                }
            }
        }
    }
    report
}

impl Display for SizingReport {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "sv-integer-sizing (preview; declared return contexts only; runtime unchanged)"
        )?;
        let mut unresolved = 0;
        for row in &self.assignments {
            write!(
                f,
                "  fn{} bb{} stmt{} %{} = ",
                row.function.0, row.block.0, row.statement, row.destination.0
            )?;
            match &row.result {
                Ok(expr) => writeln!(f, "{expr}")?,
                Err(error) => {
                    unresolved += 1;
                    writeln!(f, "UNRESOLVED: {error}")?;
                }
            }
        }
        writeln!(
            f,
            "  {} assignments: {} resolved, {unresolved} unresolved",
            self.assignments.len(),
            self.assignments.len() - unresolved
        )
    }
}
