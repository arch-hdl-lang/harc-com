//! Runtime regression for lexical payload bindings in TBIR callbacks.
use std::path::Path;
use std::process::Command;

const ORIGINAL: &str = r###"

agent Holder
 Vault : uint<8> default 9
end agent Holder
transaction Payload
 Vault : uint<8> default 7
end transaction Payload
agent Source
 hookable receive(P: Payload)
 end receive
end agent Source
domain SysDomain
 freq_mhz: 100
end domain SysDomain
test T
 let dut : Top
 let src : Source
 let P : Holder
 clock clk = SysDomain
end test T
extend T
 let payload : Payload
  dut.rst = 1
  dut.en = 0
  wait 1 cycle
  dut.rst = 0
  on src.receive post
   assert P.Vault == 7 else fail("wrong callback payload")
   log(info, "PAYLOAD SHADOW PASSED")
  end on
  src.receive(payload)
  assert P.Vault == 9 else fail("wrong test local")
end extend T
"###;

const CALLBACKS: &str = r###"
transaction Inner
 Vault : uint<8> default 6
end transaction Inner
transaction Payload
 Vault : uint<8> default 7
 inner : Inner
end transaction Payload
agent Holder
 Vault : uint<8> default 9
end agent Holder
agent Source
 observed : event<Payload>
 hookable receive(P: Payload)
  emit observed(P)
 end receive
end agent Source
domain SysDomain
 freq_mhz: 100
end domain SysDomain
testbench Bench
 dut : Top
 src : Source
 P : Holder
end testbench Bench
impl T for Bench
 run
  let payload : Payload
  dut.rst = 1
  dut.en = 0
  wait 1 cycle
  dut.rst = 0
  on src.observed(P)
   assert P.Vault == 7 else fail("event payload")
   assert P.inner.Vault == 6 else fail("event nested")
   log(info, "EVENT ${P.Vault} ${P.inner.Vault}")
   P.Vault = 8
   assert P.Vault == 8 else fail("event write")
  end on
  on src.receive pre
   assert _tb.P.Vault == 9 else fail("explicit testbench")
   assert P.Vault == 7 else fail("pre payload")
   P.Vault = 8
   assert P.Vault == 8 else fail("pre write")
   log(info, "PRE ${P.Vault}")
  end on
  on src.receive post
   assert P.Vault == 7 else fail("post payload")
   assert P.inner.Vault == 6 else fail("post nested")
   log(info, "POST ${P.Vault} ${P.inner.Vault}")
  end on
  src.receive(payload)
  for P in 0 ..< 2
   assert P < 2 else fail("loop binding")
  end for
  assert P.Vault == 9 else fail("outer component")
  log(info, "CALLBACK SHADOW PASSED")
 end run
end impl T
"###;

const REFS: &str = r###"
transaction Inner
 nested : uint<8> default 6
end transaction Inner
agent Leaf
 inner : Inner
 value : uint<8> default 4
 function get_value() -> uint<8>
  return value
 end function get_value
end agent Leaf
agent Container
 child : ref Leaf
end agent Container
agent Other
 value : uint<8> default 9
end agent Other
agent Source
 hookable receive(P: Container)
 end receive
end agent Source
domain SysDomain
 freq_mhz: 100
end domain SysDomain
testbench Bench
 dut : Top
 src : Source
 P : Other
 leaf : Leaf
 container : Container
end testbench Bench
impl T for Bench
 run
  dut.rst = 1
  dut.en = 0
  wait 1 cycle
  dut.rst = 0
  container.child = ref leaf
  on src.receive post
   assert P.child.get_value() == 4 else fail("nested ref method")
   assert P.child.value == 4 else fail("nested ref field")
   assert P.child.inner.nested == 6 else fail("nested record")
   P.child.inner.nested = 7
   P.child.value = 5
   assert _tb.P.value == 9 else fail("outer explicit")
  end on
  src.receive(container)
  assert leaf.inner.nested == 7 else fail("nested record write")
  assert leaf.value == 5 else fail("ref write")
  assert P.value == 9 else fail("outer")
  log(info, "CALLBACK REF PASSED")
 end run
end impl T
"###;

