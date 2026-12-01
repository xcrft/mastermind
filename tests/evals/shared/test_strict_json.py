"""Strict JSON parsing shared by the benchmark and hook-intake harnesses."""

import json
import unittest

import tempfile
from pathlib import Path

from evals.behavior import runner
from evals.benchmark import artifacts, judge
from evals.intake import harness as intake
from evals.persona import delivery
from evals.shared.strict_json import MAX_DEPTH, check_depth, strict_json


def nested(depth: int, opener: str = "[", closer: str = "]", inner: str = "0") -> str:
    return opener * depth + inner + closer * depth


class StrictJsonTests(unittest.TestCase):
    def test_both_harnesses_refuse_ambiguous_or_nonfinite_documents(self):
        for parse in (strict_json, artifacts.parse_json, intake.strict_json):
            for body in (b'{"a":1,"a":2}', b'{"a":NaN}', b'{"a":-Infinity}', b"[" * 100_000):
                with self.subTest(parse=parse.__qualname__, body=body[:16]):
                    with self.assertRaises(ValueError):
                        parse(body)

    def test_nesting_limit_is_the_same_on_every_interpreter(self):
        # Python 3.14 checks the real C stack, so json.loads alone accepts far
        # deeper documents than 3.13 did. The explicit limit keeps one answer.
        cases = [(parse, '{"a":', "}") for parse in (strict_json, artifacts.parse_json, intake.strict_json)]
        cases.append((strict_json, "[", "]"))
        for parse, opener, closer in cases:
            with self.subTest(parse=parse.__qualname__, opener=opener):
                self.assertTrue(parse(nested(MAX_DEPTH, opener, closer).encode()))
                for depth in (MAX_DEPTH + 1, 10_000, 100_000):
                    with self.assertRaises(ValueError):
                        parse(nested(depth, opener, closer).encode())

    def test_brackets_inside_strings_do_not_count_as_nesting(self):
        body = '"' + "[{" * MAX_DEPTH + '\\"' + "\\\\" + '"'
        self.assertEqual(strict_json(nested(MAX_DEPTH - 1, inner=body)),
                         json.loads(nested(MAX_DEPTH - 1, inner=body)))

    def test_depth_limit_applies_after_bytes_encoding_detection(self):
        for encoding in ("utf-8", "utf-16", "utf-32-le"):
            with self.subTest(encoding=encoding):
                self.assertEqual(strict_json(nested(3).encode(encoding)), [[[0]]])
                with self.assertRaises(ValueError):
                    strict_json(nested(MAX_DEPTH + 1).encode(encoding))

    def test_wide_but_shallow_documents_are_accepted(self):
        wide_array = "[" + ",".join(["[0]"] * 200_000) + "]"
        wide_object = "{" + ",".join(f'"k{index}":{{"v":[{index}]}}' for index in range(100_000)) + "}"
        self.assertEqual(len(strict_json(wide_array)), 200_000)
        self.assertEqual(len(strict_json(wide_object.encode())), 100_000)
        self.assertEqual(len(artifacts.parse_json(wide_object.encode())), 100_000)
        reviews = judge.reply_reviews('Here it is: {"reviews": ' + wide_array + "} and done.")
        self.assertEqual(len(reviews), 200_000)

    def test_depth_scan_stops_after_the_first_value(self):
        check_depth('{"reviews": []} then prose ' + "[" * 100_000)
        check_depth('noise {"a": [1]}', 6)
        with self.assertRaises(ValueError):
            check_depth("prose " + nested(MAX_DEPTH + 1), 6)

    def test_every_outside_json_entry_point_refuses_deep_nesting(self):
        deep = nested(10_000, '{"a":', "}")
        with self.assertRaises(ValueError):
            judge.reply_reviews("reply: " + deep + " done")
        with self.assertRaises(ValueError):
            judge.observe(deep.encode() + b"\n", {})
        with self.assertRaises(ValueError):
            runner.parse_claude_output(deep + "\n")
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "expected.json").write_text("[]")
            (root / "packet.json").write_text(deep)
            with self.assertRaises(ValueError):
                delivery.main(["--expected", str(root / "expected.json"), "--packet", str(root / "packet.json"),
                               "--output", str(root / "result.json")])
            self.assertFalse((root / "result.json").exists())

    def test_intake_harness_refuses_a_byte_order_mark(self):
        with self.assertRaises(ValueError):
            intake.strict_json('﻿{"a":1}'.encode("utf-8"))


if __name__ == "__main__":
    unittest.main()
