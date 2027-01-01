#!/usr/bin/env python3
"""#945 end-to-end regressions; requires a built harc and Verilator.

Run: HARC=target/debug/harc python3 tests/run_fatal_cancellation.py
Each invocation has a deadline so a cancellation regression fails, not hangs.
"""
import os
from pathlib import Path
import subprocess
import signal
import tempfile

ROOT = Path(__file__).resolve().parent.parent
HARC = Path(os.environ.get("HARC", ROOT / "target/debug/harc")).resolve()


def main():
    with tempfile.TemporaryDirectory(prefix="harc-fatal-") as tmp:
        for codegen in ("v1", "tbir"):
            for mt in (False, True):
                for fixture, dut, top, expected in (
                    ("fatal_nested_helper_test", "top_counter", "Top",
                     "[cycle:7 FATAL] fatal raised from handler"),
                    ("fatal_multi_worker_test", "TlmDualReadInitiator", "TlmDualReadInitiator",
                     "FATAL] fatal raised from worker"),
                    ("fatal_parked_workers_test", "TlmDualReadInitiator", "TlmDualReadInitiator",
                     "FATAL] fatal raised with parked workers"),
                    ("fatal_qualified_worker_test", "TlmDualReadInitiator", "TlmDualReadInitiator",
                     "FATAL] fatal raised from worker"),
                ):
                    outdir = Path(tmp) / f"{fixture}-{codegen}-{mt}"
                    command = [str(HARC), "sim", "--codegen", codegen,
                               "--sv", str(ROOT / f"tests/dut/{dut}.sv"),
                               str(ROOT / f"tests/fixtures/{fixture}.harc"),
                               "--top", top, "--outdir", str(outdir)]
                    if mt:
                        command.append("--mt")
                    with subprocess.Popen(command, cwd=ROOT, text=True,
                                          stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                                          start_new_session=True) as process:
                        try:
                            output, _ = process.communicate(timeout=180)
                        except subprocess.TimeoutExpired:
                            # Kill the simulator/build descendants too, not only harc.
                            os.killpg(process.pid, signal.SIGKILL)
                            process.communicate()
                            raise AssertionError(f"cancellation timed out: {command}")
                    assert process.returncode != 0 and expected in output, output
                    assert "1 TESTS FAILED" in output, output
                    assert "UNREACHABLE" not in output, output
                    if mt and fixture != "fatal_nested_helper_test":
                        generated = "\n".join(p.read_text() for p in outdir.glob("*.cpp"))
                        if codegen == "v1":
                            assert generated.count("_workers.emplace_back") >= 2, "no real worker coverage"
                        else:
                            assert "std::thread _actor_worker" in generated, "no actor worker"
                            assert "2 actor scheduler(s)" in generated, "no multi-actor coverage"
                    print(f"PASS {fixture} {codegen} mt={mt}", flush=True)


if __name__ == "__main__":
    main()
