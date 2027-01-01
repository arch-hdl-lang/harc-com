use harc::{
    codegen::merge,
    ir::{self, lower, verify},
    parser::parse_source,
};
const NESTED: &str = r#"
transactor Worker
 value : uint<8>
 when active
  function set(v: uint<8>)
   value = v
  end function set
 end when
end transactor Worker
agent Container
 child : Worker active
end agent Container
test T
 let dut : Top
 run
  let container : Container
  container.child.set(1)
 end run
end test T
"#;
fn lower(source: &str) -> Result<ir::TbProgram, lower::LowerError> {
    let file = merge::merge_for_sim(vec![parse_source(source).unwrap()], None).unwrap();
    lower::lower_program(&file)
}
#[test]
fn nested_local_calls_obey_mode_and_path_verification() {
    for source in [
        NESTED.to_owned(),
        NESTED
            .replace("child : Worker", "child : ref Worker")
            .replace(
                " let dut : Top\n",
                " let dut : Top\n let worker : Worker active\n let seed : Container\n",
            )
            .replace(
                "  let container : Container",
                "  seed.child = ref worker\n  let container : Container = seed",
            ),
    ] {
        let program = lower(&source).unwrap();
        verify::verify_program(&program).unwrap();
        assert!(program
            .functions
            .iter()
            .flat_map(|f| &f.blocks)
            .flat_map(|b| &b.stmts)
            .any(|s| matches!(
                s,
                ir::Stmt::ComponentCall {
                    base: ir::ComponentBase::LocalPath { .. },
                    ..
                }
            )));
        let error = lower(&source.replace("Worker active", "Worker passive")).unwrap_err();
        assert!(format!("{error:?}").contains("active-only"), "{error:?}");
        let mut passive = program.clone();
        let container = passive
            .components
            .iter_mut()
            .find(|c| c.name == "Container")
            .unwrap();
        let field = container
            .fields
            .iter_mut()
            .find(|f| f.name == "child")
            .unwrap();
        if let ir::ComponentFieldKind::Sub { mode, .. } = &mut field.kind {
            *mode = Some(ir::ComponentInstanceMode::Passive);
        } else {
            panic!("expected subcomponent");
        }
        let errors = verify::verify_program(&passive).unwrap_err();
        assert!(
            format!("{errors:?}").contains("ComponentCall active-only"),
            "{errors:?}"
        );
        for path in [
            vec![],
            vec!["missing".to_owned()],
            vec!["child".to_owned(), "value".to_owned()],
        ] {
            let mut corrupt = program.clone();
            let target = corrupt
                .functions
                .iter_mut()
                .flat_map(|f| &mut f.blocks)
                .flat_map(|b| &mut b.stmts)
                .find_map(|s| match s {
                    ir::Stmt::ComponentCall {
                        base: ir::ComponentBase::LocalPath { path, .. },
                        ..
                    } => Some(path),
                    _ => None,
                })
                .unwrap();
            *target = path;
            assert!(verify::verify_program(&corrupt).is_err());
        }
    }
}
