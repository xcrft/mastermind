"""Question card contracts for the lab ledger helper; stdlib only, no model calls."""

from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest.mock import patch
import hashlib
import importlib.util
import io
import json
import os
import re
import stat
import sys
import tempfile
import unittest


HELPER = (Path(__file__).resolve().parents[2] / "skills/workflow/"
          "mastermind-lab-ledger/scripts/lab_ledger.py")
SPEC = importlib.util.spec_from_file_location("lab_ledger", HELPER)
lab = importlib.util.module_from_spec(SPEC)
previous_bytecode_policy = sys.dont_write_bytecode
sys.dont_write_bytecode = True
try:
    SPEC.loader.exec_module(lab)
finally:
    sys.dont_write_bytecode = previous_bytecode_policy


PLAN_VALUES = {
    "Prediction": "Recall rises by two points.",
    "Control": "Baseline ranker.",
    "Treatment": "Baseline ranker plus the reranker.",
    "Cohort and split": "All 400 queries, five folds.",
    "Fit exposure": "Folds one to four fit; fold five scores.",
    "Metric and operating point": "Recall at 10.",
    "Useful effect": "At least +1.0 point.",
    "Stop rules": "Stop after three crashes.",
}
ROW_TEMPLATE = "| {n} | 2026-12-19T10:{n:02d}Z | {outcome} | {evidence} | {fix} |"


def row(n, outcome, evidence="", fix="resume"):
    return ROW_TEMPLATE.format(n=n, outcome=outcome, evidence=evidence, fix=fix)


def card_text(card_id="Q001", *, verdict="unmeasured", claim="routine", review="none", frozen=True,
              plan=None, run="Run it.", rows=(), result="", decision="", reviewer="", recomputed="",
              eol="\n"):
    values = dict(PLAN_VALUES, **(plan or {}))
    plan_lines = [f"- {key}: {value}" for key, value in values.items()]
    digest = lab.plan_digest(plan_lines) if frozen else ""
    lines = [
        "---", f"id: {card_id}", "question: Does the reranker help?", f"verdict: {verdict}",
        f"claim: {claim}", f"review: {review}", f"frozen_plan_sha256: {digest}", "---", "",
        f"# {card_id} | Does the reranker help?", "", "## Plan", "", *plan_lines, "",
        "## Run", "", run, "", "## Attempts", "",
        "| # | UTC | Outcome | Evidence or error | Fix and resume point |", "|---|---|---|---|---|",
        *rows, "", "## Decision", "", f"- Result: {result}", f"- Decision: {decision}", "",
        "## Independent check", "", f"- Reviewer: {reviewer}", f"- Recomputed: {recomputed}",
        "- Discrepancies:", "",
    ]
    return eol.join(lines)


def invoke(*argv):
    out, err = io.StringIO(), io.StringIO()
    with redirect_stdout(out), redirect_stderr(err):
        code = lab.main(list(argv))
    return code, out.getvalue(), err.getvalue()


