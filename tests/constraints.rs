use harc::ast::ExprKind;
use harc::codegen::{cpp_tb, tbir};
use harc::constraints::{
    elaborate_constraints, ConstraintBinaryOp, ConstraintExpr, FieldAttrArgSchema, FieldTypeClass,
    RelationBodySchema, Signedness,
};
use harc::ir::{lower, verify};
use harc::parser::parse_source;

#[test]
fn elaborates_transaction_field_types_and_non_random_marker() {
    let parsed = parse_source(
        r#"enum Color { RED, GREEN, BLUE }

transaction Packet
    addr : uint<32>
    delta : sint<13>
    raw : bits<7>
    flag : bool
    bitflag : Bit
    color : Color
    !mode : uint<2> default 0
end transaction Packet"#,
    )
    .unwrap();

    let elaborated = elaborate_constraints(&parsed);
    assert!(elaborated.errors.is_empty(), "{:?}", elaborated.errors);
    let txn = elaborated.transaction("Packet").expect("Packet schema");
    assert_eq!(txn.fields.len(), 7);

    let addr = &txn.fields[0];
    assert_eq!(addr.ty.class, FieldTypeClass::UInt);
    assert_eq!(addr.ty.width, Some(32));
    assert_eq!(addr.ty.signedness, Signedness::Unsigned);

    let delta = &txn.fields[1];
    assert_eq!(delta.ty.class, FieldTypeClass::SInt);
    assert_eq!(delta.ty.width, Some(13));
    assert_eq!(delta.ty.signedness, Signedness::Signed);

    assert_eq!(txn.fields[2].ty.class, FieldTypeClass::Bits);
    assert_eq!(txn.fields[2].ty.width, Some(7));
    assert_eq!(txn.fields[3].ty.class, FieldTypeClass::Bool);
    assert_eq!(txn.fields[3].ty.width, Some(1));
    assert_eq!(txn.fields[4].ty.class, FieldTypeClass::Bit);
    assert_eq!(txn.fields[4].ty.width, Some(1));

    let color = &txn.fields[5];
    assert_eq!(color.ty.class, FieldTypeClass::Enum);
    assert_eq!(color.ty.width, Some(2));
    let domain = color.ty.enum_domain.as_ref().expect("enum domain");
    assert_eq!(domain.name, "Color");
    assert_eq!(domain.variants, ["RED", "GREEN", "BLUE"]);

    let mode = &txn.fields[6];
    assert!(mode.non_random);
    assert!(mode.has_default);
}

#[test]
fn elaborates_keeps_attributes_and_when_subtypes_without_codegen_changes() {
    let parsed = parse_source(
        r#"enum Op { READ, WRITE }

transaction AxiTxn
    op : Op
    len : uint<8> with [range(1, 16)] [dist {[1..4] :/ 70, [5..16] :/ 30}]
    keep len in [1..16]

    when op == WRITE
        data : bits<32>
        keep data != 0
    end when
end transaction AxiTxn"#,
    )
    .unwrap();

    let elaborated = elaborate_constraints(&parsed);
    assert!(elaborated.errors.is_empty(), "{:?}", elaborated.errors);
    let txn = elaborated.transaction("AxiTxn").expect("AxiTxn schema");

    assert_eq!(txn.keeps.len(), 1);
    assert!(matches!(
        &*txn.keeps[0].expr.kind,
        ExprKind::Membership { .. }
    ));

    let len = txn.fields.iter().find(|f| f.name == "len").expect("len");
    assert_eq!(len.attrs.len(), 2);
    assert_eq!(len.attrs[0].name, "range");
    assert_eq!(len.attrs[0].args.len(), 2);
    assert!(matches!(len.attrs[0].args[0], FieldAttrArgSchema::Expr(_)));
    assert_eq!(len.attrs[1].name, "dist");
    assert!(matches!(len.attrs[1].args[0], FieldAttrArgSchema::Dist(_)));

    assert_eq!(txn.when_subtypes.len(), 1);
    let write = &txn.when_subtypes[0];
    assert_eq!(write.fields.len(), 1);
    assert_eq!(write.fields[0].name, "data");
    assert_eq!(write.keeps.len(), 1);
}