fn run(source: &str, backend: &str, common: bool, expected: &[&str]) {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "harc-callback-shadow-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("shadow.harc");
    std::fs::write(&path, source).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_harc"));
    cmd.arg("sim")
        .arg("--codegen")
        .arg(backend)
        .arg("--sv")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/dut/top_counter.sv"))
        .arg("--top")
        .arg("Top")
        .arg("--outdir")
        .arg(dir.join("sim"));
    if common {
        cmd.arg("--cpp-split")
            .arg("tests")
            .arg("--cpp-split-layout")
            .arg("common");
    }
    let out = cmd.arg(path).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "{backend} common={common}: {stdout}\n{stderr}"
    );
    for text in expected {
        assert!(
            stdout.contains(text) || stderr.contains(text),
            "{backend}: {text}: {stdout}\n{stderr}"
        );
    }
    std::fs::remove_dir_all(dir).unwrap();
}

fn available() -> bool {
    let available = Command::new("verilator")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    assert!(available || std::env::var_os("HARC_REQUIRE_VERILATOR").is_none());
    available
}

#[test]
fn original_method_hook_shadow_matches_both_backends() {
    if !available() {
        return;
    }
    for backend in ["v1", "tbir"] {
        run(ORIGINAL, backend, false, &["PAYLOAD SHADOW PASSED"]);
    }
}

#[test]
fn bound_callbacks_respect_payload_and_testbench_scopes() {
    if !available() {
        return;
    }
    for common in [false, true] {
        run(
            CALLBACKS,
            "tbir",
            common,
            &["PRE 8", "EVENT 7 6", "POST 7 6", "CALLBACK SHADOW PASSED"],
        );
        run(REFS, "tbir", common, &["CALLBACK REF PASSED"]);
    }
}

const EXPLICIT_TB: &str = r#"
agent Holder
 ev : event<uint<8>>
 value : uint<8>
 hookable ping()
 end ping
end agent Holder
agent Source
 hookable receive(P: Holder)
 end receive
end agent Source
domain SysDomain
 freq_mhz: 100
end domain SysDomain
testbench Bench
 dut : Top
 src : Source
 P : Holder
end testbench Bench
impl T for Bench
 run
  let payload : Holder
  let P : Holder
  dut.rst = 1
  dut.en = 0
  wait 2 cycles
  dut.rst = 0
  on _tb.P.ev(v)
   _tb.P.value = v
  end on
  on _tb.P.ping post
   _tb.P.value = 9
  end on
  on src.receive post
   emit P.ev(3)
   assert _tb.P.value == 0 else fail("local emit reached testbench")
   assert _tb.P.idle(1) else fail("explicit testbench predicate used payload")
   assert _tb.P.quiesced(1) else fail("explicit testbench quiesced used payload")
   assert !P.idle(1) else fail("local predicate used testbench")
   emit _tb.P.ev(7)
   assert _tb.P.value == 7 else fail("explicit testbench event lost")
   _tb.P.ping()
  end on
  src.receive(payload)
  assert _tb.P.value == 9 else fail("explicit testbench method hook lost")
  assert P.value == 0 else fail("local receiver mutated")
  log(info, "EXPLICIT TB CALLBACK PASSED")
 end run
end impl T
"#;

#[test]
fn explicit_testbench_events_and_predicates_ignore_payload_shadow() {
    if !available() {
        return;
    }
    for common in [false, true] {
        // Common layout rejects component heartbeat expressions explicitly;
        // exercise their receiver semantics in the self-contained run.
        let source = if common {
            EXPLICIT_TB
                .lines()
                .filter(|line| !line.contains(".idle(") && !line.contains(".quiesced("))
                .collect::<Vec<_>>()
                .join("\n")
        } else {
            EXPLICIT_TB.to_owned()
        };
        run(&source, "tbir", common, &["EXPLICIT TB CALLBACK PASSED"]);
    }
}

#[test]
fn local_subscription_receivers_do_not_redirect_to_testbench() {
    for (original, local, expected) in [
        (
            "on _tb.P.ev(v)",
            "on P.ev(v)",
            "event subscription through local",
        ),
        (
            "on _tb.P.ping post",
            "on P.ping post",
            "method-hook registration through local",
        ),
    ] {
        let file = harc::parser::parse_source(&EXPLICIT_TB.replace(original, local)).unwrap();
        let file = harc::codegen::merge::merge_for_sim(vec![file], None).unwrap();
        let error = harc::ir::lower::lower_program(&file).unwrap_err();
        assert!(format!("{error:?}").contains(expected), "{error:?}");
    }
}
