"""JSON parsing that refuses duplicate keys, NaN or Infinity literals and deep nesting."""

from __future__ import annotations

import json
import re

# Deepest container nesting a document may have. Real harness documents stay
# far below it, and every supported CPython parses it without running into its
# own recursion or stack guard, so the answer no longer depends on the interpreter.
MAX_DEPTH = 512

# A whole JSON string, or one container bracket outside strings. The scan reads
# left to right like the parser does, so brackets inside strings never count.
_STRUCTURE = re.compile(r'"[^"\\]*(?:\\.[^"\\]*)*"|([\[{])|([\]}])', re.DOTALL)


def _unique_object(pairs: list[tuple[str, object]]) -> dict:
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError(f"duplicate JSON key: {key}")
        result[key] = value
    return result


def _reject_constant(name: str):
    raise ValueError(f"nonfinite JSON number: {name}")


def check_depth(text: str, start: int = 0) -> None:
    """Refuse a JSON value at start that nests deeper than MAX_DEPTH.

    The scan stops once the first container closes, because the parser does not
    recurse into anything after it. Run it before any json call that recurses.
    """
    depth = 0
    for token in _STRUCTURE.finditer(text, start):
        if token.group(1):
            depth += 1
            if depth > MAX_DEPTH:
                raise ValueError(f"JSON nesting is deeper than {MAX_DEPTH}")
        elif token.group(2) and depth:
            depth -= 1
            if not depth:
                return


def strict_json(document: str | bytes):
    """Parse like json.loads, so bytes keep its encoding detection."""
    if isinstance(document, (bytes, bytearray)):
        # The same decoding json.loads applies to bytes before it parses them.
        document = bytes(document).decode(json.detect_encoding(document), "surrogatepass")
    check_depth(document)
    try:
        return json.loads(document, object_pairs_hook=_unique_object, parse_constant=_reject_constant)
    except RecursionError as error:
        raise ValueError("JSON nesting is too deep") from error
