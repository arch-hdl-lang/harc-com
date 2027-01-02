#!/usr/bin/env python3
"""Exercise real runner dispatch with a fake compiler; no Verilator required."""
import collections
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import unittest

SCRIPTS = Path(__file__).resolve().parent


class FixtureShardingTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        tests = self.root / "tests"
        tests.mkdir()
        for name in ("fixture_sharding.sh", "run_fixtures.sh",
                     "run_cosim_fixtures.sh", "run_tbir_regression.sh"):
            shutil.copy2(SCRIPTS / name, tests / name)
        self.names = [f"fixture{i}" for i in range(9)]
        # Blank/comment lines must not affect shard assignment.
        (tests / "fixtures.tbl").write_text("# header\n\n" + "\n".join(
            f"{name}|Top|top.sv|||" for name in self.names) + "\n")
        (tests / "tbir_regression_fixtures.txt").write_text("# header\n\n" + "\n".join(
            f"{name}|Top|top.sv|-|{'fail' if name == 'fixture3' else 'pass'}"
            for name in self.names) + "\n")
        self.compiler = self.root / "fake-harc"
        self.compiler.write_text('''#!/usr/bin/env bash
name=""
regression=0
common=0
if [ -n "${FAKE_ARGV_LOG:-}" ]; then echo "$*" >>"$FAKE_ARGV_LOG"; fi
for arg in "$@"; do
    case "$arg" in
        common) common=1 ;;
        *.harc) name="${arg##*/}"; name="${name%.harc}" ;;
        --codegen) regression=1 ;;
    esac
done
if [ "$name" = "${FAKE_FAIL:-}" ] || { [ "$regression" = 1 ] && [ "$name" = fixture3 ]; }; then
    echo "1 TESTS FAILED"
    exit 1
fi
if [ "$common" = 1 ] && [[ " ${FAKE_REFUSE:-} " == *" $name "* ]]; then
    # Wrapped the way the real diagnostics are: gutter, and a split at a hyphen.
    printf '  \u00d7 layout does not yet support transactor-\\n  \u2502 state operation\\n' >&2
    exit "${FAKE_REFUSE_CODE:-1}"
fi
if [ "$name" = "${FAKE_BUILD_FAIL:-}" ]; then
    while [ "$1" != --outdir ]; do shift; done
    mkdir -p "$2/obj_dir"
    printf '  \u00d7 verilator build failed (status exit status: 2)\\n' >&2
    exit 1
fi
echo "ALL TESTS PASSED"
''')
        self.compiler.chmod(0o755)

    def run_runner(self, runner, **overrides):
        env = dict(os.environ)
        for key in ("SHARD_INDEX", "SHARD_COUNT", "HARC_SIM_EXTRA_ARGS",
                    "ARCH_BIN", "MT", "FAKE_FAIL", "TBIR_REGRESSION_OUT",
                    "FIXTURE_BUILD_ROOT", "CPP_SPLIT_LAYOUT", "FAKE_REFUSE",
                    "FAKE_REFUSE_CODE", "FAKE_ARGV_LOG", "FAKE_BUILD_FAIL"):
            env.pop(key, None)
        env.update(HARC=str(self.compiler), JOBS="2")
        env.update(overrides)
        return subprocess.run(["bash", f"tests/{runner}"], cwd=self.root,
                              env=env, capture_output=True, text=True, timeout=30)

    @staticmethod
    def passes(result):
        return re.findall(r"^  PASS  (\S+)", result.stdout, re.MULTILINE)

    def test_full_run_and_four_shards_cover_each_row_once(self):
        for runner in ("run_fixtures.sh", "run_cosim_fixtures.sh", "run_tbir_regression.sh"):
            with self.subTest(runner=runner):
                full = self.run_runner(runner)
                self.assertEqual(full.returncode, 0, full.stdout + full.stderr)
                self.assertEqual(self.passes(full), self.names)
                combined = []
                for index in range(4):
                    result = self.run_runner(runner, SHARD_INDEX=str(index), SHARD_COUNT="4")
                    self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                    self.assertEqual(self.passes(result), self.names[index::4])
                    combined += self.passes(result)
                self.assertEqual(collections.Counter(combined), collections.Counter(self.names))

    def test_bad_configuration_and_empty_shards_fail(self):
        configurations = [dict(SHARD_COUNT=count) for count in ("0", "-1", "abc", "", "04", "9999999999")]
        configurations += [dict(SHARD_INDEX=index, SHARD_COUNT="4")
                           for index in ("-1", "4", "abc", "", "01", "9999999999")]
        configurations += [dict(SHARD_INDEX="9", SHARD_COUNT="10")]
        for runner in ("run_fixtures.sh", "run_tbir_regression.sh"):
            for config in configurations:
                with self.subTest(runner=runner, config=config):
                    result = self.run_runner(runner, **config)
                    self.assertNotEqual(result.returncode, 0, result.stdout)
                    self.assertIn("error:", result.stderr)

    def test_failure_is_reported_only_by_owning_shard(self):
        for runner in ("run_fixtures.sh", "run_cosim_fixtures.sh", "run_tbir_regression.sh"):
            for index in range(4):
                with self.subTest(runner=runner, index=index):
                    result = self.run_runner(runner, SHARD_INDEX=str(index),
                                             SHARD_COUNT="4", FAKE_FAIL="fixture5")
                    self.assertEqual(result.returncode, 1 if index == 1 else 0,
                                     result.stdout + result.stderr)
                    if index == 1:
                        self.assertIn("FAIL  fixture5", result.stdout)

    def run_common(self, unsupported, **overrides):
        (self.root / "tests/tbir_common_layout_unsupported.txt").write_text(
            "# header\n\n" + "".join(f"{entry}\n" for entry in unsupported))
        return self.run_runner("run_tbir_regression.sh", CPP_SPLIT_LAYOUT="common", **overrides)

    def test_common_layout_requires_exactly_the_listed_refusals(self):
        refused = "fixture5 | layout does not yet support transactor-state operation"
        cases = {
            "listed refusal": ([refused], "fixture5", 0, "REFUSED  fixture5"),
            "unlisted refusal": ([], "fixture5", 1, "FAIL  fixture5"),
            "listed row that runs": ([refused], "", 1, "now runs under the common layout"),
            "different diagnostic": (["fixture5 | layout does not yet support wall-clock wait"],
                                     "fixture5", 1, "did not stop with the error"),
            "text from inside the error": (["fixture5 | does not yet support"], "fixture5", 1,
                                           "did not stop with the error"),
            "listed row that fails its test": (["fixture3 | does not yet support"], "", 1,
                                               "now runs under the common layout"),
        }
        for name, (unsupported, refuse, code, text) in cases.items():
            with self.subTest(name):
                result = self.run_common(unsupported, FAKE_REFUSE=refuse)
                self.assertEqual(result.returncode, code, result.stdout + result.stderr)
                self.assertIn(text, result.stdout)
        result = self.run_common([refused], FAKE_REFUSE="fixture5")
        self.assertIn("Result: 8 passed, 0 failed, 1 refused as listed", result.stdout)
        # The error text without a failing exit status is not a refusal.
        result = self.run_common([refused], FAKE_REFUSE="fixture5", FAKE_REFUSE_CODE="0")
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        # Without the layout the list is not read, and nothing is refused.
        result = self.run_runner("run_tbir_regression.sh", FAKE_REFUSE="fixture5")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(self.passes(result), self.names)

    def test_every_shard_rejects_a_bad_unsupported_list(self):
        cases = {
            "stale": (["gone | does not yet support"], "matches no row"),
            "no diagnostic": (["fixture5 |"], "has no diagnostic"),
            "duplicate": (["fixture5 | a", "fixture5 | b"], "more than once"),
            "missing struct": (["fixture5 [Other] | a"], "matches no row"),
        }
        for name, (unsupported, text) in cases.items():
            for index in range(4):
                with self.subTest(name, index=index):
                    result = self.run_common(unsupported, SHARD_INDEX=str(index), SHARD_COUNT="4")
                    self.assertEqual(result.returncode, 1, result.stdout)
                    self.assertIn(text, result.stderr)

    def test_an_entry_covers_only_the_struct_it_names(self):
        registry = self.root / "tests/tbir_regression_fixtures.txt"
        registry.write_text("fixture5|Top|top.sv|-|pass|-|-|One\nfixture5|Top|top.sv|-|pass|-|-|Two\n")
        error = "layout does not yet support transactor-state operation"
        both = [f"fixture5 [One] | {error}", f"fixture5 [Two] | {error}"]
        result = self.run_common(both, FAKE_REFUSE="fixture5")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        result = self.run_common(both[:1], FAKE_REFUSE="fixture5")
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("REFUSED  fixture5 [One]", result.stdout)
        self.assertIn("FAIL  fixture5 [Two]", result.stdout)

    def test_an_entry_cannot_hide_a_failed_build(self):
        for unsupported in ([], ["fixture5 | verilator build failed"]):
            with self.subTest(unsupported=unsupported):
                result = self.run_common(unsupported, FAKE_BUILD_FAIL="fixture5")
                self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
                self.assertIn("FAIL  fixture5", result.stdout)

    def test_missing_unsupported_list_fails(self):
        result = self.run_runner("run_tbir_regression.sh", CPP_SPLIT_LAYOUT="common")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("not found", result.stderr)

    def test_layout_selects_the_compiler_arguments(self):
        registry = self.root / "tests/tbir_regression_fixtures.txt"
        registry.write_text("fixture1|Top|top.sv|top.arch|pass\n")
        (self.root / "tests/dut").mkdir()
        (self.root / "tests/dut/top.arch").write_text("")
        log = self.root / "argv.log"
        def argv(**overrides):
            log.write_text("")
            result = self.run_runner("run_tbir_regression.sh", FAKE_ARGV_LOG=str(log),
                                     ARCH_BIN=str(self.compiler), **overrides)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            return log.read_text().splitlines()
        # The default mode runs the SV and ARCH sweeps and never splits.
        default = argv()
        self.assertEqual(len(default), 2)
        self.assertIn("--sv", default[0])
        self.assertIn("--dut", default[1])
        self.assertNotIn("--cpp-split", " ".join(default))
        (self.root / "tests/tbir_common_layout_unsupported.txt").write_text("")
        for layout in ("common", "self-contained"):
            with self.subTest(layout=layout):
                split = argv(CPP_SPLIT_LAYOUT=layout)
                self.assertEqual(len(split), 1)
                self.assertIn("--sv", split[0])
                self.assertIn(f"--cpp-split tests --cpp-split-layout {layout} ", split[0])

    def test_unknown_split_layout_fails(self):
        result = self.run_runner("run_tbir_regression.sh", CPP_SPLIT_LAYOUT="comon")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("CPP_SPLIT_LAYOUT must be", result.stderr)


if __name__ == "__main__":
    unittest.main()
