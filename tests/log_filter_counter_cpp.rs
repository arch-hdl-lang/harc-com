//! Execute the actual emitted report guard with observable argument and
//! formatting counters. A separate %n probe checks the runtime's own guard.
use harc::codegen::{cpp_tb, merge, tbir};
use harc::parser::parse_source;
use std::path::Path;
use std::process::{Command, Output};

fn generated_guard(cpp: &str) -> &str {
    let start = cpp
        .find("if (harc_rt::log::harc_log_enabled(\"INFO\")) {")
        .expect("generated INFO guard");
    let end = cpp[start..].find('}').expect("guard end") + start + 1;
    &cpp[start..end]
}

fn identifier<'a>(cpp: &'a str, prefix: &str) -> &'a str {
    let start = cpp.find(prefix).expect("generated bump call");
    let len = cpp[start..]
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .expect("identifier end");
    &cpp[start..start + len]
}

fn run(bin: &Path, dir: &Path, level: &str, mode: &str) -> Output {
    Command::new(bin)
        .arg(mode)
        .current_dir(dir)
        .env("HARC_VERBOSITY", level)
        .env_remove("HARC_VERBOSITY_OF")
        .env_remove("HARC_LOG_DIR")
        .env_remove("HARC_LOG_FLUSH")
        .env("HARC_SIM_LOG", "sim.log")
        .env("HARC_TRACE", "trace.jsonl")
        .output()
        .expect("run probe")
}

#[test]
fn disabled_info_skips_arguments_and_formatting_in_both_emitters() {
    let src = r#"
function bump() -> uint<32>
    return 7
end function bump

test T
    let dut : Top
    run
        log(info, "COUNTER ${bump()}")
    end run
end test T
"#;
    let merged = merge::merge_for_sim(vec![parse_source(src).unwrap()], None).unwrap();
    let prog = harc::ir::lower::lower_program(&merged).unwrap();
    let native = cpp_tb::emit(&merged).unwrap();
    let tbir = tbir::emit(&prog, &merged, &cpp_tb::EmitOpts::default()).unwrap();
    let cxx = [
        std::env::var("CXX").unwrap_or_default(),
        "c++".into(),
        "clang++".into(),
    ]
    .into_iter()
    .find(|cc| {
        !cc.is_empty()
            && Command::new(cc)
                .arg("--version")
                .output()
                .is_ok_and(|o| o.status.success())
    });
    let Some(cxx) = cxx else {
        assert!(
            std::env::var_os("HARC_SKIP_CXX_PROBE").is_some(),
            "C++ compiler required"
        );
        return;
    };
    let tmp = std::env::temp_dir().join(format!("harc_log_counter_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    for (backend, cpp, prefix) in [
        ("native", native.as_str(), "harc_user_callable_bump_"),
        ("tbir", tbir.as_str(), "harc_helper_bump"),
    ] {
        let guard = generated_guard(cpp);
        let bump = identifier(guard, prefix);
        let probe = format!(
            r#"
#include "harc_thread_rt.h"
#include "harc_log_rt.h"
#include <cstdarg>
#include <cstdio>
static int args = 0, formats = 0;
static unsigned {bump}() {{ ++args; return 7; }}
static FILE* log_file;
static harc_rt::trace::HarcTraceWriter trace;
static void sim_log_line(const char* sev, const char* fmt, ...) {{
    ++formats;
    va_list ap;
    va_start(ap, fmt);
    harc_rt::log::harc_log_vline(log_file, &trace, 1, sev, fmt, ap);
    va_end(ap);
}}
int main(int argc, char** argv) {{
    log_file = harc_rt::log::harc_open_sim_log();
    if (!log_file) return 2;
    trace.open_env();
    int written = -1;
    if (argc > 1 && argv[1][0] == 'f') {{
        sim_log_line("INFO", "FORMAT%n", &written);
    }} else {{
        {guard}
    }}
    std::fclose(log_file);
    trace.close();
    std::fprintf(stderr, "args=%d formats=%d written=%d\n", args, formats, written);
}}
"#
        );
        let dir = tmp.join(backend);
        std::fs::create_dir(&dir).unwrap();
        let source = dir.join("probe.cpp");
        let bin = dir.join("probe");
        std::fs::write(&source, probe).unwrap();
        let build = Command::new(&cxx)
            .args(["-std=gnu++20", "-I"])
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("runtime"))
            .arg(&source)
            .arg("-o")
            .arg(&bin)
            .output()
            .unwrap();
        assert!(
            build.status.success(),
            "{backend}: {}",
            String::from_utf8_lossy(&build.stderr)
        );
        for (level, mode, counters, message) in [
            ("LOW", "guard", "args=0 formats=0 written=-1", ""),
            (
                "MEDIUM",
                "guard",
                "args=1 formats=1 written=-1",
                "COUNTER 7",
            ),
            ("LOW", "format", "args=0 formats=1 written=-1", ""),
            ("MEDIUM", "format", "args=0 formats=1 written=6", "FORMAT"),
        ] {
            let out = run(&bin, &dir, level, mode);
            assert!(out.status.success(), "{backend}: {:?}", out);
            assert_eq!(String::from_utf8_lossy(&out.stderr).trim(), counters);
            let stdout = String::from_utf8(out.stdout).unwrap();
            let file = std::fs::read_to_string(dir.join("sim.log")).unwrap();
            let trace = std::fs::read_to_string(dir.join("trace.jsonl")).unwrap();
            for dest in [&stdout, &file, &trace] {
                if message.is_empty() {
                    assert!(dest.is_empty(), "{backend} {level} {mode}: {dest}");
                } else {
                    assert!(dest.contains(message), "{backend} {level} {mode}: {dest}");
                }
            }
        }
    }
    std::fs::remove_dir_all(tmp).unwrap();
}