#[test]
fn elaborates_foreach_keep_constraint_ir() {
    let parsed = parse_source(
        r#"transaction Packet
    items : list<uint<8>>
    keep items.len() <= 4
    keep for item in items
        item > 0
        item < 16
    end for
end transaction Packet"#,
    )
    .unwrap();

    let elaborated = elaborate_constraints(&parsed);
    assert!(elaborated.errors.is_empty(), "{:?}", elaborated.errors);
    let txn = elaborated.transaction("Packet").expect("Packet schema");
    assert_eq!(txn.keeps.len(), 2);
    let foreach = txn.keeps[1].ir.as_ref().expect("foreach IR");
    let ConstraintExpr::ForEach { var, iter, body } = foreach else {
        panic!("expected foreach constraint IR, got {foreach:?}");
    };
    assert_eq!(var, "item");
    assert!(matches!(&**iter, ConstraintExpr::Ident(name) if name == "items"));
    assert_eq!(body.len(), 2);
    assert!(matches!(
        &body[0],
        ConstraintExpr::Binary {
            op: ConstraintBinaryOp::Gt,
            ..
        }
    ));
    assert_eq!(txn.keeps[1].refs.fields.len(), 1);
    assert_eq!(txn.keeps[1].refs.fields[0].field, "items");
}

#[test]
fn elaborates_struct_schemas_and_nested_record_fields() {
    let parsed = parse_source(
        r#"enum Kind { A, B }

struct Header
    addr : uint<16>
    flavor : Kind
    keep addr < 1024
end struct Header

transaction Packet
    hdr : Header
    len : uint<8>
    keep hdr.addr >= 16
end transaction Packet"#,
    )
    .unwrap();

    let elaborated = elaborate_constraints(&parsed);
    assert!(elaborated.errors.is_empty(), "{:?}", elaborated.errors);

    let header = elaborated.struct_schema("Header").expect("Header schema");
    assert_eq!(header.fields.len(), 2);
    assert_eq!(header.fields[0].name, "addr");
    assert_eq!(header.fields[0].path, ["addr"]);
    assert_eq!(header.fields[1].name, "flavor");
    assert_eq!(header.fields[1].ty.class, FieldTypeClass::Enum);
    assert_eq!(header.keeps.len(), 1);

    let packet = elaborated.transaction("Packet").expect("Packet schema");
    assert_eq!(
        packet
            .fields
            .iter()
            .map(|field| field.name.as_str())
            .collect::<Vec<_>>(),
        ["hdr.addr", "hdr.flavor", "len"]
    );
    let hdr_addr = packet
        .fields
        .iter()
        .find(|field| field.name == "hdr.addr")
        .expect("hdr.addr");
    assert_eq!(hdr_addr.path, ["hdr", "addr"]);
    assert_eq!(hdr_addr.ty.width, Some(16));

    assert_eq!(
        packet.keeps.len(),
        2,
        "transaction keeps should include direct keeps plus prefixed nested struct keeps"
    );
    let refs = &packet.keeps[1].refs.fields;
    assert!(
        refs.iter().any(|field| field.field == "hdr.addr"),
        "prefixed struct keep should reference the dotted nested field, got {refs:?}"
    );
}

#[test]
fn typed_ir_supports_nested_field_refs_on_records_and_relation_params() {
    let parsed = parse_source(
        r#"struct Header
    addr : uint<16>
end struct Header

transaction Packet
    hdr : Header
end transaction Packet

relation HeaderAligned(h: Header) = h.addr % 4 == 0
relation PacketAligned(p: Packet) = p.hdr.addr % 4 == 0"#,
    )
    .unwrap();

    let elaborated = elaborate_constraints(&parsed);
    assert!(elaborated.errors.is_empty(), "{:?}", elaborated.errors);

    let header = elaborated
        .relation("HeaderAligned")
        .expect("HeaderAligned relation");
    let RelationBodySchema::Alias(header_clause) = &header.body else {
        panic!("HeaderAligned should be alias-form");
    };
    assert_eq!(header_clause.refs.fields.len(), 1);
    assert_eq!(header_clause.refs.fields[0].root.as_deref(), Some("h"));
    assert_eq!(header_clause.refs.fields[0].field, "addr");

    let packet = elaborated
        .relation("PacketAligned")
        .expect("PacketAligned relation");
    let RelationBodySchema::Alias(packet_clause) = &packet.body else {
        panic!("PacketAligned should be alias-form");
    };
    assert_eq!(packet_clause.refs.fields.len(), 1);
    assert_eq!(packet_clause.refs.fields[0].root.as_deref(), Some("p"));
    assert_eq!(packet_clause.refs.fields[0].field, "hdr.addr");
    assert!(matches!(
        packet_clause.ir.as_ref(),
        Some(ConstraintExpr::Binary { lhs, .. })
            if matches!(&**lhs, ConstraintExpr::Binary { lhs, .. }
                if matches!(&**lhs, ConstraintExpr::FieldRef { root, field }
                    if root == "p" && field == "hdr.addr"))
    ));
}

