#!/usr/bin/env python3
"""Question cards for measured experiments: create, freeze, check, summarise.

A card is one Markdown file. `freeze` stores the digest of its Plan section,
`check` reports every rule a parsed card breaks (a card that cannot be parsed
gets only its parse findings), and `status` prints the cards that still need work. Records are local and unsigned, so a check finds mistakes and
does not prove that a result is true. Standard library only, Python 3.9 or later.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shutil
import sys
import tempfile
from datetime import datetime
from pathlib import Path
from typing import Dict, List, NamedTuple, Optional, Tuple

SCHEMA_VERSION = 1
MAX_CARD_BYTES = 1024 * 1024
DEFAULT_DIR = "lab"
TEMPLATE = Path(__file__).resolve().parent.parent / "references" / "question-card.md"

CARD_NAME = re.compile(r"(Q(\d{3,}))(?:-.*)?\.md\Z")
FENCE = "---"
BULLET = re.compile(r"- ([^:]+):(.*)\Z")
BACKTICKED = re.compile(r"`([^`]+)`")
UTC = re.compile(r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}(?::\d{2})?Z\Z")
DIGEST = re.compile(r"[0-9a-f]{64}\Z")
CARD_ID = re.compile(r"Q\d{3,}\Z")
SEPARATOR_CELL = re.compile(r":?-+:?")
CELL_SEPARATOR = re.compile(r"(?<!\\)\|")
HEADER_CELL = "#"

DIGEST_KEY = "frozen_plan_sha256"
HEADER_KEYS = ("id", "question", "verdict", "claim", "review", DIGEST_KEY)
VERDICTS = ("unmeasured", "supported", "refuted", "inconclusive")
CLAIMS = ("routine", "promoted")
REVIEWS = ("none", "match", "mismatch", "could_not_verify")
ENUM_KEYS = {"verdict": VERDICTS, "claim": CLAIMS, "review": REVIEWS}
PLAN_KEYS = (
    "Prediction",
    "Control",
    "Treatment",
    "Cohort and split",
    "Fit exposure",
    "Metric and operating point",
    "Useful effect",
    "Stop rules",
)
REQUIRED_SECTIONS = ("Plan", "Attempts", "Decision", "Independent check")
OUTCOMES = ("running", "measured", "failed")
ATTEMPT_COLUMNS = 5
STAGES = ("draft", "frozen", "measured", "decided", "abandoned")
INVALID_STAGE = "invalid"
LAST_ATTEMPT_WIDTH = 80
SLUG_WIDTH = 40


class Finding(NamedTuple):
    path: str
    code: str
    message: str

    def text(self) -> str:
        return f"{self.path}: {self.code}: {self.message}"

    def as_dict(self) -> Dict[str, str]:
        return {"path": self.path, "code": self.code, "message": self.message}


class Card(NamedTuple):
    """A parsed card whose header and required sections are well formed."""

    path: Path
    lines: List[str]
    header: Dict[str, str]
    header_index: Dict[str, int]
    sections: Dict[str, List[str]]
    attempts: List[List[str]]

    @property
    def name(self) -> str:
        return str(self.path)

    @property
    def digest(self) -> str:
        return self.header[DIGEST_KEY]

    @property
    def decision(self) -> Dict[str, str]:
        return bullets(self.sections["Decision"])

    @property
    def independent_check(self) -> Dict[str, str]:
        return bullets(self.sections["Independent check"])


def split_lines(text: str) -> List[str]:
    """Split on CRLF, LF and CR, keeping each line ending."""
    return re.findall(r"[^\r\n]*(?:\r\n|\r|\n)|[^\r\n]+", text)


def content(line: str) -> str:
    return line.rstrip("\r\n")


def bullets(body: List[str]) -> Dict[str, str]:
    """Map each `- Key: value` line to its trimmed value. The first occurrence of a key wins."""
    found: Dict[str, str] = {}
    for line in body:
        match = BULLET.match(line.rstrip())
        if match:
            found.setdefault(match.group(1).strip(), match.group(2).strip())
    return found


def plan_digest(body: List[str]) -> str:
    """SHA-256 of the Plan lines: trailing whitespace removed, outer blank lines dropped, LF joined."""
    lines = [line.rstrip() for line in body]
    while lines and not lines[0]:
        lines.pop(0)
    while lines and not lines[-1]:
        lines.pop()
    return hashlib.sha256("\n".join(lines).encode("utf-8")).hexdigest()


def evidence_paths(cell: str) -> List[str]:
    return [path.strip() for path in BACKTICKED.findall(cell) if path.strip()]


def is_card_file(path: Path) -> bool:
    return path.is_symlink() or path.is_file()


def read_text(path: Path) -> Tuple[Optional[str], List[Finding]]:
    try:
        if path.is_symlink():
            return None, [Finding(str(path), "card_unreadable", "the card is a symbolic link")]
        with path.open("rb") as handle:
            data = handle.read(MAX_CARD_BYTES + 1)
    except OSError as error:
        return None, [Finding(str(path), "card_unreadable", f"cannot read the file: {error.strerror or error}")]
    if len(data) > MAX_CARD_BYTES:
        return None, [Finding(str(path), "card_unreadable", f"the file is larger than {MAX_CARD_BYTES} bytes")]
    try:
        return data.decode("utf-8"), []
    except UnicodeDecodeError:
        return None, [Finding(str(path), "card_unreadable", "the file is not valid UTF-8")]


def parse_header(lines: List[str]) -> Tuple[Dict[str, str], Dict[str, int], int, List[str]]:
    """Return values, the line index of each key, the index after the closing fence and problems."""
    if not lines or content(lines[0]).rstrip() != FENCE:
        return {}, {}, 0, ["the file must start with a --- line"]
    values: Dict[str, str] = {}
    index: Dict[str, int] = {}
    problems: List[str] = []
    for position in range(1, len(lines)):
        line = content(lines[position]).rstrip()
        if line == FENCE:
            return values, index, position + 1, problems
        key, separator, value = line.partition(":")
        key = key.strip()
        if not separator or not key:
            problems.append(f"line {position + 1} is not `key: value`")
        elif key not in HEADER_KEYS:
            problems.append(f"unknown key `{key}`")
        elif key in values:
            problems.append(f"key `{key}` is repeated")
        else:
            values[key] = value.strip()
            index[key] = position
    return values, index, len(lines), problems + ["the header has no closing --- line"]


def header_value_problems(values: Dict[str, str], file_id: str) -> List[str]:
    problems = [f"missing key `{key}`" for key in HEADER_KEYS if key not in values]
    if "id" in values and not (CARD_ID.match(values["id"]) and values["id"] == file_id):
        problems.append(f"`id` must be Q plus three or more digits and equal the file name prefix {file_id or '(none)'}")
    if "question" in values and not values["question"]:
        problems.append("`question` is empty")
    for key, allowed in ENUM_KEYS.items():
        if key in values and values[key] not in allowed:
            problems.append(f"`{key}` must be one of {', '.join(allowed)}")
    if DIGEST_KEY in values and values[DIGEST_KEY] and not DIGEST.match(values[DIGEST_KEY]):
        problems.append(f"`{DIGEST_KEY}` must be empty or 64 lowercase hex characters")
    return problems


def parse_sections(lines: List[str], start: int) -> Dict[str, List[List[str]]]:
    """Group the lines under each `## ` heading; a heading may repeat."""
    sections: Dict[str, List[List[str]]] = {}
    body: Optional[List[str]] = None
    for raw in lines[start:]:
        line = content(raw)
        if line.startswith("## "):
            body = []
            sections.setdefault(line[3:].strip(), []).append(body)
        elif body is not None:
            body.append(line)
    return sections


def section_problems(sections: Dict[str, List[List[str]]]) -> List[str]:
    problems = []
    for name in REQUIRED_SECTIONS:
        count = len(sections.get(name, []))
        if count != 1:
            problems.append(f"section `## {name}` must appear exactly once, found {count}")
    return problems


def attempt_rows(body: List[str]) -> List[List[str]]:
    """The cells of every table line except the `#` header and the separators."""
    rows = []
    for line in body:
        text = line.strip()
        if not CELL_SEPARATOR.search(text):
            continue
        cells = split_cells(text)
        if cells[0] != HEADER_CELL and not all(SEPARATOR_CELL.fullmatch(cell) for cell in cells):
            rows.append(cells)
    return rows


def split_cells(line: str) -> List[str]:
    """Split a table line on pipes that no backslash escapes; `\\|` becomes a literal pipe."""
    inner = line.removeprefix("|")
    if inner.endswith("|") and not inner.endswith("\\|"):
        inner = inner[:-1]
    return [cell.strip().replace("\\|", "|") for cell in CELL_SEPARATOR.split(inner)]


def parse_card(path: Path) -> Tuple[Optional[Card], List[Finding]]:
    text, findings = read_text(path)
    if text is None:
        return None, findings
    lines = split_lines(text)
    header, index, body_start, problems = parse_header(lines)
    if not problems:
        file_match = CARD_NAME.match(path.name)
        problems = header_value_problems(header, file_match.group(1) if file_match else "")
    findings = [Finding(str(path), "header_invalid", problem) for problem in problems]
    grouped = parse_sections(lines, body_start)
    findings += [Finding(str(path), "section_invalid", problem) for problem in section_problems(grouped)]
    if findings:
        return None, findings
    sections = {name: bodies[0] for name, bodies in grouped.items()}
    return Card(path, lines, header, index, sections, attempt_rows(sections["Attempts"])), []


def is_utc(value: str) -> bool:
    if not UTC.match(value):
        return False
    layout = "%Y-%m-%dT%H:%MZ" if len(value) == 17 else "%Y-%m-%dT%H:%M:%SZ"
    try:
        datetime.strptime(value, layout)
    except ValueError:
        return False
    return True


def has_filled(values: Dict[str, str], key: str) -> bool:
    return bool(values.get(key))


def is_measured(cells: List[str]) -> bool:
    return len(cells) == ATTEMPT_COLUMNS and cells[2] == "measured"


def measured_rows(card: Card) -> List[List[str]]:
    return [cells for cells in card.attempts if is_measured(cells)]


def has_measurement(card: Card) -> bool:
    return any(evidence_paths(cells[3]) for cells in measured_rows(card))


def stage_of(card: Card) -> str:
    """A filled Decision decides first: `decided`, or `abandoned` while the verdict is `unmeasured`.
    Otherwise no digest is `draft`, a measured row is `measured`, and the rest is `frozen`.
    """
    if has_filled(card.decision, "Decision"):
        return "decided" if card.header["verdict"] != "unmeasured" else "abandoned"
    if not card.digest:
        return "draft"
    return "measured" if measured_rows(card) else "frozen"


def row_problems(position: int, cells: List[str], is_last: bool) -> List[str]:
    if len(cells) != ATTEMPT_COLUMNS:
        return [f"expected {ATTEMPT_COLUMNS} cells, found {len(cells)}"]
    number, utc, outcome, evidence = cells[:4]
    problems = []
    if number != str(position):
        problems.append(f"`#` is `{number}`, expected {position}")
    if not is_utc(utc):
        problems.append(f"`UTC` is `{utc}`, expected YYYY-MM-DDTHH:MMZ")
    if outcome not in OUTCOMES:
        problems.append(f"outcome is `{outcome}`, expected running, measured or failed")
    if outcome == "running" and not is_last:
        problems.append("only the last row may be running")
    if outcome in ("measured", "failed") and not evidence:
        problems.append(f"a {outcome} row needs an evidence or error cell")
    if outcome == "measured" and evidence and not evidence_paths(evidence):
        problems.append("a measured row needs an evidence path in backticks")
    return problems


def plan_incomplete(card: Card) -> List[Finding]:
    plan = bullets(card.sections["Plan"])
    missing = [key for key in PLAN_KEYS if not plan.get(key)]
    if not missing:
        return []
    return [Finding(card.name, "plan_incomplete", "the Plan has no value for " + ", ".join(missing))]


def frozen_plan_incomplete(card: Card) -> List[Finding]:
    return plan_incomplete(card) if card.digest else []


def plan_not_frozen(card: Card) -> List[Finding]:
    if card.digest or not card.attempts:
        return []
    return [Finding(card.name, "plan_not_frozen", "an attempt exists but the plan was never frozen")]


def plan_changed_after_freeze(card: Card) -> List[Finding]:
    if not card.digest or plan_digest(card.sections["Plan"]) == card.digest:
        return []
    return [Finding(card.name, "plan_changed_after_freeze", "the Plan no longer matches the frozen digest; open a new card")]


def attempt_invalid(card: Card) -> List[Finding]:
    """Expected `#` advances only for five-cell rows, so a malformed line shifts no later row.
    `row N` counts table lines, malformed ones included, and the last row is the last table line.
    """
    findings = []
    position = 0
    for index, cells in enumerate(card.attempts, start=1):
        if len(cells) == ATTEMPT_COLUMNS:
            position += 1
        for problem in row_problems(position, cells, index == len(card.attempts)):
            findings.append(Finding(card.name, "attempt_invalid", f"row {index}: {problem}"))
    return findings


def attempt_still_running(card: Card) -> List[Finding]:
    running = bool(card.attempts) and card.attempts[-1][2:3] == ["running"]
    closed = card.header["verdict"] != "unmeasured" or has_filled(card.decision, "Decision")
    if running and closed:
        return [Finding(card.name, "attempt_still_running", "the last attempt is running but the card has a verdict or a decision")]
    return []


def verdict_without_measurement(card: Card) -> List[Finding]:
    if card.header["verdict"] == "unmeasured" or has_measurement(card):
        return []
    return [Finding(card.name, "verdict_without_measurement", f"verdict `{card.header['verdict']}` needs a measured attempt with an evidence path")]


def result_missing(card: Card) -> List[Finding]:
    if card.header["verdict"] == "unmeasured" or has_filled(card.decision, "Result"):
        return []
    return [Finding(card.name, "result_missing", f"verdict `{card.header['verdict']}` needs a filled Result")]


def claim_without_verdict(card: Card) -> List[Finding]:
    if card.header["verdict"] != "unmeasured":
        return []
    if card.header["claim"] == "routine" and card.header["review"] == "none":
        return []
    return [Finding(card.name, "claim_without_verdict", "a promoted claim or a review needs a verdict other than unmeasured")]


def review_pending(card: Card) -> List[Finding]:
    if card.header["claim"] == "promoted" and card.header["review"] == "none":
        return [Finding(card.name, "review_pending", "a promoted claim needs an independent review")]
    return []


def review_not_passed(card: Card) -> List[Finding]:
    if card.header["review"] in ("mismatch", "could_not_verify"):
        return [Finding(card.name, "review_not_passed", f"review is `{card.header['review']}`")]
    return []


def review_record_missing(card: Card) -> List[Finding]:
    if card.header["review"] == "none":
        return []
    record = card.independent_check
    missing = [key for key in ("Reviewer", "Recomputed") if not record.get(key)]
    if not missing:
        return []
    return [Finding(card.name, "review_record_missing", "Independent check has no value for " + ", ".join(missing))]


def exists_under(root: Path, name: str) -> bool:
    """Resolve symlinks and absolute names; true only when the target lies inside `root` and exists."""
    target = os.path.join(root, name)
    if not os.path.exists(target):
        return False
    try:
        return Path(target).resolve(strict=True).is_relative_to(root.resolve(strict=True))
    except (OSError, RuntimeError, ValueError):
        return False


def evidence_missing(card: Card, root: Path) -> List[Finding]:
    return [
        Finding(card.name, "evidence_missing", f"row {position}: `{name}` does not exist under {root}")
        for position, cells in enumerate(card.attempts, start=1)
        if is_measured(cells)
        for name in evidence_paths(cells[3])
        if not exists_under(root, name)
    ]


CARD_CHECKS = (
    frozen_plan_incomplete,
    plan_not_frozen,
    plan_changed_after_freeze,
    attempt_invalid,
    attempt_still_running,
    verdict_without_measurement,
    result_missing,
    claim_without_verdict,
    review_pending,
    review_not_passed,
    review_record_missing,
)


def check_card(path: Path, evidence_root: Optional[Path]) -> Tuple[Optional[Card], List[Finding]]:
    """Return the card and its findings. A card that cannot be parsed returns `None` and its parse
    findings only; evidence findings appear only when `evidence_root` is given.
    """
    card, findings = parse_card(path)
    if card is None:
        return None, findings
    for check in CARD_CHECKS:
        findings += check(card)
    if evidence_root is not None:
        findings += evidence_missing(card, evidence_root)
    return card, findings


def slugify(question: str) -> str:
    slug = re.sub(r"[^a-z0-9]+", "-", question.lower()).strip("-")[:SLUG_WIDTH].strip("-")
    return slug or "question"


def numbered_cards(directory: Path) -> List[Tuple[int, Path]]:
    """The card files of a directory with their numbers, in number order."""
    cards = []
    for path in directory.iterdir():
        match = CARD_NAME.match(path.name)
        if match and is_card_file(path):
            cards.append((int(match.group(2)), path))
    return sorted(cards, key=lambda card: (card[0], card[1].name))


def next_number(directory: Path) -> int:
    cards = numbered_cards(directory)
    return cards[-1][0] + 1 if cards else 1


def id_duplicate(cards: List[Tuple[int, Path]]) -> Dict[Path, List[Finding]]:
    """One finding per card whose number another card in the directory shares."""
    findings: Dict[Path, List[Finding]] = {}
    for number, path in cards:
        others = [other.name for other_number, other in cards if other_number == number and other != path]
        if others:
            message = f"shares the number {number} with {', '.join(others)}"
            findings[path] = [Finding(str(path), "id_duplicate", message)]
    return findings


def scan_directory(
    directory: Path, evidence_root: Optional[Path]
) -> List[Tuple[Path, Optional[Card], List[Finding]]]:
    cards = numbered_cards(directory)
    duplicates = id_duplicate(cards)
    scanned = []
    for _, path in cards:
        card, findings = check_card(path, evidence_root)
        scanned.append((path, card, findings + duplicates.get(path, [])))
    return scanned


def atomic_write(path: Path, data: bytes) -> None:
    """Write a temporary file beside `path`, copy its mode and replace `path` with it.
    On any failure the temporary file is removed and `path` is left as it was. Nothing is synced to disk.
    """
    descriptor, temporary = tempfile.mkstemp(dir=str(path.parent), prefix=path.name + ".", suffix=".tmp")
    try:
        with os.fdopen(descriptor, "wb") as handle:
            handle.write(data)
        shutil.copymode(str(path), temporary)
        os.replace(temporary, str(path))
    except BaseException:
        try:
            os.unlink(temporary)
        except OSError:
            pass
        raise


def with_digest(card: Card, digest: str) -> str:
    """The card text with only the digest line replaced, keeping its line ending."""
    position = card.header_index[DIGEST_KEY]
    raw = card.lines[position]
    lines = list(card.lines)
    lines[position] = f"{DIGEST_KEY}: {digest}{raw[len(content(raw)):]}"
    return "".join(lines)


def print_findings(findings: List[Finding]) -> None:
    for finding in findings:
        print(finding.text())


def usage_error(message: str) -> int:
    print(f"lab_ledger: {message}", file=sys.stderr)
    return 2


def run_new(args: argparse.Namespace) -> int:
    question = " ".join(args.question.split())
    if not question:
        return usage_error("the question is empty")
    directory = Path(args.dir)
    directory.mkdir(parents=True, exist_ok=True)
    number = next_number(directory)
    card_id = f"Q{number:03d}"
    text = TEMPLATE.read_text(encoding="utf-8").replace("{id}", card_id).replace("{question}", question)
    path = directory / f"{card_id}-{slugify(question)}.md"
    try:
        with path.open("x", encoding="utf-8", newline="\n") as handle:
            handle.write(text)
    except FileExistsError:
        return usage_error(f"{path} already exists; run the command again")
    print(path)
    return 0


def run_freeze(args: argparse.Namespace) -> int:
    path = Path(args.dir) / args.card
    if not is_card_file(path):
        return usage_error(f"no such card: {path}")
    card, findings = parse_card(path)
    if card is None:
        print_findings(findings)
        return 1
    refusals = plan_incomplete(card) + (plan_changed_after_freeze(card) if card.digest else plan_not_frozen(card))
    if refusals:
        print_findings(refusals)
        return 1
    if not card.digest:
        data = with_digest(card, plan_digest(card.sections["Plan"])).encode("utf-8")
        if len(data) > MAX_CARD_BYTES:
            print(Finding(card.name, "card_unreadable", "the frozen card would exceed 1 MiB").text())
            return 1
        atomic_write(path, data)
    return 0


def run_check(args: argparse.Namespace) -> int:
    root = Path(args.root) if args.evidence else None
    if args.card:
        paths = [Path(args.dir) / name for name in args.card]
        missing = [str(path) for path in paths if not is_card_file(path)]
        if missing:
            return usage_error(f"no such card: {', '.join(missing)}")
        findings = [finding for path in paths for finding in check_card(path, root)[1]]
    else:
        directory = Path(args.dir)
        if not directory.is_dir():
            return usage_error(f"no such card directory: {directory}")
        findings = [finding for _, _, found in scan_directory(directory, root) for finding in found]
    if args.json:
        print(json.dumps({"schema_version": SCHEMA_VERSION, "findings": [f.as_dict() for f in findings]}, indent=2))
    else:
        print_findings(findings)
    return 1 if findings else 0


def last_attempt(card: Card) -> str:
    if not card.attempts:
        return ""
    cells = card.attempts[-1]
    text = f"#{cells[0]} {cells[2]} {cells[3]}" if len(cells) == ATTEMPT_COLUMNS else " ".join(cells)
    return text.strip()[:LAST_ATTEMPT_WIDTH]


def card_entry(path: Path, card: Optional[Card], findings: List[Finding]) -> Dict[str, object]:
    file_match = CARD_NAME.match(path.name)
    entry: Dict[str, object] = {
        "id": file_match.group(1) if file_match else path.name,
        "path": str(path),
        "stage": INVALID_STAGE,
        "verdict": "",
        "claim": "",
        "review": "",
        "last_attempt": "",
        "findings": [finding.code for finding in findings],
    }
    if card is not None:
        entry.update(
            stage=stage_of(card),
            verdict=card.header["verdict"],
            claim=card.header["claim"],
            review=card.header["review"],
            last_attempt=last_attempt(card),
        )
    return entry


def is_open(entry: Dict[str, object]) -> bool:
    return entry["stage"] in ("draft", "frozen", "measured") or bool(entry["findings"])


def entry_line(entry: Dict[str, object]) -> str:
    fields = [entry[key] or "-" for key in ("id", "stage", "verdict", "claim", "review")]
    return " ".join(str(field) for field in fields) + "  " + (str(entry["last_attempt"]) or "-")


def run_status(args: argparse.Namespace) -> int:
    directory = Path(args.dir)
    if not directory.is_dir():
        return usage_error(f"no such card directory: {directory}")
    entries = []
    findings: List[Finding] = []
    for path, card, card_findings in scan_directory(directory, None):
        entries.append(card_entry(path, card, card_findings))
        findings += card_findings
    stages = {stage: sum(1 for entry in entries if entry["stage"] == stage) for stage in STAGES + (INVALID_STAGE,)}
    open_entries = [entry for entry in entries if is_open(entry)]
    if args.json:
        payload = {
            "schema_version": SCHEMA_VERSION,
            "dir": args.dir,
            "cards": len(entries),
            "stages": stages,
            "open": open_entries,
            "findings": [finding.as_dict() for finding in findings],
        }
        print(json.dumps(payload, indent=2))
        return 0
    print(f"cards {len(entries)}: " + ", ".join(f"{stage} {count}" for stage, count in stages.items()))
    for entry in open_entries:
        print(entry_line(entry))
    print_findings(findings)
    return 0


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(prog="lab_ledger", description="Create, freeze, check and summarise question cards for measured experiments.")
    commands = parser.add_subparsers(dest="command", required=True)

    def command(name: str, help_text: str) -> argparse.ArgumentParser:
        sub = commands.add_parser(name, help=help_text)
        sub.add_argument("--dir", help=f"base for named cards (default .) or directory for new and scans (default {DEFAULT_DIR})")
        return sub

    new = command("new", "create the next card")
    new.add_argument("question")
    new.set_defaults(run=run_new)

    freeze = command("freeze", "store the digest of the Plan")
    freeze.add_argument("card")
    freeze.set_defaults(run=run_freeze)

    check = command("check", "report every rule a card breaks")
    check.add_argument("card", nargs="*", help="cards to check; every card in --dir when none is named")
    check.add_argument("--evidence", action="store_true", help="require each measured evidence path to exist")
    check.add_argument("--root", default=".", help="directory evidence paths are relative to (default .)")
    check.add_argument("--json", action="store_true")
    check.set_defaults(run=run_check)

    status = command("status", "summarise the cards and list the open ones")
    status.add_argument("--json", action="store_true")
    status.set_defaults(run=run_status)
    return parser


def main(argv: Optional[List[str]] = None) -> int:
    try:
        args = build_parser().parse_args(argv)
        if args.dir is None:
            args.dir = "." if getattr(args, "card", None) else DEFAULT_DIR
    except SystemExit as stop:
        return stop.code if isinstance(stop.code, int) else 2
    try:
        return args.run(args)
    except OSError as error:
        return usage_error(str(error))


if __name__ == "__main__":
    for stream in (sys.stdout, sys.stderr):
        stream.reconfigure(encoding="utf-8")
    sys.exit(main())
