//! #945: real worker threads must finish the active barrier round on cancellation.
use std::{
    path::PathBuf,
    process::Command,
    time::{Duration, Instant},
};

#[test]
fn nested_cancellation_preserves_multi_worker_shutdown() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let dir = std::env::temp_dir().join(format!("harc-fatal-cancellation-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let bin = dir.join("fatal-cancellation");
    let cc = std::env::var("CXX").unwrap_or_else(|_| "clang++".into());
    let output = Command::new(cc)
        .args(["-std=c++20", "-pthread"])
        .arg("-I")
        .arg(root.join("runtime"))
        .arg(root.join("tests/cpp/fatal_cancellation.cpp"))
        .arg("-o")
        .arg(&bin)
        .output()
        .expect("C++ compiler required");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut child = Command::new(bin).spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(status.success(), "runtime probe failed: {status}");
            break;
        }
        if Instant::now() >= deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("fatal cancellation deadlocked worker shutdown");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    std::fs::remove_dir_all(dir).unwrap();
}