#[test]
fn elaborates_relation_metadata() {
    let parsed = parse_source(
        r#"transaction T
    addr : uint<32>
end transaction T

relation Aligned(x: T) = x.addr % 4 == 0

relation Bounded(x: T)
    x.addr >= 16
    x.addr <= 1024
end relation Bounded"#,
    )
    .unwrap();

    let elaborated = elaborate_constraints(&parsed);
    assert!(elaborated.errors.is_empty(), "{:?}", elaborated.errors);

    let aligned = elaborated.relation("Aligned").expect("Aligned relation");
    assert_eq!(aligned.params.len(), 1);
    assert_eq!(aligned.params[0].name, "x");
    assert!(matches!(aligned.body, RelationBodySchema::Alias(_)));

    let bounded = elaborated.relation("Bounded").expect("Bounded relation");
    assert_eq!(bounded.params.len(), 1);
    match &bounded.body {
        RelationBodySchema::Block(clauses) => assert_eq!(clauses.len(), 2),
        RelationBodySchema::Alias(_) => panic!("Bounded should be block-form"),
    }
}

#[test]
fn foundation_scaffold_preserves_existing_codegen_solver_path() {
    let parsed = parse_source(
        r#"transaction T
    addr : uint<32>
    len : uint<8>
    keep len in [1..16]
end transaction T

relation Aligned(x: T) = x.addr % 4 == 0

test SolverPathTest
    let dut : DummyDut
    run
        let a : T
        randomize(a)

        let b : T
        randomize(b) with
            b.addr > 100
        end randomize

        let c : T
        randomize(c) with Aligned(c) end randomize
    end run
end test SolverPathTest"#,
    )
    .unwrap();

    let _schemas = elaborate_constraints(&parsed);
    let program = lower::lower_program(&parsed).expect("TB-IR lowers solver paths");
    verify::verify_program(&program).expect("solver paths verify");
    let cpp = tbir::emit(&program, &parsed, &cpp_tb::EmitOpts::default())
        .expect("TB-IR emits solver paths");

    for statement in [
        "HarcZ3ContextLease _harc_ctx_lease(",
        "auto& _ctx = _harc_ctx_lease.context();",
        "auto& _s = _harc_ctx_lease.solver();",
    ] {
        assert_eq!(
            cpp.matches(statement).count(),
            3,
            "keep, with-body, and relation calls must each lease a context and lease a persistent solver ({statement}):\n{cpp}"
        );
    }
    assert!(
        cpp.contains("z3::uge(_z_len") && cpp.contains("z3::ule(_z_len"),
        "transaction keeps should still reach codegen solver constraints:\n{cpp}"
    );
    assert!(
        cpp.contains("z3::ugt(_z_addr, _ctx.bv_val((uint64_t)100"),
        "randomize-with body should still reach codegen solver constraints:\n{cpp}"
    );
    assert!(
        cpp.contains("z3::urem(_z_addr"),
        "relation body should still inline into codegen solver constraints:\n{cpp}"
    );
}

#[test]
fn lowers_supported_constraint_subset_to_typed_ir() {
    let parsed = parse_source(
        r#"transaction T
    addr : uint<32>
    len : uint<8>
    keep len in {[1..4], 8}
    keep addr % 4 == 0 && len <= 8
end transaction T"#,
    )
    .unwrap();

    let elaborated = elaborate_constraints(&parsed);
    assert!(elaborated.errors.is_empty(), "{:?}", elaborated.errors);
    let txn = elaborated.transaction("T").expect("T schema");

    let membership = txn.keeps[0].ir.as_ref().expect("membership IR");
    assert!(matches!(
        membership,
        ConstraintExpr::Membership {
            expr,
            set
        } if matches!(&**expr, ConstraintExpr::Ident(name) if name == "len")
            && matches!(&**set, ConstraintExpr::Set(items) if items.len() == 2)
    ));

    let combined = txn.keeps[1].ir.as_ref().expect("combined IR");
    assert!(matches!(
        combined,
        ConstraintExpr::Binary {
            op: ConstraintBinaryOp::LogicalAnd,
            ..
        }
    ));
}

