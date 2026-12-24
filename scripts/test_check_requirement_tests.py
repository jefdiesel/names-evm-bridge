#!/usr/bin/env python3
# SPDX-License-Identifier: MIT OR Apache-2.0
"""Tests for scripts/check-requirement-tests.py (stdlib unittest, offline).

    python3 -I scripts/test_check_requirement_tests.py

Each test writes a small repository into a temp dir (a REQUIREMENTS.md, a TESTS.md and one test file
per language) and runs the checker on it with --root, as a subprocess.
"""

import os
import subprocess
import sys
import tempfile
import unittest

CHECKER = os.path.join(os.path.dirname(os.path.abspath(__file__)), "check-requirement-tests.py")

REQUIREMENTS = """\
# Requirements

## Counts (hard requirements)

| Scope | Count |
|---|---:|
| In | 6 |

## RFP-022

| Id | RFP words | Scope | M | Today |
|---|---|---|---|---|
| F1 | "vault that escrows deposits" | In | 1 | PUB |
| F2 | "must not reveal its LEZ destination" | In | 1 | PUB |
| S1 | "independent third-party audit" | Desc | 8 | NS |
| Soft1 | "Committed amounts" | In: path only | 7 | DES |

## RFP-021

| Id | RFP words | Scope | M | Today |
|---|---|---|---|---|
| F1 | "Run the Ethereum light client" | In | 1 | PUB |
| Sup3\u20135 | docs: core module, consumer pattern, CLI | In | 7 | DES |
| Soft1\u20134 | not offered | Desc | \u2014 | NS |
"""

ROWS_022 = {
    "F1": "| F1 | vault escrows deposits | `src/lib.rs::escrow_works`<br>`vault/test/V.t.sol::test_Foo` | the vault holds it |",
    "F2": "| F2 | no LEZ destination | `web/x.test.mjs::a deposit names no destination`, `py/test_p.py::test_p` | no destination |",
    "S1": "| S1 | independent audit | descoped | Logos procures it |",
}
ROWS_021 = {
    "F1": "| F1 | light client in LEZ | `scripts/e2e.sh::<script>` | the script asserts |",
    "Sup3": "| Sup3 | core module docs | NO TEST | no test reads the document |",
    "Sup4": "| Sup4 | consumer pattern | `src/lib.rs::escrow_works` | x |",
    "Sup5": "| Sup5 | CLI docs | `vault/test/V.t.sol::invariant_supply` | x |",
}

FILES = {
    "src/lib.rs": """\
pub fn helper() {}

#[cfg(test)]
mod tests {
    /// A doc comment between the attribute and the function.
    #[test]
    #[should_panic(
        expected = "boom"
    )]
    fn escrow_works() {
        panic!("boom");
    }

    fn not_a_test() {}
}
""",
    "vault/test/V.t.sol": """\
contract VTest {
    function test_Foo() public {}
    function invariant_supply() public view {}
    function helperFoo() public {}
}
""",
    "web/x.test.mjs": """\
import test from "node:test";
test("a deposit names no destination", () => {});
it('single quoted title', () => {});
""",
    "py/test_p.py": """\
import unittest
class T(unittest.TestCase):
    def test_p(self):
        pass
""",
    "scripts/e2e.sh": "#!/bin/sh\ntest 1 = 1 || exit 1\n",
}


def tests_md(rows_022=None, rows_021=None, extra_022=(), extra_021=()):
    r22 = dict(ROWS_022, **(rows_022 or {}))
    r21 = dict(ROWS_021, **(rows_021 or {}))
    head = "| Id | Requirement | Tests | What the tests show |\n|---|---|---|---|\n"
    out = "# Hard requirements and their tests\n\nCounts: see the checker.\n\n## RFP-022\n\n" + head
    out += "".join(v + "\n" for v in r22.values() if v) + "".join(v + "\n" for v in extra_022)
    out += "\n## RFP-021\n\n" + head
    out += "".join(v + "\n" for v in r21.values() if v) + "".join(v + "\n" for v in extra_021)
    return out


class CheckerTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = self.tmp.name
        self.write("docs/REQUIREMENTS.md", REQUIREMENTS)
        for path, text in FILES.items():
            self.write(path, text)
        self.write("docs/rfp/TESTS.md", tests_md())

    def tearDown(self):
        self.tmp.cleanup()

    def write(self, rel, text):
        full = os.path.join(self.root, rel)
        os.makedirs(os.path.dirname(full), exist_ok=True)
        with open(full, "w", encoding="utf-8") as f:
            f.write(text)

    def run_checker(self, *args):
        p = subprocess.run([sys.executable, "-I", CHECKER, "--root", self.root, *args],
                           capture_output=True, text=True, encoding="utf-8", timeout=60)
        return p.returncode, p.stdout + p.stderr

    def assert_fails_with(self, text, *args):
        code, out = self.run_checker(*args)
        self.assertEqual(code, 1, out)
        self.assertIn(text, out)
        return out

    def test_good_table_passes_with_counts(self):
        code, out = self.run_checker()
        self.assertEqual(code, 0, out)
        self.assertIn("RFP-022: 3 rows for 3 hard requirements: 2 with a test, 0 NO TEST, 1 descoped", out)
        self.assertIn("RFP-021: 4 rows for 4 hard requirements: 3 with a test, 1 NO TEST, 0 descoped", out)
        self.assertIn("Total: 7 rows: 5 with a test, 1 NO TEST, 1 descoped; 7 test references checked", out)
        self.assertIn("RFP-021 Sup3: core module docs", out)
        self.assertNotIn("ERROR", out)
        self.assertTrue(out.rstrip().endswith("OK"), out)

    def test_soft_rows_are_not_hard_requirements(self):
        self.write("docs/rfp/TESTS.md", tests_md(extra_022=["| Soft1 | committed | NO TEST | x |"]))
        self.assert_fails_with("RFP-022 Soft1: row in docs/rfp/TESTS.md")

    def test_missing_row_fails(self):
        self.write("docs/rfp/TESTS.md", tests_md(rows_021={"Sup4": ""}))
        self.assert_fails_with("RFP-021 Sup4: hard requirement in docs/REQUIREMENTS.md has no row")

    def test_unknown_id_fails(self):
        self.write("docs/rfp/TESTS.md", tests_md(extra_022=["| F9 | made up | `src/lib.rs::escrow_works` | x |"]))
        self.assert_fails_with("RFP-022 F9: row in docs/rfp/TESTS.md")

    def test_duplicate_row_fails(self):
        self.write("docs/rfp/TESTS.md", tests_md(extra_021=[ROWS_021["F1"]]))
        self.assert_fails_with("RFP-021 F1: duplicate row")

    def test_renamed_rust_test_fails(self):
        self.write("src/lib.rs", FILES["src/lib.rs"].replace("fn escrow_works", "fn escrow_works_now"))
        self.assert_fails_with("`src/lib.rs::escrow_works`: no `fn escrow_works` in src/lib.rs")

    def test_renamed_solidity_test_fails_even_as_a_longer_name(self):
        self.write("vault/test/V.t.sol", FILES["vault/test/V.t.sol"].replace("test_Foo()", "test_FooBar()"))
        self.assert_fails_with("`vault/test/V.t.sol::test_Foo`: no `function test_Foo(`")

    def test_renamed_js_title_fails(self):
        self.write("web/x.test.mjs", FILES["web/x.test.mjs"].replace("names no destination", "names none"))
        self.assert_fails_with('no test("a deposit names no destination")')

    def test_renamed_python_test_fails(self):
        self.write("py/test_p.py", FILES["py/test_p.py"].replace("def test_p(", "def test_q("))
        self.assert_fails_with("no `def test_p(` in py/test_p.py")

    def test_missing_script_fails(self):
        os.remove(os.path.join(self.root, "scripts/e2e.sh"))
        self.assert_fails_with("`scripts/e2e.sh::<script>`: no file scripts/e2e.sh")

    def test_a_rust_function_without_test_attribute_fails(self):
        self.write("docs/rfp/TESTS.md", tests_md(rows_021={"Sup4": "| Sup4 | x | `src/lib.rs::not_a_test` | x |"}))
        self.assert_fails_with("`fn not_a_test` in src/lib.rs has no #[test]")

    def test_a_solidity_helper_is_not_a_test(self):
        self.write("docs/rfp/TESTS.md", tests_md(rows_021={"Sup4": "| Sup4 | x | `vault/test/V.t.sol::helperFoo` | x |"}))
        self.assert_fails_with("helperFoo is not a forge test or invariant function")

    def test_a_path_outside_the_repository_fails(self):
        self.write("docs/rfp/TESTS.md", tests_md(rows_021={"Sup4": "| Sup4 | x | `../src/lib.rs::escrow_works` | x |"}))
        self.assert_fails_with("is not a repository-relative path")

    def test_a_row_with_no_state_fails(self):
        self.write("docs/rfp/TESTS.md", tests_md(rows_021={"Sup4": "| Sup4 | x | to do | x |"}))
        self.assert_fails_with("the tests column has no test, `NO TEST` or `descoped`")

    def test_tests_and_no_test_in_one_row_fail(self):
        row = "| Sup4 | x | `src/lib.rs::escrow_works` NO TEST | x |"
        self.write("docs/rfp/TESTS.md", tests_md(rows_021={"Sup4": row}))
        self.assert_fails_with("the tests column mixes tests and NO TEST")

    def test_no_test_row_is_listed_and_passes_without_strict(self):
        self.write("docs/rfp/TESTS.md", tests_md(rows_022={"F2": "| F2 | no LEZ destination | NO TEST | write one |"}))
        code, out = self.run_checker()
        self.assertEqual(code, 0, out)
        self.assertIn("NO TEST rows (2):", out)
        self.assertIn("  RFP-022 F2: no LEZ destination", out)
        self.assertIn("  RFP-021 Sup3: core module docs", out)

    def test_no_test_row_fails_with_strict(self):
        self.write("docs/rfp/TESTS.md", tests_md(rows_022={"F2": "| F2 | no LEZ destination | NO TEST | write one |"}))
        out = self.assert_fails_with("FAIL (--strict): 2 NO TEST row(s)", "--strict")
        self.assertIn("  RFP-022 F2: no LEZ destination", out)

    def test_strict_passes_when_every_row_has_a_test(self):
        self.write("docs/rfp/TESTS.md", tests_md(rows_021={"Sup3": "| Sup3 | docs | `scripts/e2e.sh::<script>` | x |"}))
        code, out = self.run_checker("--strict")
        self.assertEqual(code, 0, out)


if __name__ == "__main__":
    unittest.main()
