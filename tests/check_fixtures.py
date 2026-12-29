#!/usr/bin/env python3
"""Check every fixture with its declared companions and expected source outcome."""
import argparse
import os
from pathlib import Path
import subprocess
import shutil
import tempfile

ROOT = Path(__file__).resolve().parents[1]
# Fragments not in the native fixture registry still need their base sources.
COMPANIONS = {
    "counter_test_props.harc": ["counter_test.harc"],
    "counter_test_covers.harc": ["counter_test.harc"],
    "axilite_fuzz_test.harc": ["axilite_regs_test.harc"],
    "axilite_cov_test.harc": ["axilite_regs_test.harc"],
    "axilite_event_test.harc": ["axilite_regs_test.harc"],
    "axilite_sb_test.harc": ["axilite_regs_test.harc"],
}
# These fixtures intentionally fail the default source check and are retained by parser/codegen
# regressions (see docs/tbir-coverage.md). Require their precise rejection;
# accepting them, crashing, or failing for a different reason is a CI failure.
REJECTIONS = {
    "axi_agent.harc": "unresolved import `arc.stdlib.BusAxi4`",  # spec sketch: external placeholder imports
    "axilite_cov_test.harc": "E_NAME: unknown identifier `cov`",  # omitted covergroup member
    "axilite_event_test.harc": "E_NAME: unknown identifier `sb`",  # omitted scoreboard member
    "axilite_sb_test.harc": "E_NAME: unknown identifier `sb`",  # omitted scoreboard member
    # This fixture is exercised successfully by the opt-in SV simulation tests.
    "sv_integer_arithmetic_shift_test.harc": "E_SCALAR: `>>>` requires --integer-semantics sv",
    "sv_integer_constants_constraints_test.harc": "E_SCALAR: value -16 does not fit uint<64>",
    "sv_integer_constraint_captures_test.harc": "E_SCALAR: wrong-direction .trunc<16>() on a 9-bit value",
    "sv_integer_control_test.harc": "E_SCALAR: narrowing a 9-bit value to 8 bits requires an explicit cast or width method",
    "sv_integer_ports_test.harc": "E_SCALAR: narrowing a 9-bit value to 8 bits requires an explicit cast or width method",
    "sv_integer_relation_constraints_test.harc": "E_SCALAR: narrowing a 9-bit value to 8 bits requires an explicit cast or width method",
    "transactor_hookable_call_graph_edge_test.harc": "E_MEMBER: unknown method `produce_value` on `HelperCommon`",  # deliberately synthetic topo-sort input
}


def cases(root=ROOT):
    fixtures = root / "tests/fixtures"
    covered = set()
    result = []
    for line in (root / "tests/fixtures.tbl").read_text().splitlines():
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        columns = [column.strip() for column in line.split("|")]
        names = [columns[0] + ".harc"] + columns[3].split()
        result.append((names, None))
        covered.update(names)
    for path in sorted(fixtures.glob("*.harc")):
        if path.name not in covered:
            names = COMPANIONS.get(path.name, []) + [path.name]
            result.append((names, REJECTIONS.get(path.name)))
            covered.update(names)
    for names, _ in result:
        for name in names:
            if not (fixtures / name).is_file():
                raise ValueError(f"missing fixture input: {name}")
    for name in REJECTIONS:
        if not any(name in names and expected == REJECTIONS[name] for names, expected in result):
            raise ValueError(f"negative fixture lacks an explicit rejection case: {name}")
    return result


def accepted(status, output, expected):
    if expected is None:
        return status == 0
    flat = " ".join(output.replace("│", " ").split())
    return status == 1 and expected in flat


def format_fixtures(harc, fixtures, destination):
    """Preserve relative import paths and require formatting to be a fixed point."""
    shutil.copytree(fixtures, destination)
    failures = 0
    for source in sorted(fixtures.glob("*.harc")):
        first = subprocess.run([harc, "fmt", str(source)], text=True, capture_output=True)
        target = destination / source.name
        if first.returncode:
            print(f"::error file={source}::harc fmt failed\n{first.stderr}")
            failures += 1
            continue
        target.write_text(first.stdout)
        second = subprocess.run([harc, "fmt", str(target)], text=True, capture_output=True)
        if second.returncode or second.stdout != first.stdout:
            print(f"::error file={source}::harc fmt failed or is not idempotent\n{second.stderr}")
            failures += 1
    return failures


def check_cases(harc, fixtures, checks):
    failures = 0
    for names, expected in checks:
        command = [harc, "check"] + [str(fixtures / name) for name in names]
        run = subprocess.run(command, cwd=ROOT, env={**os.environ, "HARC_NO_LEARN": "1"}, text=True, capture_output=True)
        output = run.stdout + run.stderr
        if not accepted(run.returncode, output, expected):
            failures += 1
            print(f"::error file=tests/fixtures/{names[-1]}::unexpected check outcome (expected {expected or 'success'})")
            print(output)
    print(f"{len(checks) - failures}/{len(checks)} fixture cases passed; every .harc fixture covered")
    return failures


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--harc", default="target/release/harc")
    parser.add_argument("--round-trip", action="store_true", help="format every fixture twice, then check the formatted inputs")
    args = parser.parse_args()
    harc = str(Path(args.harc).resolve())
    checks = cases()
    fixtures = ROOT / "tests/fixtures"
    if args.round_trip:
        with tempfile.TemporaryDirectory(prefix="harc-fmt-") as directory:
            formatted = Path(directory) / "fixtures"
            failures = format_fixtures(harc, fixtures, formatted)
            return bool(failures + check_cases(harc, formatted, checks))
    return bool(check_cases(harc, fixtures, checks))


if __name__ == "__main__":
    raise SystemExit(main())