#[test]
fn elaborates_folded_typed_constants_for_constraint_lowering() {
    let parsed = parse_source(
        r#"const BASE : uint<8> = 2
const LIMIT : uint<8> = BASE + 3
const NEG : sint<8> = -1
const ENABLE : bool = LIMIT == 5
const TOO_WIDE : uint<8> = 256

transaction T
    u : uint<8>
    s : sint<8>
    keep u <= LIMIT
    keep s >= NEG
    keep ENABLE
end transaction T"#,
    )
    .unwrap();

    let elaborated = elaborate_constraints(&parsed);
    let limit = &elaborated.consts["LIMIT"];
    assert_eq!(limit.value, 5);
    assert_eq!(limit.width, Some(8));
    assert_eq!(limit.signedness, Signedness::Unsigned);

    let neg = &elaborated.consts["NEG"];
    assert_eq!(neg.value as i64, -1);
    assert_eq!(neg.width, Some(8));
    assert_eq!(neg.signedness, Signedness::Signed);

    let enable = &elaborated.consts["ENABLE"];
    assert_eq!(enable.value, 1);
    assert!(enable.is_bool);
    assert_eq!(enable.signedness, Signedness::NotNumeric);

    assert!(
        !elaborated.consts.contains_key("TOO_WIDE"),
        "an invalid typed constant must not leak into constraint lowering"
    );

    let table = harc::solver::problem_table::build_typed_solver_problem_table(&parsed);
    assert_eq!(table.z3_ready_count(), 1, "{:#?}", table.entries);
    assert_eq!(table.lower_error_count(), 0);
}

#[test]
fn lowers_relation_calls_to_typed_ir() {
    let parsed = parse_source(
        r#"transaction T
    addr : uint<32>
end transaction T

relation Aligned(x: T) = x.addr % 4 == 0
relation Legal(x: T) = Aligned(x) && x.addr > 16"#,
    )
    .unwrap();

    let elaborated = elaborate_constraints(&parsed);
    assert!(elaborated.errors.is_empty(), "{:?}", elaborated.errors);

    let legal = elaborated.relation("Legal").expect("Legal relation");
    let RelationBodySchema::Alias(clause) = &legal.body else {
        panic!("Legal should be alias-form");
    };
    let ir = clause.ir.as_ref().expect("relation IR");
    assert!(matches!(
        ir,
        ConstraintExpr::Binary {
            op: ConstraintBinaryOp::LogicalAnd,
            lhs,
            rhs,
        } if matches!(&**lhs, ConstraintExpr::RelationCall { name, args } if name == "Aligned" && args.len() == 1)
            && matches!(&**rhs, ConstraintExpr::Binary { op: ConstraintBinaryOp::Gt, .. })
    ));
}

#[test]
fn typed_lowering_reports_unsupported_constraint_forms() {
    let parsed = parse_source(
        r#"transaction T
    addr : uint<32>
    keep solve_order(addr, addr)
end transaction T"#,
    )
    .unwrap();

    let elaborated = elaborate_constraints(&parsed);
    assert_eq!(elaborated.errors.len(), 1);
    assert!(
        elaborated.errors[0]
            .message
            .contains("not supported by typed lowering"),
        "{:?}",
        elaborated.errors
    );
    let txn = elaborated.transaction("T").expect("T schema");
    assert!(txn.keeps[0].ir.is_none());
}

#[test]
fn validates_constraint_refs_with_field_type_metadata() {
    let parsed = parse_source(
        r#"enum Color { RED, GREEN }

transaction T
    len : uint<8>
    delta : sint<12>
    color : Color
    keep len < delta && color != RED
end transaction T"#,
    )
    .unwrap();

    let elaborated = elaborate_constraints(&parsed);
    assert!(elaborated.errors.is_empty(), "{:?}", elaborated.errors);
    let txn = elaborated.transaction("T").expect("T schema");
    let refs = &txn.keeps[0].refs;

    let len = refs
        .fields
        .iter()
        .find(|field| field.field == "len")
        .expect("len ref");
    assert_eq!(len.ty.class, FieldTypeClass::UInt);
    assert_eq!(len.ty.width, Some(8));
    assert_eq!(len.ty.signedness, Signedness::Unsigned);

    let delta = refs
        .fields
        .iter()
        .find(|field| field.field == "delta")
        .expect("delta ref");
    assert_eq!(delta.ty.class, FieldTypeClass::SInt);
    assert_eq!(delta.ty.width, Some(12));
    assert_eq!(delta.ty.signedness, Signedness::Signed);

    let color = refs
        .fields
        .iter()
        .find(|field| field.field == "color")
        .expect("color ref");
    assert_eq!(color.ty.class, FieldTypeClass::Enum);
    assert_eq!(color.ty.type_name.as_deref(), Some("Color"));

    assert_eq!(refs.enum_variants.len(), 1);
    assert_eq!(refs.enum_variants[0].enum_name, "Color");
    assert_eq!(refs.enum_variants[0].variant, "RED");
    assert_eq!(refs.enum_variants[0].index, 0);
}