class LabTestCase(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory(prefix="lab-ledger-test-")
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        self.dir = self.root / "lab"
        self.dir.mkdir()

    def write(self, name, text, newline=""):
        path = self.dir / name
        with open(path, "w", encoding="utf-8", newline=newline) as handle:
            handle.write(text)
        return path

    def card(self, number=1, **fields):
        card_id = f"Q{number:03d}"
        return self.write(f"{card_id}-card.md", card_text(card_id, **fields))

    def codes(self, path, *extra):
        code, out, _ = invoke("check", str(path), *extra)
        found = [line.split(": ", 2)[1] for line in out.splitlines()]
        self.assertEqual(code, 1 if found else 0)
        return found


class NewCommandTests(LabTestCase):
    def test_creates_the_next_free_number_and_prints_the_path(self):
        self.card(2)
        code, out, _ = invoke("new", "--dir", str(self.dir), "Does the reranker help?")
        self.assertEqual(code, 0)
        created = self.dir / "Q003-does-the-reranker-help.md"
        self.assertEqual(out.strip(), str(created))
        self.assertTrue(created.is_file())

    def test_creates_the_directory_and_starts_at_one(self):
        target = self.root / "fresh" / "lab"
        code, out, _ = invoke("new", "--dir", str(target), "First question")
        self.assertEqual(code, 0)
        self.assertEqual(out.strip(), str(target / "Q001-first-question.md"))

    def test_new_card_passes_check_as_a_draft(self):
        invoke("new", "--dir", str(self.dir), "Does it help?")
        self.assertEqual(invoke("check", "--dir", str(self.dir))[:2], (0, ""))
        _, out, _ = invoke("status", "--dir", str(self.dir))
        self.assertIn("Q001 draft unmeasured routine none", out)

    def test_new_card_carries_its_id_and_question(self):
        invoke("new", "--dir", str(self.dir), "Does it   help?")
        text = (self.dir / "Q001-does-it-help.md").read_text(encoding="utf-8")
        self.assertIn("\nid: Q001\n", text)
        self.assertIn("\nquestion: Does it help?\n", text)
        self.assertIn("\n# Q001 | Does it help?\n", text)
        self.assertNotIn("{id}", text)
        self.assertNotIn("{question}", text)

    def test_new_exits_two_when_the_template_cannot_be_read(self):
        with patch.object(lab, "TEMPLATE", self.root / "missing.md"):
            code, _, err = invoke("new", "--dir", str(self.dir), "A question")
        self.assertEqual(code, 2)
        self.assertTrue(err)
        self.assertEqual(os.listdir(self.dir), [])

    def test_never_overwrites_an_existing_file(self):
        taken = self.card(1)
        before = taken.read_bytes()
        with patch.object(lab, "next_number", return_value=1):
            code, _, err = invoke("new", "--dir", str(self.dir), "card")
        self.assertEqual(code, 2)
        self.assertIn("already exists", err)
        self.assertEqual(taken.read_bytes(), before)

    def test_slug_rule(self):
        cases = {
            "Does A/B help?!": "does-a-b-help",
            "  ---  ": "question",
            "Ünïcode only": "n-code-only",
            "x" * 60: "x" * 40,
            "a" * 39 + " bcd": "a" * 39,
        }
        for question, slug in cases.items():
            with self.subTest(question=question):
                self.assertEqual(lab.slugify(question), slug)

    def test_empty_question_is_a_usage_error(self):
        self.assertEqual(invoke("new", "--dir", str(self.dir), "   ")[0], 2)

    def test_template_has_every_required_header_key_and_section(self):
        template = lab.TEMPLATE.read_text(encoding="utf-8")
        self.assertTrue(template.startswith("---\n"))
        for key in lab.HEADER_KEYS:
            self.assertIn(f"\n{key}:", template)
        for section in lab.REQUIRED_SECTIONS:
            self.assertEqual(template.count(f"\n## {section}\n"), 1)


class FreezeTests(LabTestCase):
    def test_explicit_directory_selects_the_named_card_for_freeze_and_check(self):
        chosen = self.card(frozen=False)
        other = self.root / chosen.name
        other.write_text(card_text(frozen=False), encoding="utf-8")
        before = other.read_bytes()
        self.addCleanup(os.chdir, os.getcwd())
        os.chdir(self.root)
        self.assertEqual(invoke("freeze", "--dir", "lab", chosen.name)[0], 0)
        self.assertEqual(other.read_bytes(), before)
        self.assertIn("Q001 frozen", invoke("status")[1])
        other.write_text("invalid", encoding="utf-8")
        self.assertEqual(invoke("check", "--dir", "lab", chosen.name)[0], 0)
        self.assertEqual(invoke("check", "lab/" + chosen.name)[0], 0)

    def test_stores_the_digest_of_the_normalized_plan_and_nothing_else(self):
        text = card_text(frozen=False, plan={"Prediction": "a  ", "Control": "b\t"})
        path = self.write("Q001-card.md", text)
        self.assertEqual(invoke("freeze", str(path))[0], 0)
        normalized = ["- Prediction: a", "- Control: b"] + [
            f"- {key}: {value}" for key, value in PLAN_VALUES.items() if key not in ("Prediction", "Control")]
        digest = hashlib.sha256("\n".join(normalized).encode("utf-8")).hexdigest()
        self.assertEqual(path.read_text(encoding="utf-8"),
                         text.replace("frozen_plan_sha256: \n", f"frozen_plan_sha256: {digest}\n"))

    def test_keeps_header_spacing_and_crlf_line_endings(self):
        text = card_text(frozen=False, eol="\r\n").replace("frozen_plan_sha256: ", "  frozen_plan_sha256:\t ")
        path = self.write("Q001-card.md", text)
        before = path.read_bytes()
        self.assertEqual(invoke("freeze", str(path))[0], 0)
        self.assertEqual(re.sub(rb"[0-9a-f]{64}", b"", path.read_bytes(), count=1), before)
        self.assertEqual(self.codes(path), [])

    def test_plan_incomplete_names_the_unfilled_keys(self):
        path = self.card(frozen=False, plan={"Control": "", "Stop rules": ""})
        before = path.read_bytes()
        code, out, _ = invoke("freeze", str(path))
        self.assertEqual(code, 1)
        self.assertIn("plan_incomplete", out)
        self.assertIn("Control, Stop rules", out)
        self.assertEqual(path.read_bytes(), before)

    def test_plan_incomplete_for_each_of_the_eight_keys(self):
        self.assertEqual(len(lab.PLAN_KEYS), 8)
        for key in lab.PLAN_KEYS:
            with self.subTest(key):
                path = self.card(frozen=False, plan={key: ""})
                code, out, _ = invoke("freeze", str(path))
                self.assertEqual(code, 1)
                self.assertIn(f"plan_incomplete: the Plan has no value for {key}\n", out)

    def test_check_reports_an_incomplete_plan_under_a_stored_digest(self):
        path = self.card(plan={"Useful effect": ""})
        self.assertEqual(self.codes(path), ["plan_incomplete"])
        self.assertEqual(invoke("freeze", str(path))[0], 1)

    def test_a_leading_indent_in_the_plan_changes_the_digest(self):
        plan = "".join(f"- {key}: {value}\n" for key, value in PLAN_VALUES.items())
        text = card_text(frozen=False).replace("## Plan\n\n", "## Plan\n\nFill every key.\n\n")
        path = self.write("Q001-card.md", text)
        invoke("freeze", str(path))
        expected = hashlib.sha256(("Fill every key.\n\n" + plan.rstrip("\n")).encode("utf-8")).hexdigest()
        self.assertIn(f"\nfrozen_plan_sha256: {expected}\n", path.read_text(encoding="utf-8"))
        path.write_text(path.read_text(encoding="utf-8").replace("\nFill every key.", "\n Fill every key."),
                        encoding="utf-8")
        self.assertEqual(self.codes(path), ["plan_changed_after_freeze"])
        self.assertNotEqual(
            hashlib.sha256((" Fill every key.\n\n" + plan.rstrip("\n")).encode("utf-8")).hexdigest(), expected)

    @unittest.skipUnless(os.name == "posix", "file modes are POSIX only")
    def test_freeze_keeps_the_file_mode(self):
        path = self.card(frozen=False)
        path.chmod(0o640)
        self.assertEqual(invoke("freeze", str(path))[0], 0)
        self.assertEqual(stat.S_IMODE(path.stat().st_mode), 0o640)

    def test_a_failed_write_leaves_the_card_and_no_temporary_file(self):
        path = self.card(frozen=False)
        before = path.read_bytes()
        listing = sorted(os.listdir(self.dir))
        with patch.object(lab.os, "replace", side_effect=OSError("disk full")):
            code, _, err = invoke("freeze", str(path))
        self.assertEqual(code, 2)
        self.assertIn("disk full", err)
        self.assertEqual(path.read_bytes(), before)
        self.assertEqual(sorted(os.listdir(self.dir)), listing)

    @unittest.skipUnless(os.name == "posix", "creating symlinks may require privileges on Windows")
    def test_freeze_does_not_replace_a_symbolic_link(self):
        target = self.root / "original.md"
        target.write_text(card_text(frozen=False), encoding="utf-8")
        before = target.read_bytes()
        link = self.dir / "Q001-linked.md"
        link.symlink_to(target)
        self.assertEqual(invoke("freeze", str(link))[0], 1)
        self.assertTrue(link.is_symlink())
        self.assertEqual(target.read_bytes(), before)
        target.unlink()
        self.assertIn("card_unreadable", invoke("status", "--dir", str(self.dir))[1])

    def test_freeze_cannot_push_a_readable_card_over_the_size_limit(self):
        draft = card_text(frozen=False)
        path = self.write("Q001-card.md", draft + "x" * (lab.MAX_CARD_BYTES - len(draft.encode())))
        before = path.read_bytes()
        self.assertEqual(self.codes(path), [])
        code, out, _ = invoke("freeze", str(path))
        self.assertEqual(code, 1)
        self.assertIn("card_unreadable", out)
        self.assertEqual(path.read_bytes(), before)

    def test_refuses_a_card_that_already_has_an_attempt(self):
        path = self.card(frozen=False, rows=[row(1, "failed", "boom")])
        before = path.read_bytes()
        code, out, _ = invoke("freeze", str(path))
        self.assertEqual((code, "plan_not_frozen" in out), (1, True))
        self.assertEqual(path.read_bytes(), before)

    def test_freezing_an_unchanged_frozen_card_writes_nothing(self):
        path = self.card()
        before = path.read_bytes()
        with patch.object(lab, "atomic_write") as write:
            self.assertEqual(invoke("freeze", str(path))[0], 0)
        write.assert_not_called()
        self.assertEqual(path.read_bytes(), before)

    def test_refuses_to_replace_the_digest_of_a_changed_plan(self):
        path = self.card()
        original = path.read_text(encoding="utf-8")
        path.write_text(original.replace("Recall at 10.", "Recall at 20."), encoding="utf-8")
        before = path.read_bytes()
        code, out, _ = invoke("freeze", str(path))
        self.assertEqual(code, 1)
        self.assertIn("plan_changed_after_freeze", out)
        self.assertEqual(path.read_bytes(), before)

    def test_missing_card_is_a_usage_error(self):
        self.assertEqual(invoke("freeze", str(self.dir / "Q009-none.md"))[0], 2)

    def test_unreadable_card_is_refused_without_a_write(self):
        path = self.write("Q001-card.md", "---\nid: Q001\n")
        code, out, _ = invoke("freeze", str(path))
        self.assertEqual(code, 1)
        self.assertIn("header_invalid", out)


class PlanDigestTests(LabTestCase):
    def digest(self, path):
        return lab.parse_card(path)[0].digest

    def test_run_section_crlf_and_trailing_whitespace_leave_the_digest(self):
        base = card_text()
        stored = lab.parse_card(self.write("Q001-a.md", base))[0].digest
        variants = {
            "run": base.replace("Run it.", "Run it twice.\n\nMore text."),
            "crlf": base.replace("\n", "\r\n"),
            "trailing": base.replace("- Control: Baseline ranker.", "- Control: Baseline ranker.  \t"),
            "blank edges": base.replace("## Plan\n\n", "## Plan\n\n\n").replace("\n\n## Run", "\n\n\n\n## Run"),
        }
        for name, text in variants.items():
            with self.subTest(name):
                card = lab.parse_card(self.write("Q001-b.md", text))[0]
                self.assertEqual(lab.plan_digest(card.sections["Plan"]), stored)
                self.assertEqual(self.codes(self.dir / "Q001-b.md"), [])

    def test_a_plan_edit_is_reported_after_the_freeze(self):
        path = self.card()
        for old, new in (("+1.0 point", "+2.0 points"), ("Recall at 10.", "Recall at 20.")):
            with self.subTest(new=new):
                path.write_text(card_text().replace(old, new), encoding="utf-8")
                self.assertEqual(self.codes(path), ["plan_changed_after_freeze"])


class FindingCodeTests(LabTestCase):
    def test_card_unreadable_for_invalid_utf8_and_oversize(self):
        invalid = self.dir / "Q001-bad.md"
        invalid.write_bytes(b"---\xff\n")
        huge = self.dir / "Q002-huge.md"
        huge.write_bytes(b"x" * (lab.MAX_CARD_BYTES + 1))
        self.assertEqual(self.codes(invalid), ["card_unreadable"])
        self.assertEqual(self.codes(huge), ["card_unreadable"])

    def test_a_card_of_exactly_one_mebibyte_is_read(self):
        text = card_text(run="x" * 10)
        padded = text.replace("x" * 10, "x" * (lab.MAX_CARD_BYTES - len(text.encode()) + 10))
        self.assertEqual(len(padded.encode()), lab.MAX_CARD_BYTES)
        self.assertEqual(self.codes(self.write("Q001-edge.md", padded)), [])

    def test_header_invalid(self):
        good = card_text()
        digest = re.search(r"frozen_plan_sha256: ([0-9a-f]{64})", good).group(1)
        self.assertNotEqual(digest, digest.upper())
        broken = {
            "no opening fence": good[4:],
            "no closing fence": good.replace("---\n\n# Q001", "\n# Q001"),
            "unknown key": good.replace("claim: routine", "claim: routine\ncolour: red"),
            "repeated key": good.replace("claim: routine", "claim: routine\nclaim: routine"),
            "missing key": good.replace("review: none\n", ""),
            "bad line": good.replace("claim: routine", "claim routine"),
            "bad verdict": good.replace("verdict: unmeasured", "verdict: won"),
            "bad claim": good.replace("claim: routine", "claim: loud"),
            "bad review": good.replace("review: none", "review: maybe"),
            "id mismatch": good.replace("id: Q001", "id: Q002"),
            "short id": good.replace("id: Q001", "id: Q01"),
            "empty question": good.replace("question: Does the reranker help?", "question:"),
            "short digest": good.replace("frozen_plan_sha256: ", "frozen_plan_sha256: abc ", 1),
            "uppercase digest": good.replace(digest, digest.upper()),
        }
        for name, text in broken.items():
            with self.subTest(name):
                self.assertIn("header_invalid", self.codes(self.write("Q001-card.md", text)))

    def test_section_invalid_for_a_missing_or_repeated_required_section(self):
        good = card_text()
        broken = {
            "missing attempts": good.replace("## Attempts", "## Tries"),
            "repeated decision": good + "\n## Decision\n\n- Result:\n",
            "missing check": good.replace("## Independent check", "### Independent check"),
        }
        for name, text in broken.items():
            with self.subTest(name):
                self.assertEqual(self.codes(self.write("Q001-card.md", text)), ["section_invalid"])

    def test_other_headings_are_free_text(self):
        text = card_text().replace("## Run", "## Notes\n\n## Run")
        self.assertEqual(self.codes(self.write("Q001-card.md", text)), [])

    def test_conflicting_card_fields_do_not_silently_pick_the_first_value(self):
        draft = card_text(frozen=False).replace("- Control:", "- Control: different\n- Control:")
        path = self.write("Q001-card.md", draft)
        self.assertEqual(invoke("freeze", str(path))[0], 1)
        self.assertEqual(path.read_text(encoding="utf-8"), draft)
        reviewed = card_text(verdict="refuted", result="loss", decision="stop", claim="promoted",
                             review="match", reviewer="agent", recomputed="loss",
                             rows=[row(1, "measured", "`scores`")])
        for key in ("Result", "Recomputed"):
            with self.subTest(key=key):
                text = reviewed.replace(f"- {key}: loss", f"- {key}: loss\n- {key}: win")
                self.assertEqual(self.codes(self.write("Q001-card.md", text)), ["section_invalid"])

    def test_plan_not_frozen_for_an_attempt_on_an_unfrozen_card(self):
        path = self.card(frozen=False, rows=[row(1, "failed", "boom")])
        self.assertEqual(self.codes(path), ["plan_not_frozen"])

    def test_plan_changed_after_freeze(self):
        path = self.write("Q001-card.md", card_text().replace("Recall at 10.", "Recall at 5."))
        self.assertEqual(self.codes(path), ["plan_changed_after_freeze"])

    def test_attempt_invalid_boundaries(self):
        good = row(1, "failed", "boom")
        broken = {
            "number gap": [row(2, "failed", "boom")],
            "number repeated": [good, row(1, "failed", "boom")],
            "bad timestamp": [good.replace("2026-12-19T10:01Z", "2026-12-19 10:01")],
            "impossible date": [good.replace("2026-12-19", "2026-13-19")],
            "unknown outcome": [row(1, "done", "boom")],
            "empty failed evidence": [row(1, "failed", "")],
            "empty measured evidence": [row(1, "measured", "")],
            "measured without path": [row(1, "measured", "recall 0.4")],
            "running before the last": [row(1, "running", "out"), row(2, "failed", "boom")],
            "short row": ["| 1 | 2026-12-19T10:01Z | failed |"],
            "leading zero in the number": [good.replace("| 1 |", "| 01 |")],
            "six cells from an unescaped pipe": ["| 1 | 2026-12-19T10:01Z | failed | a | b | c |"],
        }
        for name, rows in broken.items():
            with self.subTest(name):
                self.assertEqual(self.codes(self.card(rows=rows)), ["attempt_invalid"])

    def test_attempt_rows_accept_seconds_and_a_running_last_row(self):
        rows = [row(1, "failed", "boom").replace("10:01Z", "10:01:30Z"), row(2, "running", "`out/`")]
        self.assertEqual(self.codes(self.card(rows=rows)), [])

    def test_attempt_still_running_with_a_verdict_or_a_decision(self):
        measured = row(1, "measured", "`out/scores.json`")
        running = row(2, "running", "`out2/`")
        with_verdict = self.card(verdict="supported", result="done", rows=[measured, running])
        with_decision = self.card(2, decision="stop", rows=[row(1, "running", "`out2/`")])
        self.assertEqual(self.codes(with_verdict), ["attempt_still_running"])
        self.assertEqual(self.codes(with_decision), ["attempt_still_running"])

    def test_verdict_without_measurement(self):
        failed_only = self.card(verdict="refuted", result="r", rows=[row(1, "failed", "boom")])
        self.assertEqual(self.codes(failed_only), ["verdict_without_measurement"])
        no_rows = self.card(2, verdict="supported", result="r")
        self.assertEqual(self.codes(no_rows), ["verdict_without_measurement"])

    def test_a_measured_row_without_a_path_under_a_verdict_breaks_two_rules(self):
        path = self.card(verdict="supported", result="r", rows=[row(1, "measured", "recall 0.4")])
        self.assertEqual(self.codes(path), ["attempt_invalid", "verdict_without_measurement"])

    def test_a_table_without_its_header_row_keeps_every_attempt(self):
        table = "| # | UTC | Outcome | Evidence or error | Fix and resume point |\n|---|---|---|---|---|\n"
        failed = row(1, "failed", "boom")
        frozen = self.write("Q001-card.md", card_text(rows=[failed]).replace(table, ""))
        self.assertEqual(self.codes(frozen), [])
        _, out, _ = invoke("status", "--dir", str(self.dir))
        self.assertIn("Q001 frozen unmeasured routine none  #1 failed boom", out)
        unfrozen = self.write("Q002-card.md", card_text("Q002", frozen=False, rows=[failed]).replace(table, ""))
        self.assertEqual(self.codes(unfrozen), ["plan_not_frozen"])
        stray = self.write("Q003-card.md", card_text("Q003", rows=[failed]).replace(table, "| note |\n" + table))
        self.assertEqual(self.codes(stray), ["attempt_invalid"])
        self.assertEqual(lab.parse_card(stray)[0].attempts[1][2], "failed")

    def test_optional_outer_pipes_cannot_hide_attempts_or_make_separators_attempts(self):
        table = "# | UTC | Outcome | Evidence | Fix\n| :--- | --- | --- | --- | ---:"
        failed = "1 | 2026-12-19T10:01Z | failed | disk full | retry"
        path = self.card(frozen=False, rows=[failed])
        self.assertEqual(self.codes(path), ["plan_not_frozen"])
        self.assertEqual(invoke("freeze", str(path))[0], 1)
        path = self.card(rows=[table, failed, "2 | 2026-12-19T10:04Z | running | out | run |"],
                         decision="stop")
        self.assertEqual(self.codes(path), ["attempt_still_running"])

    def test_an_empty_table_row_is_not_a_separator(self):
        self.assertIn("attempt_invalid", self.codes(self.card(rows=["| | | | | |"])))

    def test_a_note_with_a_pipe_among_the_attempts_is_reported_as_a_row(self):
        note = "Reran with `sort | uniq` on the ids."
        path = self.card(rows=[row(1, "failed", "boom"), note])
        self.assertEqual(self.codes(path), ["attempt_invalid"])

    def test_an_escaped_pipe_stays_inside_its_cell(self):
        command = "rerun `python run.py \\| tee log`"
        with_pipe = row(1, "failed", "boom").replace("| resume |", f"| {command} |")
        path = self.card(1, rows=[with_pipe])
        self.assertEqual(self.codes(path), [])
        self.assertEqual(lab.parse_card(path)[0].attempts, [
            ["1", "2026-12-19T10:01Z", "failed", "boom", "rerun `python run.py | tee log`"]])
        bare = self.card(2, rows=[with_pipe.rstrip("|").rstrip()])
        self.assertEqual(lab.parse_card(bare)[0].attempts, lab.parse_card(path)[0].attempts)

    def test_result_missing(self):
        path = self.card(verdict="supported", rows=[row(1, "measured", "`out/scores.json`")])
        self.assertEqual(self.codes(path), ["result_missing"])

    def test_a_measured_loss_with_a_result_is_clean(self):
        path = self.card(verdict="refuted", result="-0.4 points", decision="drop it",
                         rows=[row(1, "measured", "`out/scores.json` stop rule 2")])
        self.assertEqual(self.codes(path), [])

    def test_claim_without_verdict(self):
        promoted = self.card(claim="promoted")
        reviewed = self.card(2, review="match", reviewer="r", recomputed="x")
        self.assertIn("claim_without_verdict", self.codes(promoted))
        self.assertEqual(self.codes(reviewed), ["claim_without_verdict"])


class ReviewGateTests(LabTestCase):
    MEASURED = [row(1, "measured", "`out/scores.json`")]

    def measured(self, **fields):
        return self.card(verdict="supported", result="+1.2 points", rows=self.MEASURED, **fields)

    def test_promoted_without_review_is_pending(self):
        self.assertEqual(self.codes(self.measured(claim="promoted")), ["review_pending"])

    def test_mismatch_and_could_not_verify_are_not_passed(self):
        for number, review in enumerate(("mismatch", "could_not_verify"), start=1):
            with self.subTest(review):
                path = self.card(number, verdict="supported", result="r", rows=self.MEASURED,
                                 claim="promoted", review=review, reviewer="agent", recomputed="figures")
                self.assertEqual(self.codes(path), ["review_not_passed"])

    def test_review_record_missing_without_reviewer_or_recomputed(self):
        for number, fields in enumerate(({"recomputed": "x"}, {"reviewer": "r"}, {}), start=1):
            with self.subTest(fields):
                path = self.card(number, verdict="supported", result="r", rows=self.MEASURED,
                                 claim="promoted", review="match", **fields)
                self.assertEqual(self.codes(path), ["review_record_missing"])

    def test_routine_card_with_no_review_has_no_finding(self):
        self.assertEqual(self.codes(self.measured()), [])

    def test_promoted_card_with_a_match_and_a_record_has_no_finding(self):
        path = self.measured(claim="promoted", review="match", reviewer="fresh agent", recomputed="recall 0.41")
        self.assertEqual(self.codes(path), [])


class EvidenceTests(LabTestCase):
    def setUp(self):
        super().setUp()
        self.card(verdict="supported", result="r", rows=[row(1, "measured", "`out/scores.json`")])
        self.path = self.dir / "Q001-card.md"

    def test_missing_evidence_is_reported_only_with_the_flag(self):
        self.assertEqual(self.codes(self.path), [])
        self.assertEqual(self.codes(self.path, "--evidence", "--root", str(self.root)), ["evidence_missing"])

    def test_existing_evidence_passes(self):
        (self.root / "out").mkdir()
        (self.root / "out" / "scores.json").write_text("{}", encoding="utf-8")
        self.assertEqual(self.codes(self.path, "--evidence", "--root", str(self.root)), [])

    def test_a_path_that_leaves_the_root_does_not_count(self):
        outside = self.root / "outside.json"
        outside.write_text("{}", encoding="utf-8")
        text = self.path.read_text(encoding="utf-8").replace("out/scores.json", "../outside.json")
        self.path.write_text(text, encoding="utf-8")
        inner = self.root / "inner"
        inner.mkdir()
        self.assertEqual(self.codes(self.path, "--evidence", "--root", str(inner)), ["evidence_missing"])

    def test_unresolvable_evidence_does_not_abort_or_hide_other_findings(self):
        names = ["bad\0path", "x" * 5000, "missing"]
        evidence = " ".join(f"`{name}`" for name in names)
        path = self.card(2, rows=[row(1, "measured", evidence)])
        code, out, _ = invoke("check", str(path), "--evidence", "--root", str(self.root), "--json")
        self.assertEqual(code, 1)
        self.assertEqual([f["code"] for f in json.loads(out)["findings"]], ["evidence_missing"] * len(names))

    @unittest.skipUnless(os.name == "posix", "creating symlinks may require privileges on Windows")
    def test_evidence_must_exist_before_and_after_resolving_links(self):
        (self.dir / "loop").symlink_to("loop")
        (self.dir / "outside").symlink_to(self.root)
        (self.dir / "inside").symlink_to(self.path)
        paths = "`loop` `outside` `inside` `missing/../inside` `inside/`"
        path = self.card(2, rows=[row(1, "measured", paths)])
        self.assertEqual(self.codes(path, "--evidence", "--root", str(self.dir)), ["evidence_missing"] * 4)

    def test_failed_rows_are_not_checked_for_evidence(self):
        path = self.card(2, rows=[row(1, "failed", "`gone.log` boom")])
        self.assertEqual(self.codes(path, "--evidence", "--root", str(self.root)), [])


class FieldReportTests(LabTestCase):
    FAILURES = {
        "failed assumption": "An assumption failed on the first eight queries.",
        "memory guard": "A CPU job died at 1.63 s because total device VRAM crossed 4 GiB.",
        "missing roster key": "The roster assumed all keys had folds; a missing key raised before fitting.",
        "telemetry command": "The first GPU telemetry command failed with exit 18; the supervisor killed its worker at 0.023 s.",
    }

    def test_a_technical_failure_keeps_the_card_frozen_and_unmeasured(self):
        for number, (name, error) in enumerate(self.FAILURES.items(), start=1):
            with self.subTest(name):
                path = self.card(number, rows=[row(1, "failed", error, "fix and rerun")])
                self.assertEqual(self.codes(path), [])
        code, out, _ = invoke("status", "--dir", str(self.dir))
        self.assertEqual(code, 0)
        self.assertEqual(out.splitlines()[0], "cards 4: draft 0, frozen 4, measured 0, decided 0, abandoned 0, invalid 0")
        for number in range(1, 5):
            self.assertIn(f"Q{number:03d} frozen unmeasured routine none  #1 failed", out)

    def test_a_failed_attempt_cannot_carry_a_verdict(self):
        path = self.card(verdict="refuted", result="loss", rows=[row(1, "failed", self.FAILURES["memory guard"])])
        self.assertEqual(self.codes(path), ["verdict_without_measurement"])

    def test_a_decision_without_a_verdict_is_an_abandoned_question(self):
        self.card(decision="drop the question", rows=[row(1, "failed", "boom")])
        _, out, _ = invoke("status", "--dir", str(self.dir))
        self.assertIn("abandoned 1", out)
        self.assertNotIn("Q001", out)


class StatusTests(LabTestCase):
    def test_summary_line_stages_and_open_rows(self):
        measured = [row(1, "measured", "`out/s.json`")]
        self.card(1, frozen=False)
        self.card(2, rows=[row(1, "failed", "boom")])
        self.card(3, rows=measured)
        self.card(4, verdict="supported", result="r", decision="ship", rows=measured)
        self.card(5, decision="drop")
        code, out, _ = invoke("status", "--dir", str(self.dir))
        lines = out.splitlines()
        self.assertEqual(code, 0)
        self.assertEqual(lines[0], "cards 5: draft 1, frozen 1, measured 1, decided 1, abandoned 1, invalid 0")
        self.assertEqual(lines[1:], [
            "Q001 draft unmeasured routine none  -",
            "Q002 frozen unmeasured routine none  #1 failed boom",
            "Q003 measured unmeasured routine none  #1 measured `out/s.json`",
        ])

    def test_last_attempt_is_cut_to_eighty_characters(self):
        self.card(rows=[row(1, "failed", "e" * 200)])
        line = invoke("status", "--dir", str(self.dir))[1].splitlines()[1]
        self.assertEqual(line.split("  ", 1)[1], ("#1 failed " + "e" * 200)[:80])

    def test_cards_with_findings_are_listed_and_then_reported(self):
        self.card(1, verdict="supported", result="r", decision="ship")
        _, out, _ = invoke("status", "--dir", str(self.dir))
        lines = out.splitlines()
        self.assertIn("Q001 decided supported routine none  -", lines)
        self.assertTrue(lines[-1].endswith("verdict_without_measurement: verdict `supported` needs a measured attempt with an evidence path"))

    def test_an_unparseable_card_is_invalid_and_open(self):
        self.write("Q001-broken.md", "no header\n")
        _, out, _ = invoke("status", "--dir", str(self.dir))
        lines = out.splitlines()
        self.assertTrue(lines[0].endswith("invalid 1"))
        self.assertEqual(lines[1], "Q001 invalid - - -  -")
        self.assertIn("header_invalid", lines[2])

    def test_two_hundred_closed_cards_and_three_open_stay_under_two_kilobytes(self):
        measured = [row(1, "measured", "`out/scores.json`")]
        for number in range(1, 201):
            self.card(number, verdict="supported", result="r", decision="ship", rows=measured)
        for number in (201, 202, 203):
            self.card(number, rows=[row(1, "failed", "e" * 200)])
        _, out, _ = invoke("status", "--dir", str(self.dir))
        self.assertLess(len(out.encode("utf-8")), 2000)
        self.assertEqual(len(out.splitlines()), 4)
        self.assertTrue(out.startswith("cards 203: draft 0, frozen 3, measured 0, decided 200"))

    def test_json_shape(self):
        self.card(1, rows=[row(1, "failed", "boom")])
        self.card(2, verdict="supported", result="r", decision="ship", rows=[row(1, "measured", "`o/s`")])
        code, out, _ = invoke("status", "--dir", str(self.dir), "--json")
        data = json.loads(out)
        self.assertEqual(code, 0)
        self.assertEqual(set(data), {"schema_version", "dir", "cards", "stages", "open", "findings"})
        self.assertEqual(data["schema_version"], 1)
        self.assertEqual(data["cards"], 2)
        self.assertEqual(data["stages"], {"draft": 0, "frozen": 1, "measured": 0, "decided": 1,
                                          "abandoned": 0, "invalid": 0})
        self.assertEqual(data["open"], [{
            "id": "Q001", "path": str(self.dir / "Q001-card.md"), "stage": "frozen",
            "verdict": "unmeasured", "claim": "routine", "review": "none",
            "last_attempt": "#1 failed boom", "findings": [],
        }])
        self.assertEqual(data["findings"], [])


class ExitCodeTests(LabTestCase):
    def test_check_exits_zero_when_clean_and_one_on_a_finding(self):
        self.card(1)
        self.assertEqual(invoke("check", "--dir", str(self.dir))[0], 0)
        self.card(2, frozen=False, rows=[row(1, "failed", "boom")])
        self.assertEqual(invoke("check", "--dir", str(self.dir))[0], 1)

    def test_status_exits_zero_with_findings(self):
        self.card(1, frozen=False, rows=[row(1, "failed", "boom")])
        self.assertEqual(invoke("status", "--dir", str(self.dir))[0], 0)

    def test_check_json_lists_the_findings(self):
        path = self.card(1, frozen=False, rows=[row(1, "failed", "boom")])
        code, out, _ = invoke("check", "--json", str(path))
        data = json.loads(out)
        self.assertEqual(code, 1)
        self.assertEqual(data["schema_version"], 1)
        self.assertEqual([f["code"] for f in data["findings"]], ["plan_not_frozen"])

    def test_a_missing_directory_or_card_is_a_usage_error(self):
        missing = str(self.root / "absent")
        for argv in (("check", "--dir", missing), ("status", "--dir", missing),
                     ("check", str(self.root / "Q001-none.md"))):
            with self.subTest(argv):
                self.assertEqual(invoke(*argv)[0], 2)

    def test_bad_usage_is_exit_two(self):
        for argv in ((), ("frobnicate",), ("freeze",), ("check", "--bogus")):
            with self.subTest(argv):
                self.assertEqual(invoke(*argv)[0], 2)

    def test_files_that_are_not_cards_are_ignored(self):
        (self.dir / "README.md").write_text("notes", encoding="utf-8")
        (self.dir / "Q1-short.md").write_text("notes", encoding="utf-8")
        (self.dir / "Q007-folder.md").mkdir()
        self.assertEqual(invoke("check", "--dir", str(self.dir))[:2], (0, ""))
        self.assertIn("cards 0:", invoke("status", "--dir", str(self.dir))[1])

    def test_check_json_on_a_clean_directory_has_no_findings(self):
        self.card(1)
        code, out, _ = invoke("check", "--json", "--dir", str(self.dir))
        self.assertEqual((code, json.loads(out)), (0, {"schema_version": 1, "findings": []}))


class DuplicateNumberTests(LabTestCase):
    def setUp(self):
        super().setUp()
        self.write("Q001-a.md", card_text())
        self.write("Q001-b.md", card_text())

    def test_a_directory_check_reports_each_file_that_shares_a_number(self):
        code, out, _ = invoke("check", "--dir", str(self.dir))
        lines = out.splitlines()
        self.assertEqual(code, 1)
        self.assertEqual(len(lines), 2)
        self.assertIn(f"{self.dir / 'Q001-a.md'}: id_duplicate: shares the number 1 with Q001-b.md", lines)
        self.assertIn(f"{self.dir / 'Q001-b.md'}: id_duplicate: shares the number 1 with Q001-a.md", lines)

    def test_status_lists_both_files_with_the_finding(self):
        _, out, _ = invoke("status", "--dir", str(self.dir))
        self.assertEqual(out.count("id_duplicate"), 2)
        self.assertEqual(out.count("Q001 frozen"), 2)

    def test_a_check_of_a_named_card_does_not_compare_cards(self):
        self.assertEqual(invoke("check", str(self.dir / "Q001-a.md"))[:2], (0, ""))


if __name__ == "__main__":
    unittest.main()