#[test]
fn validates_relation_field_refs_against_param_transaction_type() {
    let parsed = parse_source(
        r#"transaction T
    addr : uint<32>
end transaction T

relation Aligned(x: T) = x.addr % 4 == 0"#,
    )
    .unwrap();

    let elaborated = elaborate_constraints(&parsed);
    assert!(elaborated.errors.is_empty(), "{:?}", elaborated.errors);
    let relation = elaborated.relation("Aligned").expect("Aligned relation");
    let RelationBodySchema::Alias(clause) = &relation.body else {
        panic!("Aligned should be alias-form");
    };

    assert_eq!(clause.refs.fields.len(), 1);
    assert_eq!(clause.refs.fields[0].root.as_deref(), Some("x"));
    assert_eq!(clause.refs.fields[0].field, "addr");
    assert_eq!(clause.refs.fields[0].ty.width, Some(32));
}

#[test]
fn validation_reports_unknown_fields_names_and_relations() {
    let parsed = parse_source(
        r#"transaction T
    addr : uint<32>
    keep missing == 1
    keep addr == UNKNOWN_ENUM
    keep MissingRelation(addr)
end transaction T"#,
    )
    .unwrap();

    let elaborated = elaborate_constraints(&parsed);
    let messages: Vec<&str> = elaborated
        .errors
        .iter()
        .map(|err| err.message.as_str())
        .collect();
    assert!(
        messages
            .iter()
            .any(|msg| msg.contains("unknown name `missing`")),
        "{messages:?}"
    );
    assert!(
        messages
            .iter()
            .any(|msg| msg.contains("unknown name `UNKNOWN_ENUM`")),
        "{messages:?}"
    );
    assert!(
        messages
            .iter()
            .any(|msg| msg.contains("unknown relation `MissingRelation`")),
        "{messages:?}"
    );
}

#[test]
fn rejects_self_recursive_record_types_with_a_structured_error() {
    let parsed = parse_source(
        r#"transaction Cycle
    self : Cycle
end transaction Cycle"#,
    )
    .unwrap();

    let elaborated = elaborate_constraints(&parsed);
    assert_eq!(elaborated.errors.len(), 1);
    assert!(elaborated.errors[0]
        .message
        .contains("recursive record type"));
    assert!(elaborated.errors[0].message.contains("self"));
    assert!(elaborated.errors[0].span.start > 0);
}

#[test]
fn rejects_mutually_recursive_record_types_with_a_structured_error() {
    let parsed = parse_source(
        r#"struct A
    b : B
end struct A

struct B
    a : A
end struct B"#,
    )
    .unwrap();

    let elaborated = elaborate_constraints(&parsed);
    assert!(!elaborated.errors.is_empty());
    assert!(elaborated
        .errors
        .iter()
        .all(|error| error.message.contains("recursive record type")));
}

#[test]
fn allows_reusing_a_finite_record_child() {
    let parsed = parse_source(
        r#"struct Child
    value : uint<8>
end struct Child

transaction Parent
    left : Child
    right : Child
end transaction Parent"#,
    )
    .unwrap();

    let elaborated = elaborate_constraints(&parsed);
    assert!(elaborated.errors.is_empty(), "{:?}", elaborated.errors);
    let parent = elaborated.transaction("Parent").expect("Parent schema");
    assert_eq!(
        parent
            .fields
            .iter()
            .map(|field| field.name.as_str())
            .collect::<Vec<_>>(),
        ["left.value", "right.value"]
    );
}

#[test]
fn typed_solver_keeps_the_full_value_of_named_wide_constants() {
    use harc::solver::problem_table::{build_typed_solver_problem_table, TypedSolverProblemBuild};

    let parsed = parse_source(
        r#"const HIGH : uint<96> = 0x100000000000000000003
const LOW : sint<96> = -0x100000000000000000005

transaction Packet
    u : uint<96>
    s : sint<96>
    keep u == HIGH
    keep s == LOW
end transaction Packet"#,
    )
    .unwrap();

    let table = build_typed_solver_problem_table(&parsed);
    let [entry] = table.entries.as_slice() else {
        panic!("expected exactly one transaction template: {table:#?}");
    };
    let TypedSolverProblemBuild::Z3 { z3, .. } = &entry.build else {
        panic!("named 96-bit constants must lower to typed solver values: {entry:#?}");
    };
    assert!(
        z3.smt.contains("(_ bv1208925819614629174706179 96)"),
        "{}",
        z3.smt
    );
    assert!(
        z3.smt.contains("(bvneg (_ bv1208925819614629174706181 96))"),
        "{}",
        z3.smt
    );
}
