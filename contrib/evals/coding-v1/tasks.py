#!/usr/bin/env python3
"""Controlled coding-v1 evaluation suite definition (24 deterministic tasks).

Each task specifies:
  - id: stable task identifier
  - category: debugging | algorithms | systems | parsing
  - prompt: self-contained problem specification & function signature
  - tests: deterministic hidden unit tests (executed via python3 -I)
  - reference: known-good reference implementation (verified by --self-test)

Run `python3 tasks.py --self-test` to verify every task's reference solution
passes 100% of its unit tests with zero external dependencies.
"""

from __future__ import annotations

import hashlib
import json
import subprocess
import sys
import tempfile
from pathlib import Path

RECIPE_VERSION = "coding-v1"
EVALUATION_SETUP = "coding-v1-temp0-max24576-py3"
WORKLOAD_VERSION = "coding-task-v1"

TASKS: list[dict[str, str]] = [
    {
        "id": "t01_interval_subtract",
        "category": "algorithms",
        "prompt": (
            "Write a Python function `subtract_intervals(base: list[tuple[int, int]], "
            "remove: list[tuple[int, int]]) -> list[tuple[int, int]]`.\n"
            "Intervals are half-open `[start, end)` with `start <= end` (empty intervals "
            "`start == end` contribute nothing). Inputs may be unsorted and overlapping.\n"
            "Return the sorted, minimal (merged, non-adjacent, non-empty) list of half-open "
            "intervals representing `(union of base) \\ (union of remove)`."
        ),
        "reference": """
def _merge(intervals):
    pts = sorted((a, b) for a, b in intervals if a < b)
    out = []
    for a, b in pts:
        if out and a <= out[-1][1]:
            out[-1] = (out[-1][0], max(out[-1][1], b))
        else:
            out.append((a, b))
    return out

def subtract_intervals(base, remove):
    b = _merge(base)
    r = _merge(remove)
    res = []
    j = 0
    for s, e in b:
        cur = s
        while j < len(r) and r[j][1] <= cur:
            j += 1
        k = j
        while k < len(r) and r[k][0] < e:
            if r[k][0] > cur:
                res.append((cur, r[k][0]))
            cur = max(cur, r[k][1])
            if cur >= e:
                break
            k += 1
        if cur < e:
            res.append((cur, e))
    return res
""",
        "tests": """
assert subtract_intervals([], [(0, 5)]) == []
assert subtract_intervals([(5, 10), (1, 5), (2, 3), (4, 4)], []) == [(1, 10)]
assert subtract_intervals([(0, 10)], [(2, 4), (6, 8), (3, 7)]) == [(0, 2), (8, 10)]
assert subtract_intervals([(0, 10)], [(-5, 0), (10, 20)]) == [(0, 10)]
assert subtract_intervals([(0, 10)], [(-5, 15)]) == []
assert subtract_intervals([(10, 20), (0, 5), (5, 10)], [(5, 5), (8, 12), (12, 15)]) == [(0, 8), (15, 20)]
assert subtract_intervals([(-10, -2), (-5, 5)], [(-8, -6), (-3, 0), (2, 10)]) == [(-10, -8), (-6, -3), (0, 2)]
""",
    },
    {
        "id": "t02_lex_toposort",
        "category": "algorithms",
        "prompt": (
            "Write a Python function `lex_toposort(nodes: list[str], edges: list[tuple[str, str]]) -> list[str]`.\n"
            "Each edge `(u, v)` means `u` must appear before `v`. Edges may contain duplicates "
            "and may reference nodes not explicitly listed in `nodes` (include all referenced nodes). "
            "Self-loops `(u, u)` are cycles.\n"
            "Return the lexicographically smallest topological ordering of all distinct nodes. "
            "If a cycle exists, raise `ValueError`."
        ),
        "reference": """
import heapq

def lex_toposort(nodes, edges):
    all_nodes = set(nodes)
    adj = {}
    indeg = {}
    seen_edges = set()
    for u, v in edges:
        all_nodes.add(u)
        all_nodes.add(v)
    for n in all_nodes:
        adj[n] = []
        indeg[n] = 0
    for u, v in edges:
        if (u, v) in seen_edges:
            continue
        seen_edges.add((u, v))
        adj[u].append(v)
        indeg[v] += 1
    heap = [n for n, d in indeg.items() if d == 0]
    heapq.heapify(heap)
    out = []
    while heap:
        u = heapq.heappop(heap)
        out.append(u)
        for v in adj[u]:
            indeg[v] -= 1
            if indeg[v] == 0:
                heapq.heappush(heap, v)
    if len(out) != len(all_nodes):
        raise ValueError("cycle detected")
    return out
""",
        "tests": """
assert lex_toposort(["c", "a", "b"], [("c", "a"), ("c", "a")]) == ["b", "c", "a"]
assert lex_toposort([], [("b", "a"), ("c", "a")]) == ["b", "c", "a"]
assert lex_toposort(["x", "x"], []) == ["x"]
for bad in [[("a", "a")], [("a", "b"), ("b", "c"), ("c", "a")]]:
    try:
        lex_toposort(["a", "b", "c"], bad)
        assert False, "expected ValueError"
    except ValueError:
        pass
assert lex_toposort(["d", "b", "c", "a"], [("d", "a"), ("b", "c"), ("c", "a")]) == ["b", "c", "d", "a"]
""",
    },
    {
        "id": "t03_glob_match",
        "category": "algorithms",
        "prompt": (
            "Write a Python function `glob_match(pattern: str, text: str) -> bool` supporting:\n"
            "- `*` matches zero or more of ANY character\n"
            "- `?` matches exactly one character\n"
            "- `\\` escapes the next character literally (e.g., `\\*` matches literal `*`, `\\\\` matches `\\`; "
            "a trailing unescaped `\\` matches literal `\\`)\n"
            "Do NOT use `fnmatch` or `re`. Must run in O(len(pattern) * len(text)) worst-case time "
            "(no catastrophic backtracking on patterns like `*a*a*a*a*a*b`)."
        ),
        "reference": """
def glob_match(pattern: str, text: str) -> bool:
    tokens = []
    i = 0
    while i < len(pattern):
        ch = pattern[i]
        if ch == "\\\\":
            if i + 1 < len(pattern):
                tokens.append(("lit", pattern[i + 1]))
                i += 2
            else:
                tokens.append(("lit", "\\\\"))
                i += 1
        elif ch == "*":
            if not tokens or tokens[-1][0] != "*":
                tokens.append(("*", ""))
            i += 1
        elif ch == "?":
            tokens.append(("?", ""))
            i += 1
        else:
            tokens.append(("lit", ch))
            i += 1
    m, n = len(tokens), len(text)
    dp = [False] * (n + 1)
    dp[0] = True
    for kind, val in tokens:
        if kind == "*":
            for j in range(1, n + 1):
                dp[j] = dp[j] or dp[j - 1]
        else:
            ndp = [False] * (n + 1)
            for j in range(1, n + 1):
                if dp[j - 1] and (kind == "?" or text[j - 1] == val):
                    ndp[j] = True
            dp = ndp
    return dp[n]
""",
        "tests": """
assert glob_match("arouter-*", "arouter-coding-best") is True
assert glob_match("a?c", "abc") is True
assert glob_match("a?c", "ac") is False
assert glob_match(r"a\\*b", "a*b") is True
assert glob_match(r"a\\*b", "axxb") is False
assert glob_match(r"a\\\\b", r"a\\b") is True
assert glob_match("end\\\\", "end\\\\") is True
assert glob_match("*a" * 30 + "b", "a" * 80) is False
assert glob_match("*a" * 30 + "b", "a" * 80 + "b") is True
assert glob_match("", "") is True
assert glob_match("***", "") is True
""",
    },
    {
        "id": "t04_expr_eval",
        "category": "parsing",
        "prompt": (
            "Write a Python function `eval_expr(expr: str) -> float` that parses and evaluates "
            "arithmetic expressions with:\n"
            "- Non-negative integer and decimal literals (e.g. `3`, `0.5`, `.25`)\n"
            "- Binary operators `+`, `-`, `*`, `/`, `^` (exponentiation, RIGHT-associative!)\n"
            "- Unary `+` and `-` (can chain like `--3`; note `-2^2 == -4` because `^` binds tighter than unary `-`, "
            "while `2^-3 == 0.125`)\n"
            "- Parentheses `(...)` and arbitrary whitespace\n"
            "Do NOT use `eval`, `exec`, or `ast`. Raise `ValueError` on invalid syntax or division by zero."
        ),
        "reference": """
def eval_expr(expr: str) -> float:
    tokens = []
    i, n = 0, len(expr)
    while i < n:
        c = expr[i]
        if c.isspace():
            i += 1
        elif c in "+-*/^()":
            tokens.append((c, c))
            i += 1
        elif c.isdigit() or c == ".":
            start = i
            dots = 0
            while i < n and (expr[i].isdigit() or expr[i] == "."):
                if expr[i] == ".":
                    dots += 1
                i += 1
            raw = expr[start:i]
            if dots > 1 or raw == ".":
                raise ValueError("bad number")
            tokens.append(("NUM", float(raw)))
        else:
            raise ValueError(f"bad char: {c}")
    pos = 0
    def peek():
        return tokens[pos] if pos < len(tokens) else None
    def parse_add():
        nonlocal pos
        v = parse_mul()
        while peek() and peek()[0] in ("+", "-"):
            op = tokens[pos][0]; pos += 1
            r = parse_mul()
            v = v + r if op == "+" else v - r
        return v
    def parse_mul():
        nonlocal pos
        v = parse_unary()
        while peek() and peek()[0] in ("*", "/"):
            op = tokens[pos][0]; pos += 1
            r = parse_unary()
            if op == "*":
                v *= r
            else:
                if r == 0.0:
                    raise ValueError("division by zero")
                v /= r
        return v
    def parse_unary():
        nonlocal pos
        if peek() and peek()[0] in ("+", "-"):
            op = tokens[pos][0]; pos += 1
            v = parse_unary()
            return v if op == "+" else -v
        return parse_pow()
    def parse_pow():
        nonlocal pos
        base = parse_primary()
        if peek() and peek()[0] == "^":
            pos += 1
            exp = parse_unary()
            return base ** exp
        return base
    def parse_primary():
        nonlocal pos
        t = peek()
        if t is None:
            raise ValueError("unexpected eof")
        if t[0] == "NUM":
            pos += 1
            return t[1]
        if t[0] == "(":
            pos += 1
            v = parse_add()
            if not peek() or peek()[0] != ")":
                raise ValueError("missing )")
            pos += 1
            return v
        raise ValueError(f"unexpected {t}")
    res = parse_add()
    if pos != len(tokens):
        raise ValueError("trailing tokens")
    return float(res)
""",
        "tests": """
assert abs(eval_expr("2 + 3 * 4") - 14.0) < 1e-9
assert abs(eval_expr("2 ^ 3 ^ 2") - 512.0) < 1e-9
assert abs(eval_expr("-2 ^ 2") - (-4.0)) < 1e-9
assert abs(eval_expr("(-2) ^ 2") - 4.0) < 1e-9
assert abs(eval_expr("2 ^ -3") - 0.125) < 1e-9
assert abs(eval_expr("--.5 + +(.25 * 4)") - 1.5) < 1e-9
assert abs(eval_expr("10 - 3 - 2") - 5.0) < 1e-9
for bad in ["", "1 / 0", "2 + * 3", "(1 + 2", "1 + 2)", "1.2.3", ".", "2 ** 3"]:
    try:
        eval_expr(bad)
        assert False, f"should fail: {bad}"
    except ValueError:
        pass
""",
    },
    {
        "id": "t05_sse_framer",
        "category": "systems",
        "prompt": (
            "Write a Python class `SseParser` with method `feed(chunk: bytes) -> list[dict[str, str]]` "
            "and `finish() -> list[dict[str, str]]` implementing the Server-Sent Events framing spec:\n"
            "- Line endings may be `\\r\\n`, `\\n`, or `\\r` (a `\\r\\n` split across two chunks counts as ONE line ending!)\n"
            "- Lines starting with `:` are comments (ignored)\n"
            "- Field syntax: `field:value` (strip AT MOST ONE leading space `0x20` after `:`); "
            "a line with no `:` uses the entire line as field name and empty string as value\n"
            "- Track `event` (default `'message'`) and `data` lines (joined with `'\\n'`). Ignore unknown fields.\n"
            "- A blank line dispatches an event ONLY if at least one `data` line was buffered since the last dispatch, "
            "then resets `event` and `data`. `finish()` does NOT dispatch an unterminated event without a trailing blank line, "
            "except if a buffered trailing `\\r` completes a blank line.\n"
            "- Chunks may split multi-byte UTF-8 sequences arbitrarily across calls!"
        ),
        "reference": """
import codecs

class SseParser:
    def __init__(self):
        self._dec = codecs.getincrementaldecoder("utf-8")("replace")
        self._buf = ""
        self._pending_cr = False
        self._event = None
        self._data = []

    def _emit_line(self, line: str, out: list):
        if line == "":
            if self._data:
                out.append({
                    "event": self._event if self._event is not None else "message",
                    "data": "\\n".join(self._data),
                })
            self._event = None
            self._data = []
            return
        if line.startswith(":"):
            return
        if ":" in line:
            field, val = line.split(":", 1)
            if val.startswith(" "):
                val = val[1:]
        else:
            field, val = line, ""
        if field == "data":
            self._data.append(val)
        elif field == "event":
            self._event = val

    def _consume_text(self, text: str, final: bool = False):
        out = []
        i = 0
        n = len(text)
        while i < n:
            ch = text[i]
            if self._pending_cr:
                self._pending_cr = False
                if ch == "\\n":
                    i += 1
                    continue
            if ch == "\\r":
                self._emit_line(self._buf, out)
                self._buf = ""
                self._pending_cr = True
            elif ch == "\\n":
                self._emit_line(self._buf, out)
                self._buf = ""
            else:
                self._buf += ch
            i += 1
        if final and self._pending_cr:
            self._pending_cr = False
        return out

    def feed(self, chunk: bytes) -> list[dict[str, str]]:
        return self._consume_text(self._dec.decode(chunk, final=False), final=False)

    def finish(self) -> list[dict[str, str]]:
        return self._consume_text(self._dec.decode(b"", final=True), final=True)
""",
        "tests": """
p = SseParser()
raw = (
    b": keepalive\\r\\n"
    b"event: delta\\r\\n"
    b"data: hello\\r\\n"
    b"data:  world\\r\\n"
    b"\\r\\n"
    b"data: " + "café".encode("utf-8") + b"\\n\\n"
    b"data\\n\\n"
    b"data: unterminated"
)
events = []
for b in raw:
    events.extend(p.feed(bytes([b])))
events.extend(p.finish())
assert events == [
    {"event": "delta", "data": "hello\\n world"},
    {"event": "message", "data": "café"},
    {"event": "message", "data": ""},
], events
p2 = SseParser()
assert p2.feed(b"data: a\\r") == []
assert p2.feed(b"\\n\\r") == [{"event": "message", "data": "a"}]
assert p2.feed(b"\\n") == []
""",
    },
    {
        "id": "t06_ttl_lru_cache",
        "category": "systems",
        "prompt": (
            "Write a Python class `TtlLruCache` with:\n"
            "- `__init__(self, capacity: int)` (if `capacity <= 0`, nothing is stored)\n"
            "- `put(self, key: str, value: object, now: float, ttl: float) -> None`: stores `key` expiring at "
            "`now + ttl` (if `ttl <= 0`, delete `key` if present and do not store). Updating an existing key "
            "refreshes its recency and expiry.\n"
            "- `get(self, key: str, now: float) -> object | None`: returns value and refreshes LRU recency if "
            "present and `now < expires_at` (strictly less; at `now == expires_at` it is expired!). If expired, evicts it and returns `None`.\n"
            "- When inserting a new key at capacity, first purge all expired entries at `now`; only if still at "
            "capacity, evict the least-recently-used live entry.\n"
            "- `live_keys(self, now: float) -> list[str]`: returns live keys in LRU-to-MRU order."
        ),
        "reference": """
from collections import OrderedDict

class TtlLruCache:
    def __init__(self, capacity: int):
        self.capacity = capacity
        self._data = OrderedDict()

    def _purge(self, now: float):
        dead = [k for k, (_, exp) in self._data.items() if now >= exp]
        for k in dead:
            del self._data[k]

    def put(self, key: str, value: object, now: float, ttl: float) -> None:
        if self.capacity <= 0 or ttl <= 0:
            self._data.pop(key, None)
            return
        exp = now + ttl
        if key in self._data:
            self._data[key] = (value, exp)
            self._data.move_to_end(key)
            return
        if len(self._data) >= self.capacity:
            self._purge(now)
            while len(self._data) >= self.capacity:
                self._data.popitem(last=False)
        self._data[key] = (value, exp)

    def get(self, key: str, now: float):
        item = self._data.get(key)
        if item is None:
            return None
        val, exp = item
        if now >= exp:
            del self._data[key]
            return None
        self._data.move_to_end(key)
        return val

    def live_keys(self, now: float) -> list[str]:
        self._purge(now)
        return list(self._data.keys())
""",
        "tests": """
c = TtlLruCache(2)
c.put("a", 1, now=0.0, ttl=5.0)
c.put("b", 2, now=1.0, ttl=10.0)
assert c.get("a", now=4.9) == 1
assert c.live_keys(4.9) == ["b", "a"]
# At now=5.0, "a" is expired, so inserting "c" must purge "a" and keep "b"!
c.put("c", 3, now=5.0, ttl=10.0)
assert c.live_keys(5.0) == ["b", "c"]
assert c.get("a", now=5.0) is None
# Now both live: inserting "d" evicts LRU ("b")
c.put("d", 4, now=6.0, ttl=10.0)
assert c.live_keys(6.0) == ["c", "d"]
# ttl <= 0 deletes existing key
c.put("c", 99, now=6.0, ttl=0.0)
assert c.live_keys(6.0) == ["d"]
c0 = TtlLruCache(0)
c0.put("x", 1, now=0.0, ttl=10.0)
assert c0.get("x", now=0.0) is None
""",
    },
    {
        "id": "t07_json_patch_atomic",
        "category": "systems",
        "prompt": (
            "Write a Python function `apply_json_patch(doc, ops: list[dict])` implementing RFC 6902 "
            "JSON Patch (`add`, `remove`, `replace`, `move`, `copy`, `test`) with **atomic rollback** "
            "(if any op fails, raise `ValueError` and do NOT mutate `doc`; return a new patched copy).\n"
            "- Support JSON Pointer (RFC 6901) escaping (`~1` -> `/`, `~0` -> `~`) and array `-` append on `add`.\n"
            "- For arrays: indices must be canonical non-negative integers (no leading zeros like `01`, no negative indices). "
            "`add` inserts at `0 <= idx <= len` or `-`; `remove`/`replace` require `0 <= idx < len`.\n"
            "- `move` must reject moving a location into a proper child of itself.\n"
            "- `test` compares JSON equality (note in Python `True == 1` is True, but in JSON `true != 1`!)."
        ),
        "reference": """
import copy

def _json_eq(a, b):
    if type(a) is not type(b):
        if isinstance(a, (int, float)) and isinstance(b, (int, float)) and not isinstance(a, bool) and not isinstance(b, bool):
            return a == b
        return False
    if isinstance(a, list):
        return len(a) == len(b) and all(_json_eq(x, y) for x, y in zip(a, b))
    if isinstance(a, dict):
        return a.keys() == b.keys() and all(_json_eq(a[k], b[k]) for k in a)
    return a == b

def _parse_ptr(ptr: str) -> list[str]:
    if ptr == "":
        return []
    if not ptr.startswith("/"):
        raise ValueError("invalid pointer")
    return [tok.replace("~1", "/").replace("~0", "~") for tok in ptr[1:].split("/")]

def _arr_idx(tok: str, length: int, allow_end: bool = False) -> int:
    if tok == "-" and allow_end:
        return length
    if not tok.isdigit() or (len(tok) > 1 and tok.startswith("0")):
        raise ValueError("bad array index")
    idx = int(tok)
    if idx < 0 or (idx > length if allow_end else idx >= length):
        raise ValueError("array index out of bounds")
    return idx

def _resolve_parent(root, parts):
    cur = root
    for tok in parts[:-1]:
        if isinstance(cur, dict):
            if tok not in cur:
                raise ValueError("missing parent key")
            cur = cur[tok]
        elif isinstance(cur, list):
            cur = cur[_arr_idx(tok, len(cur), False)]
        else:
            raise ValueError("cannot traverse scalar")
    return cur, parts[-1]

def _get(root, parts):
    cur = root
    for tok in parts:
        if isinstance(cur, dict):
            if tok not in cur:
                raise ValueError("missing key")
            cur = cur[tok]
        elif isinstance(cur, list):
            cur = cur[_arr_idx(tok, len(cur), False)]
        else:
            raise ValueError("cannot traverse scalar")
    return cur

def _add(root, parts, val):
    if not parts:
        return copy.deepcopy(val)
    parent, key = _resolve_parent(root, parts)
    if isinstance(parent, dict):
        parent[key] = copy.deepcopy(val)
    elif isinstance(parent, list):
        idx = _arr_idx(key, len(parent), True)
        parent.insert(idx, copy.deepcopy(val))
    else:
        raise ValueError("cannot add to scalar")
    return root

def _remove(root, parts):
    if not parts:
        raise ValueError("cannot remove root")
    parent, key = _resolve_parent(root, parts)
    if isinstance(parent, dict):
        if key not in parent:
            raise ValueError("missing key")
        return root, parent.pop(key)
    if isinstance(parent, list):
        idx = _arr_idx(key, len(parent), False)
        return root, parent.pop(idx)
    raise ValueError("cannot remove from scalar")

def apply_json_patch(doc, ops: list[dict]):
    work = copy.deepcopy(doc)
    for op in ops:
        kind = op.get("op")
        if "path" not in op or not isinstance(op["path"], str):
            raise ValueError("missing path")
        parts = _parse_ptr(op["path"])
        if kind == "add":
            if "value" not in op:
                raise ValueError("missing value")
            work = _add(work, parts, op["value"])
        elif kind == "remove":
            work, _ = _remove(work, parts)
        elif kind == "replace":
            if "value" not in op:
                raise ValueError("missing value")
            if not parts:
                work = copy.deepcopy(op["value"])
            else:
                parent, key = _resolve_parent(work, parts)
                if isinstance(parent, dict):
                    if key not in parent:
                        raise ValueError("missing key")
                    parent[key] = copy.deepcopy(op["value"])
                elif isinstance(parent, list):
                    idx = _arr_idx(key, len(parent), False)
                    parent[idx] = copy.deepcopy(op["value"])
                else:
                    raise ValueError("cannot replace on scalar")
        elif kind == "move":
            if "from" not in op or not isinstance(op["from"], str):
                raise ValueError("missing from")
            fparts = _parse_ptr(op["from"])
            if len(parts) > len(fparts) and parts[:len(fparts)] == fparts:
                raise ValueError("cannot move into own descendant")
            if fparts != parts:
                work, val = _remove(work, fparts)
                work = _add(work, parts, val)
        elif kind == "copy":
            if "from" not in op or not isinstance(op["from"], str):
                raise ValueError("missing from")
            val = _get(work, _parse_ptr(op["from"]))
            work = _add(work, parts, val)
        elif kind == "test":
            if "value" not in op:
                raise ValueError("missing value")
            if not _json_eq(_get(work, parts), op["value"]):
                raise ValueError("test failed")
        else:
            raise ValueError(f"unknown op: {kind}")
    return work
""",
        "tests": """
orig = {"a/b": [1, 2], "c~d": {"x": True}}
res = apply_json_patch(orig, [
    {"op": "test", "path": "/c~0d/x", "value": True},
    {"op": "add", "path": "/a~1b/-", "value": 3},
    {"op": "move", "from": "/a~1b/0", "path": "/c~0d/first"},
    {"op": "copy", "from": "/c~0d", "path": "/dup"},
])
assert res == {"a/b": [2, 3], "c~d": {"x": True, "first": 1}, "dup": {"x": True, "first": 1}}
assert orig == {"a/b": [1, 2], "c~d": {"x": True}}
# test distinguishes True vs 1, and rolls back atomically
for bad_ops in [
    [{"op": "add", "path": "/z", "value": 9}, {"op": "test", "path": "/c~0d/x", "value": 1}],
    [{"op": "add", "path": "/a~1b/01", "value": 9}],
    [{"op": "move", "from": "/c~0d", "path": "/c~0d/sub"}],
    [{"op": "replace", "path": "/missing", "value": 1}],
]:
    try:
        apply_json_patch(orig, bad_ops)
        assert False, f"expected failure for {bad_ops}"
    except ValueError:
        pass
assert orig == {"a/b": [1, 2], "c~d": {"x": True}}
""",
    },
    {
        "id": "t08_cron_next",
        "category": "algorithms",
        "prompt": (
            "Write a Python function `next_cron_match(expr: str, after_utc: tuple[int, int, int, int, int]) -> tuple[int, int, int, int, int]`.\n"
            "`expr` is a standard 5-field cron expression: `minute hour dom month dow` "
            "(minute 0-59, hour 0-23, dom 1-31, month 1-12, dow 0-7 where both 0 and 7 mean Sunday, 1=Mon..6=Sat).\n"
            "Support `*`, `*/step`, `a`, `a-b`, `a-b/step`, and comma-separated lists in each field.\n"
            "Standard Vixie cron dom/dow semantics: if BOTH `dom` and `dow` are restricted (neither starts with `*`), "
            "a date matches if EITHER `dom` OR `dow` matches; otherwise BOTH must match.\n"
            "`after_utc` is `(year, month, day, hour, minute)`. Return the strictly next matching `(year, month, day, hour, minute)` "
            "(handle leap years properly, e.g. Feb 29!). Raise `ValueError` on invalid cron syntax."
        ),
        "reference": """
from datetime import datetime, timedelta

def _parse_field(spec: str, lo: int, hi: int, is_dow: bool = False) -> tuple[set[int], bool]:
    restricted = not spec.startswith("*")
    vals = set()
    for part in spec.split(","):
        if not part:
            raise ValueError("empty cron part")
        if "/" in part:
            base, step_s = part.split("/", 1)
            if not step_s.isdigit() or int(step_s) <= 0:
                raise ValueError("bad step")
            step = int(step_s)
        else:
            base, step = part, 1
        if base == "*":
            a, b = lo, hi
        elif "-" in base:
            a_s, b_s = base.split("-", 1)
            if not (a_s.isdigit() and b_s.isdigit()):
                raise ValueError("bad range")
            a, b = int(a_s), int(b_s)
            if a < lo or b > hi or a > b:
                raise ValueError("range out of bounds")
        else:
            if not base.isdigit():
                raise ValueError("bad number")
            a = int(base)
            if a < lo or a > hi:
                raise ValueError("value out of bounds")
            b = hi if "/" in part else a
        for v in range(a, b + 1, step):
            vals.add(0 if (is_dow and v == 7) else v)
    if not vals:
        raise ValueError("empty field")
    return vals, restricted

def next_cron_match(expr: str, after_utc: tuple[int, int, int, int, int]) -> tuple[int, int, int, int, int]:
    parts = expr.strip().split()
    if len(parts) != 5:
        raise ValueError("need 5 fields")
    mins, _ = _parse_field(parts[0], 0, 59)
    hours, _ = _parse_field(parts[1], 0, 23)
    doms, dom_r = _parse_field(parts[2], 1, 31)
    months, _ = _parse_field(parts[3], 1, 12)
    dows, dow_r = _parse_field(parts[4], 0, 7, is_dow=True)
    dt = datetime(*after_utc) + timedelta(minutes=1)
    limit = dt.year + 10
    while dt.year <= limit:
        if dt.month not in months:
            if dt.month == 12:
                dt = datetime(dt.year + 1, 1, 1, 0, 0)
            else:
                dt = datetime(dt.year, dt.month + 1, 1, 0, 0)
            continue
        cron_dow = (dt.weekday() + 1) % 7
        if dom_r and dow_r:
            day_ok = (dt.day in doms) or (cron_dow in dows)
        else:
            day_ok = (dt.day in doms) and (cron_dow in dows)
        if not day_ok:
            dt = datetime(dt.year, dt.month, dt.day, 0, 0) + timedelta(days=1)
            continue
        if dt.hour not in hours:
            dt = dt.replace(minute=0) + timedelta(hours=1)
            continue
        if dt.minute not in mins:
            dt += timedelta(minutes=1)
            continue
        return (dt.year, dt.month, dt.day, dt.hour, dt.minute)
    raise ValueError("no match within 10 years")
""",
        "tests": """
assert next_cron_match("*/15 * * * *", (2026, 11, 29, 10, 0)) == (2026, 11, 29, 10, 15)
assert next_cron_match("0 9 29 2 *", (2025, 3, 1, 0, 0)) == (2028, 2, 29, 9, 0)
# Sunday (dow=7) and 15th: OR semantics because both restricted
# 2026-11-29 is a Sunday
assert next_cron_match("0 8 15 * 7", (2026, 11, 28, 12, 0)) == (2026, 11, 29, 8, 0)
assert next_cron_match("30 23 * * 1-5", (2026, 11, 28, 0, 0)) == (2026, 11, 30, 23, 30)
for bad in ["* * *", "60 * * * *", "* * * * 0/0", "5-2 * * * *"]:
    try:
        next_cron_match(bad, (2026, 1, 1, 0, 0))
        assert False, bad
    except ValueError:
        pass
""",
    },
    {
        "id": "t09_token_bucket",
        "category": "systems",
        "prompt": (
            "Write a Python class `TokenBucket` with:\n"
            "- `__init__(self, capacity: float, refill_per_sec: float, now: float = 0.0)`: starts full (`tokens = capacity`). "
            "Raise `ValueError` if `capacity <= 0` or `refill_per_sec < 0`.\n"
            "- `allow(self, cost: float, now: float) -> tuple[bool, float]`: refills tokens by "
            "`max(0.0, now - last_ts) * refill_per_sec` capped at `capacity` (ignore backward `now` without losing tokens). "
            "If `cost <= 0`: return `(True, 0.0)`. If `cost > capacity`: return `(False, float('inf'))`. "
            "If available tokens `>= cost` (with 1e-12 tolerance): deduct `cost` and return `(True, 0.0)`. "
            "Otherwise do NOT deduct tokens, and return `(False, wait_secs)` where `wait_secs` is the exact time "
            "needed to reach `cost` (`float('inf')` if `refill_per_sec == 0`)."
        ),
        "reference": """
class TokenBucket:
    def __init__(self, capacity: float, refill_per_sec: float, now: float = 0.0):
        if capacity <= 0 or refill_per_sec < 0:
            raise ValueError("invalid bucket parameters")
        self.capacity = float(capacity)
        self.refill_per_sec = float(refill_per_sec)
        self.tokens = float(capacity)
        self.last_ts = float(now)

    def allow(self, cost: float, now: float) -> tuple[bool, float]:
        if now > self.last_ts:
            self.tokens = min(self.capacity, self.tokens + (now - self.last_ts) * self.refill_per_sec)
            self.last_ts = float(now)
        if cost <= 0:
            return (True, 0.0)
        if cost > self.capacity:
            return (False, float("inf"))
        if self.tokens + 1e-12 >= cost:
            self.tokens = max(0.0, self.tokens - cost)
            return (True, 0.0)
        if self.refill_per_sec == 0:
            return (False, float("inf"))
        return (False, (cost - self.tokens) / self.refill_per_sec)
""",
        "tests": """
b = TokenBucket(10.0, 2.0, now=100.0)
assert b.allow(7.0, now=100.0) == (True, 0.0)
ok, wait = b.allow(5.0, now=100.0)
assert not ok and abs(wait - 1.0) < 1e-9
# backward clock doesn't lose tokens
ok, wait = b.allow(3.0, now=95.0)
assert ok and wait == 0.0
# now 0 tokens; wait 1.5s -> 3 tokens
ok, wait = b.allow(3.0, now=101.5)
assert ok and wait == 0.0
# cost > capacity is impossible
assert b.allow(11.0, now=200.0) == (False, float("inf"))
b0 = TokenBucket(5.0, 0.0, now=0.0)
assert b0.allow(5.0, now=0.0) == (True, 0.0)
assert b0.allow(1.0, now=10.0) == (False, float("inf"))
""",
    },
    {
        "id": "t10_semver_resolver",
        "category": "algorithms",
        "prompt": (
            "Write a Python function `select_best_version(available: list[str], constraint: str) -> str | None`.\n"
            "Versions are strict SemVer `MAJOR.MINOR.PATCH` (non-negative ints, ignore invalid strings in `available`).\n"
            "Constraints are comma-separated AND clauses (whitespace allowed), where each clause is one of:\n"
            "- `=X.Y.Z` or bare `X.Y.Z`\n"
            "- `>=X.Y.Z`, `<=X.Y.Z`, `>X.Y.Z`, `<X.Y.Z`\n"
            "- `^X.Y.Z` (Cargo caret rules: `^1.2.3` => `>=1.2.3, <2.0.0`; `^0.2.3` => `>=0.2.3, <0.3.0`; `^0.0.3` => `>=0.0.3, <0.0.4`)\n"
            "- `~X.Y.Z` (tilde: `>=X.Y.Z, <X.(Y+1).0`)\n"
            "Return the HIGHEST matching version string from `available`, or `None` if none match. "
            "Raise `ValueError` if `constraint` is empty or contains an invalid clause."
        ),
        "reference": """
def _parse_ver(s: str):
    parts = s.strip().split(".")
    if len(parts) != 3:
        return None
    out = []
    for p in parts:
        if not p.isdigit() or (len(p) > 1 and p.startswith("0")):
            return None
        out.append(int(p))
    return tuple(out)

def _clause_fn(clause: str):
    c = clause.strip()
    if not c:
        raise ValueError("empty clause")
    for op in (">=", "<=", ">", "<", "=", "^", "~"):
        if c.startswith(op):
            v = _parse_ver(c[len(op):])
            if v is None:
                raise ValueError(f"bad version in {c}")
            if op == ">=": return lambda x, v=v: x >= v
            if op == "<=": return lambda x, v=v: x <= v
            if op == ">": return lambda x, v=v: x > v
            if op == "<": return lambda x, v=v: x < v
            if op == "=": return lambda x, v=v: x == v
            if op == "~":
                hi = (v[0], v[1] + 1, 0)
                return lambda x, v=v, hi=hi: v <= x < hi
            if op == "^":
                if v[0] > 0:
                    hi = (v[0] + 1, 0, 0)
                elif v[1] > 0:
                    hi = (0, v[1] + 1, 0)
                else:
                    hi = (0, 0, v[2] + 1)
                return lambda x, v=v, hi=hi: v <= x < hi
    v = _parse_ver(c)
    if v is None:
        raise ValueError(f"bad clause {c}")
    return lambda x, v=v: x == v

def select_best_version(available: list[str], constraint: str) -> str | None:
    if not constraint.strip():
        raise ValueError("empty constraint")
    checks = [_clause_fn(part) for part in constraint.split(",")]
    best = None
    best_str = None
    for raw in available:
        v = _parse_ver(raw)
        if v is None:
            continue
        if all(fn(v) for fn in checks):
            if best is None or v > best:
                best = v
                best_str = raw
    return best_str
""",
        "tests": """
vers = ["0.0.2", "0.0.3", "0.0.4", "0.2.3", "0.2.9", "0.3.0", "1.2.3", "1.9.0", "2.0.0", "bad", "01.0.0"]
assert select_best_version(vers, "^1.2.3") == "1.9.0"
assert select_best_version(vers, "^0.2.3") == "0.2.9"
assert select_best_version(vers, "^0.0.3") == "0.0.3"
assert select_best_version(vers, "~1.2.0") == "1.2.3"
assert select_best_version(vers, ">=0.2.3, <1.9.0") == "1.2.3"
assert select_best_version(vers, "2.0.0") == "2.0.0"
assert select_best_version(vers, ">2.0.0") is None
for bad in ["", "^1.2", ">=1.0.0, ", "!=1.0.0"]:
    try:
        select_best_version(vers, bad)
        assert False, bad
    except ValueError:
        pass
""",
    },
    {
        "id": "t11_markdown_fence_strip",
        "category": "parsing",
        "prompt": (
            "Write a Python function `extract_headings(markdown: str) -> list[tuple[int, str]]` that extracts "
            "ATX headings (`#` through `######` followed by at least one space/tab, or end-of-line) as `(level, title)`.\n"
            "- Ignore headings inside fenced code blocks! Fences open with 0-3 leading spaces followed by "
            "3+ backticks (`` ``` ``) or 3+ tildes (`~~~`). A closing fence uses the SAME fence character with at least "
            "as many characters (0-3 leading spaces, optional trailing spaces only). Backtick info strings may not contain backticks.\n"
            "- Strip optional leading spaces (0-3) before `#`, strip trailing whitespace and optional closing sequence of `#` "
            "(only when preceded by whitespace or when the whole content is `#`s)."
        ),
        "reference": """
def extract_headings(markdown: str) -> list[tuple[int, str]]:
    out = []
    in_fence = None  # (char, length)
    for raw in markdown.splitlines():
        lead = len(raw) - len(raw.lstrip(" "))
        stripped = raw[lead:] if lead <= 3 else raw
        if in_fence is not None:
            fch, flen = in_fence
            if lead <= 3 and stripped.startswith(fch * flen):
                rest = stripped.lstrip(fch)
                if rest.strip(" \\t") == "":
                    in_fence = None
            continue
        if lead <= 3 and (stripped.startswith("```") or stripped.startswith("~~~")):
            fch = stripped[0]
            flen = len(stripped) - len(stripped.lstrip(fch))
            info = stripped[flen:]
            if not (fch == "`" and "`" in info):
                in_fence = (fch, flen)
                continue
        if lead <= 3 and stripped.startswith("#"):
            hashes = len(stripped) - len(stripped.lstrip("#"))
            if 1 <= hashes <= 6:
                rest = stripped[hashes:]
                if rest == "" or rest[0] in (" ", "\\t"):
                    title = rest.strip(" \\t")
                    if title:
                        trimmed = title.rstrip("#")
                        if trimmed == "":
                            title = ""
                        elif trimmed[-1] in (" ", "\\t"):
                            title = trimmed.rstrip(" \\t")
                    out.append((hashes, title))
    return out
""",
        "tests": """
md = '''
# Top Title ##
   ## Sub#Title ###
####### Not a heading
#NoSpace
```python
# comment inside code
~~~
# still inside backtick fence
```
~~~~
```
## still inside 4-tilde fence
~~~
# still inside 4-tilde fence (3 tildes too short)
~~~~
### After Fence
    # Indented 4 spaces is code, not heading
#### C#
'''
assert extract_headings(md) == [
    (1, "Top Title"),
    (2, "Sub#Title"),
    (3, "After Fence"),
    (4, "C#"),
]
""",
    },
    {
        "id": "t12_utf8_byte_truncate",
        "category": "debugging",
        "prompt": (
            "Write a Python function `truncate_utf8(text: str, max_bytes: int, suffix: str = '…') -> str`.\n"
            "- If `text.encode('utf-8')` is `<= max_bytes`, return `text` unchanged.\n"
            "- Otherwise, return the longest prefix of `text` plus `suffix` whose UTF-8 byte length is `<= max_bytes`.\n"
            "- Edge case: if `suffix.encode('utf-8')` alone exceeds `max_bytes`, return the longest prefix of `suffix` "
            "whose UTF-8 byte length is `<= max_bytes` (empty string if `max_bytes <= 0`).\n"
            "- Never split a Unicode codepoint or produce invalid UTF-8."
        ),
        "reference": """
def _prefix_bytes(s: str, limit: int) -> str:
    if limit <= 0:
        return ""
    used = 0
    out = []
    for ch in s:
        n = len(ch.encode("utf-8"))
        if used + n > limit:
            break
        out.append(ch)
        used += n
    return "".join(out)

def truncate_utf8(text: str, max_bytes: int, suffix: str = "…") -> str:
    if max_bytes <= 0:
        return ""
    if len(text.encode("utf-8")) <= max_bytes:
        return text
    suf_len = len(suffix.encode("utf-8"))
    if suf_len > max_bytes:
        return _prefix_bytes(suffix, max_bytes)
    return _prefix_bytes(text, max_bytes - suf_len) + suffix
""",
        "tests": """
assert truncate_utf8("hello", 5) == "hello"
assert truncate_utf8("hello world", 8) == "hello…"
assert len(truncate_utf8("ação🎉test", 8).encode("utf-8")) <= 8
assert truncate_utf8("ação🎉test", 8) == "açã…"
assert truncate_utf8("hello", 2, suffix="...") == ".."
assert truncate_utf8("hello", 2, suffix="…") == ""
assert truncate_utf8("hello", 0) == ""
assert truncate_utf8("🎉🎉", 7, suffix="…") == "🎉…"
""",
    },
    {
        "id": "t13_csv_strict_parser",
        "category": "parsing",
        "prompt": (
            "Write a Python function `parse_csv(text: str) -> list[list[str]]` implementing RFC 4180 CSV "
            "WITHOUT using Python's `csv` module:\n"
            "- Delimiter is `,`; line breaks are `\\r\\n` or `\\n`\n"
            "- Quoted fields (`\"...\"`) may contain commas, newlines (`\\r\\n` or `\\n` preserved verbatim inside the field), "
            "and escaped quotes (`\"\"` -> `\"`)\n"
            "- Trailing newline at end of file does not produce an extra empty row; empty input returns `[]`\n"
            "- Raise `ValueError` on unclosed quotes or stray characters after a closing quote before `,` or newline."
        ),
        "reference": """
def parse_csv(text: str) -> list[list[str]]:
    if text == "":
        return []
    rows = []
    row = []
    i, n = 0, len(text)
    while i < n:
        if text[i] == '"':
            i += 1
            buf = []
            closed = False
            while i < n:
                if text[i] == '"':
                    if i + 1 < n and text[i + 1] == '"':
                        buf.append('"')
                        i += 2
                    else:
                        i += 1
                        closed = True
                        break
                else:
                    buf.append(text[i])
                    i += 1
            if not closed:
                raise ValueError("unclosed quote")
            row.append("".join(buf))
            if i < n:
                if text[i] == ",":
                    i += 1
                    if i == n:
                        row.append("")
                        rows.append(row)
                        return rows
                elif text[i] == "\\n":
                    i += 1
                    rows.append(row)
                    row = []
                elif text[i] == "\\r" and i + 1 < n and text[i + 1] == "\\n":
                    i += 2
                    rows.append(row)
                    row = []
                else:
                    raise ValueError("char after closing quote")
            else:
                rows.append(row)
                row = []
        else:
            start = i
            while i < n and text[i] not in (",", "\\n", "\\r"):
                if text[i] == '"':
                    raise ValueError("quote in unquoted field")
                i += 1
            row.append(text[start:i])
            if i < n and text[i] == ",":
                i += 1
                if i == n:
                    row.append("")
                    rows.append(row)
                    return rows
            elif i < n and text[i] == "\\n":
                i += 1
                rows.append(row)
                row = []
            elif i < n and text[i] == "\\r" and i + 1 < n and text[i + 1] == "\\n":
                i += 2
                rows.append(row)
                row = []
            elif i < n and text[i] == "\\r":
                raise ValueError("bare CR")
            else:
                rows.append(row)
                row = []
    if row:
        rows.append(row)
    return rows
""",
        "tests": r'''
assert parse_csv("") == []
assert parse_csv('a,b,c\n1,"two,2","line1\nline2"\r\n"say ""hi""", ,\n') == [
    ["a", "b", "c"],
    ["1", "two,2", "line1\nline2"],
    ['say "hi"', " ", ""],
]
assert parse_csv("a,") == [["a", ""]]
for bad in ['"unclosed', '"a"x,b', 'a"b,c']:
    try:
        parse_csv(bad)
        assert False, bad
    except ValueError:
        pass
''',
    },
    {
        "id": "t14_circuit_breaker",
        "category": "systems",
        "prompt": (
            "Write a Python class `CircuitBreaker` managing model health:\n"
            "- `__init__(self, fail_threshold: int, window_secs: float, open_secs: float, half_open_successes: int = 2)`\n"
            "- States: `'closed'`, `'open'`, `'half_open'`.\n"
            "- `state(self, now: float) -> str`: if currently `'open'` and `now >= open_until`, transition to `'half_open'` "
            "(resetting half-open success count to 0) and return `'half_open'`.\n"
            "- `allow(self, now: float) -> bool`: True if state is `'closed'` or `'half_open'`, False if `'open'`.\n"
            "- `record_failure(self, now: float) -> None`: first update state at `now`. If `'half_open'`, immediately "
            "re-open until `now + open_secs`. If `'closed'`, append failure timestamp `now`, prune failures older than "
            "`now - window_secs` (strictly `< now - window_secs`), and if count `>= fail_threshold`, transition to `'open'` "
            "until `now + open_secs` (and clear failure timestamps).\n"
            "- `record_success(self, now: float) -> None`: first update state at `now`. If `'half_open'`, increment "
            "half-open successes; if `>= half_open_successes`, transition to `'closed'`."
        ),
        "reference": """
class CircuitBreaker:
    def __init__(self, fail_threshold: int, window_secs: float, open_secs: float, half_open_successes: int = 2):
        self.fail_threshold = fail_threshold
        self.window_secs = window_secs
        self.open_secs = open_secs
        self.half_open_successes = half_open_successes
        self._state = "closed"
        self._open_until = 0.0
        self._failures = []
        self._ho_ok = 0

    def state(self, now: float) -> str:
        if self._state == "open" and now >= self._open_until:
            self._state = "half_open"
            self._ho_ok = 0
        return self._state

    def allow(self, now: float) -> bool:
        return self.state(now) != "open"

    def record_failure(self, now: float) -> None:
        st = self.state(now)
        if st == "half_open":
            self._state = "open"
            self._open_until = now + self.open_secs
            self._ho_ok = 0
            return
        if st == "closed":
            cutoff = now - self.window_secs
            self._failures = [t for t in self._failures if t >= cutoff]
            self._failures.append(now)
            if len(self._failures) >= self.fail_threshold:
                self._state = "open"
                self._open_until = now + self.open_secs
                self._failures.clear()

    def record_success(self, now: float) -> None:
        st = self.state(now)
        if st == "half_open":
            self._ho_ok += 1
            if self._ho_ok >= self.half_open_successes:
                self._state = "closed"
                self._ho_ok = 0
                self._failures.clear()
""",
        "tests": """
cb = CircuitBreaker(fail_threshold=3, window_secs=60.0, open_secs=30.0, half_open_successes=2)
cb.record_failure(0.0)
cb.record_failure(10.0)
# 0.0 expires before t=70.0 -> only 2 failures in window, stays closed
cb.record_failure(70.0)
assert cb.state(70.0) == "closed" and cb.allow(70.0)
cb.record_failure(80.0)  # 10.0 expired, failures are [70, 80]
assert cb.state(80.0) == "closed"
cb.record_failure(90.0)  # [70, 80, 90] -> trips open until 120.0
assert cb.state(90.0) == "open" and not cb.allow(119.9)
assert cb.state(120.0) == "half_open" and cb.allow(120.0)
cb.record_success(121.0)
assert cb.state(121.0) == "half_open"
cb.record_failure(122.0)  # half-open failure immediately re-opens until 152.0
assert cb.state(122.0) == "open" and not cb.allow(151.9)
cb.record_success(152.0)
cb.record_success(153.0)
assert cb.state(153.0) == "closed"
""",
    },
    {
        "id": "t15_safe_path_join",
        "category": "debugging",
        "prompt": (
            "Write a Python function `safe_rel_path(root: str, untrusted: str) -> str` that resolves a POSIX-style "
            "relative path `untrusted` under `root` WITHOUT touching the filesystem:\n"
            "- Normalize `.` and `..` segments and repeated `/`.\n"
            "- Reject (raise `ValueError`) if `untrusted` is empty, contains NUL bytes (`\\x00`), starts with `/` "
            "(absolute path), contains `\\` (Windows separator), or escapes above `root` at ANY point (e.g., `a/../../b`).\n"
            "- Normalize `root` (strip trailing `/`, except `/` stays `/`) and return the joined normalized path. "
            "If `untrusted` normalizes to `.` (root itself), return normalized `root`."
        ),
        "reference": """
def safe_rel_path(root: str, untrusted: str) -> str:
    if not untrusted or "\\x00" in untrusted or "\\\\" in untrusted or untrusted.startswith("/"):
        raise ValueError("unsafe path")
    root_norm = "/" if root.rstrip("/") == "" and root.startswith("/") else root.rstrip("/")
    if not root_norm or "\\x00" in root_norm:
        raise ValueError("invalid root")
    stack = []
    for seg in untrusted.split("/"):
        if seg == "" or seg == ".":
            continue
        if seg == "..":
            if not stack:
                raise ValueError("path escapes root")
            stack.pop()
        else:
            stack.append(seg)
    if not stack:
        return root_norm
    if root_norm == "/":
        return "/" + "/".join(stack)
    return root_norm + "/" + "/".join(stack)
""",
        "tests": """
assert safe_rel_path("/var/lib/arouter/", "bundles//a/../b/./c.json") == "/var/lib/arouter/bundles/b/c.json"
assert safe_rel_path("/", "a/b") == "/a/b"
assert safe_rel_path("/srv/data", ".") == "/srv/data"
assert safe_rel_path("/srv/data", "a/..") == "/srv/data"
for bad in ["", "/etc/passwd", "../secret", "a/../../secret", "a\\\\b", "a\\x00b"]:
    try:
        safe_rel_path("/var/lib/arouter", bad)
        assert False, bad
    except ValueError:
        pass
""",
    },
    {
        "id": "t16_myers_line_diff",
        "category": "algorithms",
        "prompt": (
            "Write a Python function `minimal_diff(old: list[str], new: list[str]) -> list[tuple[str, str]]` "
            "that computes a shortest edit script (minimum total inserts + deletes) transforming `old` into `new`.\n"
            "Each element of the returned list is `('=', line)`, `('-', line)`, or `('+', line)`.\n"
            "Applying the script must reconstruct `old` (keeping `'='` and `'-'`) and `new` (keeping `'='` and `'+'`), "
            "with minimum possible number of `'-'` and `'+'` operations."
        ),
        "reference": """
def minimal_diff(old: list[str], new: list[str]) -> list[tuple[str, str]]:
    m, n = len(old), len(new)
    dp = [[0] * (n + 1) for _ in range(m + 1)]
    for i in range(m - 1, -1, -1):
        for j in range(n - 1, -1, -1):
            if old[i] == new[j]:
                dp[i][j] = 1 + dp[i + 1][j + 1]
            else:
                dp[i][j] = dp[i + 1][j] if dp[i + 1][j] >= dp[i][j + 1] else dp[i][j + 1]
    out = []
    i = j = 0
    while i < m and j < n:
        if old[i] == new[j]:
            out.append(("=", old[i]))
            i += 1
            j += 1
        elif dp[i + 1][j] >= dp[i][j + 1]:
            out.append(("-", old[i]))
            i += 1
        else:
            out.append(("+", new[j]))
            j += 1
    while i < m:
        out.append(("-", old[i]))
        i += 1
    while j < n:
        out.append(("+", new[j]))
        j += 1
    return out
""",
        "tests": """
def check(a, b, expected_edits):
    d = minimal_diff(a, b)
    assert [x for op, x in d if op in ("=", "-")] == a
    assert [x for op, x in d if op in ("=", "+")] == b
    edits = sum(1 for op, _ in d if op != "=")
    assert edits == expected_edits, (edits, expected_edits, d)

check([], [], 0)
check(["a", "b"], [], 2)
check([], ["a", "b"], 2)
check(["a", "b", "c", "d"], ["a", "x", "c", "y", "d"], 3)
check(["x", "a", "b", "x", "c"], ["a", "b", "c", "x"], 3)
""",
    },
    {
        "id": "t17_retry_after_parser",
        "category": "parsing",
        "prompt": (
            "Write a Python function `parse_retry_after(header_value: str, now_unix: int) -> int | None` "
            "parsing HTTP `Retry-After` (RFC 9110):\n"
            "- Either a non-negative integer delta-seconds (e.g. `'120'`, `'0'`, surrounding whitespace allowed)\n"
            "- Or an IMF-fixdate HTTP-date in GMT (e.g. `'Sun, 29 Nov 2026 21:05:00 GMT'`), returning "
            "`max(0, target_unix - now_unix)`\n"
            "- Return `None` for invalid values (negative numbers, floats, non-GMT timezones, invalid dates like Feb 30)."
        ),
        "reference": """
from datetime import datetime, timezone
import re

_MONTHS = {"Jan": 1, "Feb": 2, "Mar": 3, "Apr": 4, "May": 5, "Jun": 6,
           "Jul": 7, "Aug": 8, "Sep": 9, "Oct": 10, "Nov": 11, "Dec": 12}
_DAYS = {"Mon": 0, "Tue": 1, "Wed": 2, "Thu": 3, "Fri": 4, "Sat": 5, "Sun": 6}
_RE = re.compile(r"^(Mon|Tue|Wed|Thu|Fri|Sat|Sun), (\\d{2}) (Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec) (\\d{4}) (\\d{2}):(\\d{2}):(\\d{2}) GMT$")

def parse_retry_after(header_value: str, now_unix: int) -> int | None:
    s = header_value.strip()
    if not s:
        return None
    if s.isdigit():
        return int(s)
    m = _RE.match(s)
    if not m:
        return None
    dow, dd, mon, yyyy, hh, mm, ss = m.groups()
    try:
        dt = datetime(int(yyyy), _MONTHS[mon], int(dd), int(hh), int(mm), int(ss), tzinfo=timezone.utc)
    except ValueError:
        return None
    if dt.weekday() != _DAYS[dow]:
        return None
    return max(0, int(dt.timestamp()) - now_unix)
""",
        "tests": """
assert parse_retry_after(" 120 ", 1000) == 120
assert parse_retry_after("0", 1000) == 0
# 2026-11-29 21:05:00 UTC is 1795986300 (Sunday)
assert parse_retry_after("Sun, 29 Nov 2026 21:05:00 GMT", 1795986000) == 300
assert parse_retry_after("Sun, 29 Nov 2026 21:05:00 GMT", 1795990000) == 0
for bad in ["", "-5", "1.5", "Sun, 30 Feb 2026 00:00:00 GMT", "Mon, 29 Nov 2026 21:05:00 GMT", "Sun, 29 Nov 2026 21:05:00 UTC"]:
    assert parse_retry_after(bad, 1000) is None, bad
""",
    },
    {
        "id": "t18_rolling_window_budget",
        "category": "systems",
        "prompt": (
            "Write a Python class `BudgetTracker` with atomic spend reservations:\n"
            "- `__init__(self, daily_cap: float, weekly_cap: float)`\n"
            "- `admit(self, est: float, now: int, ttl: int = 3600) -> int | None`: "
            "prunes expired holds (`expires <= now`). Checks BOTH:\n"
            "  1) UTC-day spend (`ts >= now - (now % 86400)`) + all live holds + `est <= daily_cap` (when `daily_cap > 0`)\n"
            "  2) Rolling 7-day spend (`ts >= now - 7*86400`) + all live holds + `est <= weekly_cap` (when `weekly_cap > 0`)\n"
            "  If both pass, creates a hold `(id, est, now + ttl)` and returns integer `id`; else returns `None`.\n"
            "- `settle(self, hold_id: int, actual: float, now: int) -> None`: atomically removes `hold_id` and records `(now, actual)`.\n"
            "- `release(self, hold_id: int) -> None`: removes `hold_id` without recording spend."
        ),
        "reference": """
class BudgetTracker:
    def __init__(self, daily_cap: float, weekly_cap: float):
        self.daily_cap = daily_cap
        self.weekly_cap = weekly_cap
        self._records = []
        self._holds = {}
        self._next_id = 1

    def admit(self, est: float, now: int, ttl: int = 3600):
        self._holds = {k: v for k, v in self._holds.items() if v[1] > now}
        held = sum(v[0] for v in self._holds.values())
        day_start = now - (now % 86400)
        week_start = now - 7 * 86400
        if self.daily_cap > 0:
            day_spent = sum(c for ts, c in self._records if ts >= day_start)
            if day_spent + held + est > self.daily_cap + 1e-12:
                return None
        if self.weekly_cap > 0:
            week_spent = sum(c for ts, c in self._records if ts >= week_start)
            if week_spent + held + est > self.weekly_cap + 1e-12:
                return None
        hid = self._next_id
        self._next_id += 1
        self._holds[hid] = (est, now + ttl)
        return hid

    def settle(self, hold_id: int, actual: float, now: int) -> None:
        self._holds.pop(hold_id, None)
        if actual > 0:
            self._records.append((now, actual))

    def release(self, hold_id: int) -> None:
        self._holds.pop(hold_id, None)
""",
        "tests": """
bt = BudgetTracker(daily_cap=5.0, weekly_cap=10.0)
day0 = 10 * 86400 + 1000
h1 = bt.admit(3.0, day0)
assert h1 is not None
assert bt.admit(2.5, day0) is None  # 3.0 held + 2.5 > 5.0
bt.settle(h1, 4.0, day0 + 1)
assert bt.admit(1.1, day0 + 2) is None
h2 = bt.admit(1.0, day0 + 2)
assert h2 is not None
bt.release(h2)  # released hold frees budget
# Day +2: UTC day rolled, but rolling 7d still has 4.0
h3 = bt.admit(5.0, day0 + 2 * 86400)
assert h3 is not None
bt.settle(h3, 5.0, day0 + 2 * 86400)
# Day +3: rolling 7d has 9.0 -> only 1.0 left even though daily is 5.0
assert bt.admit(1.5, day0 + 3 * 86400) is None
assert bt.admit(1.0, day0 + 3 * 86400) is not None
# Day +8: day0's 4.0 aged out of rolling 7d
assert bt.admit(4.0, day0 + 8 * 86400) is not None
""",
    },
    {
        "id": "t19_toml_subset_parser",
        "category": "parsing",
        "prompt": (
            "Write a Python function `parse_mini_toml(text: str) -> dict` parsing a strict subset of TOML "
            "WITHOUT using `tomllib`/`tomli`:\n"
            "- Comments starting with `#` (outside quoted strings) and blank lines\n"
            "- Tables `[section]` and nested `[a.b]` (creating nested dicts), and array-of-tables `[[items]]`\n"
            "- Key-value pairs `key = value` where value is: basic string `\"...\"` (supporting `\\\"`, `\\\\`, `\\n`, `\\t`), "
            "boolean (`true`/`false`), int, float, or flat/nested array `[v1, v2, ...]` (trailing comma allowed)\n"
            "- Raise `ValueError` on duplicate keys in the same table or syntax errors."
        ),
        "reference": """
def _parse_val(s: str):
    s = s.strip()
    if not s:
        raise ValueError("empty value")
    if s == "true": return True
    if s == "false": return False
    if s.startswith('"'):
        if not s.endswith('"') or len(s) < 2:
            raise ValueError("unclosed string")
        out = []
        i = 1
        end = len(s) - 1
        while i < end:
            if s[i] == "\\\\":
                i += 1
                if i >= end:
                    raise ValueError("dangling escape")
                esc = {'"': '"', "\\\\": "\\\\", "n": "\\n", "t": "\\t"}.get(s[i])
                if esc is None:
                    raise ValueError("bad escape")
                out.append(esc)
            elif s[i] == '"':
                raise ValueError("unescaped quote")
            else:
                out.append(s[i])
            i += 1
        return "".join(out)
    if s.startswith("["):
        if not s.endswith("]"):
            raise ValueError("unclosed array")
        inner = s[1:-1].strip()
        if not inner:
            return []
        items = []
        depth = 0
        in_str = False
        esc = False
        start = 0
        for i, ch in enumerate(inner):
            if in_str:
                if esc:
                    esc = False
                elif ch == "\\\\":
                    esc = True
                elif ch == '"':
                    in_str = False
            else:
                if ch == '"':
                    in_str = True
                elif ch == "[":
                    depth += 1
                elif ch == "]":
                    depth -= 1
                elif ch == "," and depth == 0:
                    items.append(inner[start:i])
                    start = i + 1
        if depth != 0 or in_str:
            raise ValueError("unbalanced array")
        tail = inner[start:].strip()
        if tail:
            items.append(tail)
        return [_parse_val(x) for x in items]
    try:
        if "." in s or "e" in s.lower():
            return float(s)
        return int(s)
    except ValueError:
        raise ValueError(f"bad value: {s}")

def _strip_comment(line: str) -> str:
    in_str = False
    esc = False
    for i, ch in enumerate(line):
        if in_str:
            if esc:
                esc = False
            elif ch == "\\\\":
                esc = True
            elif ch == '"':
                in_str = False
        else:
            if ch == '"':
                in_str = True
            elif ch == "#":
                return line[:i]
    return line

def parse_mini_toml(text: str) -> dict:
    root = {}
    cur = root
    for raw in text.splitlines():
        line = _strip_comment(raw).strip()
        if not line:
            continue
        if line.startswith("[[") and line.endswith("]]"):
            path = [p.strip() for p in line[2:-2].split(".")]
            if any(not p for p in path):
                raise ValueError("bad table array header")
            target = root
            for p in path[:-1]:
                nxt = target.setdefault(p, {})
                if isinstance(nxt, list):
                    nxt = nxt[-1]
                target = nxt
            arr = target.setdefault(path[-1], [])
            if not isinstance(arr, list):
                raise ValueError("not an array table")
            obj = {}
            arr.append(obj)
            cur = obj
        elif line.startswith("[") and line.endswith("]"):
            path = [p.strip() for p in line[1:-1].split(".")]
            if any(not p for p in path):
                raise ValueError("bad table header")
            target = root
            for p in path:
                nxt = target.setdefault(p, {})
                if isinstance(nxt, list):
                    nxt = nxt[-1]
                elif not isinstance(nxt, dict):
                    raise ValueError("key collision")
                target = nxt
            cur = target
        elif "=" in line:
            k, v = line.split("=", 1)
            k = k.strip()
            if not k or k in cur:
                raise ValueError(f"bad or duplicate key: {k}")
            cur[k] = _parse_val(v)
        else:
            raise ValueError(f"syntax error: {line}")
    return root
""",
        "tests": """
doc = parse_mini_toml('''
# top comment
title = "a # not comment" # trailing comment
[pool.ondemand]
daily_usd = 5.5
enabled = true
[[models]]
id = "a/b"
tags = ["x", "y,z", ]
[[models]]
id = "c/d"
nums = [1, [2, 3]]
''')
assert doc == {
    "title": "a # not comment",
    "pool": {"ondemand": {"daily_usd": 5.5, "enabled": True}},
    "models": [
        {"id": "a/b", "tags": ["x", "y,z"]},
        {"id": "c/d", "nums": [1, [2, 3]]},
    ],
}
for bad in ['a = 1\\na = 2', 'a = "unclosed', 'just garbage']:
    try:
        parse_mini_toml(bad)
        assert False, bad
    except ValueError:
        pass
""",
    },
    {
        "id": "t20_weighted_deterministic_picker",
        "category": "debugging",
        "prompt": (
            "Write a Python function `rank_candidates(candidates: list[dict], quality_floor: float, "
            "quality_gap: float, max_cost: float, policy: str) -> tuple[list[str], dict[str, str]]`.\n"
            "Each candidate dict has: `id: str`, `quality: float`, `uncertainty: float`, `cost: float`.\n"
            "1) Compute `conservative = max(0.0, quality - uncertainty)`.\n"
            "2) Exclude any candidate with non-finite values, `uncertainty < 0`, `cost < 0`, `conservative < quality_floor` "
            "(reason `'below_floor'`), or `cost > max_cost` (reason `'over_budget'`). Check validity first (reason `'invalid'`), "
            "then floor, then budget.\n"
            "3) Policy rules on eligible candidates:\n"
            "   - `'best'`: sort by `(-conservative, cost, id)`\n"
            "   - `'cheap'`: sort by `(cost, -conservative, id)`\n"
            "   - `'balanced'`: let `best_q = max(conservative)` among eligible; exclude any candidate with "
            "`conservative < best_q - quality_gap - 1e-12` (reason `'outside_gap'`), then sort remaining by `(cost, -conservative, id)`.\n"
            "Raise `ValueError` on unknown policy or duplicate candidate `id`s. Return `(ordered_ids, exclusions_by_id)`."
        ),
        "reference": """
import math

def rank_candidates(candidates, quality_floor, quality_gap, max_cost, policy):
    if policy not in ("best", "cheap", "balanced"):
        raise ValueError("unknown policy")
    seen = set()
    elig = []
    excl = {}
    for c in candidates:
        cid = c["id"]
        if cid in seen:
            raise ValueError("duplicate id")
        seen.add(cid)
        q, u, cost = c["quality"], c["uncertainty"], c["cost"]
        if not (math.isfinite(q) and math.isfinite(u) and math.isfinite(cost)) or u < 0 or cost < 0:
            excl[cid] = "invalid"
            continue
        cons = max(0.0, q - u)
        if cons < quality_floor:
            excl[cid] = "below_floor"
            continue
        if cost > max_cost:
            excl[cid] = "over_budget"
            continue
        elig.append((cid, cons, cost))
    if policy == "balanced" and elig:
        best_q = max(x[1] for x in elig)
        kept = []
        for item in elig:
            if item[1] < best_q - quality_gap - 1e-12:
                excl[item[0]] = "outside_gap"
            else:
                kept.append(item)
        elig = kept
    if policy == "best":
        elig.sort(key=lambda x: (-x[1], x[2], x[0]))
    else:
        elig.sort(key=lambda x: (x[2], -x[1], x[0]))
    return [x[0] for x in elig], excl
""",
        "tests": """
cands = [
    {"id": "a", "quality": 95.0, "uncertainty": 5.0, "cost": 0.50},
    {"id": "b", "quality": 90.0, "uncertainty": 3.0, "cost": 0.10},
    {"id": "c", "quality": 80.0, "uncertainty": 5.0, "cost": 0.05},
    {"id": "d", "quality": 65.0, "uncertainty": 5.0, "cost": 0.01},
    {"id": "e", "quality": 99.0, "uncertainty": 1.0, "cost": 2.00},
    {"id": "f", "quality": float("nan"), "uncertainty": 1.0, "cost": 0.10},
]
ids, ex = rank_candidates(cands, 70.0, 5.0, 1.0, "best")
assert ids == ["a", "b", "c"]
assert ex == {"d": "below_floor", "e": "over_budget", "f": "invalid"}
ids, ex = rank_candidates(cands, 70.0, 5.0, 1.0, "balanced")
assert ids == ["b", "a"]
assert ex["c"] == "outside_gap"
ids, ex = rank_candidates(cands, 70.0, 5.0, 1.0, "cheap")
assert ids == ["c", "b", "a"]
""",
    },
    {
        "id": "t21_sql_like_filter",
        "category": "parsing",
        "prompt": (
            "Write a Python function `filter_rows(rows: list[dict], expr: str) -> list[dict]` supporting a boolean filter DSL:\n"
            "- Predicates: `<field> <op> <literal>` where `<op>` is `==`, `!=`, `<`, `<=`, `>`, `>=`, or `in` (with `[lit, ...]`)\n"
            "- Literals: single-quoted string `'...'`, integer/float, `true`/`false`, `null`\n"
            "- Boolean operators with precedence: `NOT` (highest) > `AND` > `OR` (lowest), case-insensitive keywords, plus `(...)`.\n"
            "- Missing field on a row evaluates as `None`. Ordering comparisons (`<`, `<=`, `>`, `>=`) with `None` or mismatched types return `False`.\n"
            "- Raise `ValueError` on invalid syntax. Do NOT use `eval`."
        ),
        "reference": """
import re

_TOK_RE = re.compile(
    r"\\s*(?:(==|!=|<=|>=|[<>(),\\[\\]])|'([^']*)'|([A-Za-z_][A-Za-z0-9_]*)|(-?\\d+(?:\\.\\d+)?))"
)

def _tokenize(expr: str):
    toks = []
    pos = 0
    while pos < len(expr):
        if expr[pos].isspace():
            pos += 1
            continue
        m = _TOK_RE.match(expr, pos)
        if not m:
            raise ValueError(f"bad token at {pos}")
        pos = m.end()
        sym, sq, ident, num = m.groups()
        if sym is not None:
            toks.append(("SYM", sym))
        elif sq is not None:
            toks.append(("STR", sq))
        elif num is not None:
            toks.append(("NUM", float(num) if "." in num else int(num)))
        else:
            lo = ident.lower()
            if lo in ("and", "or", "not", "in"):
                toks.append(("KW", lo))
            elif lo == "true":
                toks.append(("LIT", True))
            elif lo == "false":
                toks.append(("LIT", False))
            elif lo == "null":
                toks.append(("LIT", None))
            else:
                toks.append(("ID", ident))
    return toks

def filter_rows(rows: list[dict], expr: str) -> list[dict]:
    toks = _tokenize(expr)
    if not toks:
        raise ValueError("empty expr")
    pos = 0
    def peek():
        return toks[pos] if pos < len(toks) else None
    def parse_or():
        nonlocal pos
        fn = parse_and()
        while peek() == ("KW", "or"):
            pos += 1
            rhs = parse_and()
            lhs = fn
            fn = lambda r, a=lhs, b=rhs: a(r) or b(r)
        return fn
    def parse_and():
        nonlocal pos
        fn = parse_not()
        while peek() == ("KW", "and"):
            pos += 1
            rhs = parse_not()
            lhs = fn
            fn = lambda r, a=lhs, b=rhs: a(r) and b(r)
        return fn
    def parse_not():
        nonlocal pos
        if peek() == ("KW", "not"):
            pos += 1
            sub = parse_not()
            return lambda r, s=sub: not s(r)
        return parse_atom()
    def parse_lit():
        nonlocal pos
        t = peek()
        if t and t[0] in ("STR", "NUM", "LIT"):
            pos += 1
            return t[1]
        raise ValueError(f"expected literal, got {t}")
    def parse_atom():
        nonlocal pos
        if peek() == ("SYM", "("):
            pos += 1
            fn = parse_or()
            if peek() != ("SYM", ")"):
                raise ValueError("missing )")
            pos += 1
            return fn
        t = peek()
        if not t or t[0] != "ID":
            raise ValueError(f"expected field, got {t}")
        field = t[1]; pos += 1
        op = peek()
        if op == ("KW", "in"):
            pos += 1
            if peek() != ("SYM", "["):
                raise ValueError("expected [")
            pos += 1
            vals = []
            if peek() != ("SYM", "]"):
                vals.append(parse_lit())
                while peek() == ("SYM", ","):
                    pos += 1
                    vals.append(parse_lit())
            if peek() != ("SYM", "]"):
                raise ValueError("missing ]")
            pos += 1
            return lambda r, f=field, vs=vals: r.get(f) in vs
        if not op or op[0] != "SYM" or op[1] not in ("==", "!=", "<", "<=", ">", ">="):
            raise ValueError(f"bad op {op}")
        sym = op[1]; pos += 1
        lit = parse_lit()
        def pred(r, f=field, s=sym, v=lit):
            rv = r.get(f)
            if s == "==": return type(rv) is type(v) and rv == v if isinstance(rv, bool) or isinstance(v, bool) else rv == v
            if s == "!=": return not (type(rv) is type(v) and rv == v if isinstance(rv, bool) or isinstance(v, bool) else rv == v)
            if rv is None or v is None or isinstance(rv, bool) or isinstance(v, bool):
                return False
            try:
                if s == "<": return rv < v
                if s == "<=": return rv <= v
                if s == ">": return rv > v
                if s == ">=": return rv >= v
            except TypeError:
                return False
        return pred
    pred = parse_or()
    if pos != len(toks):
        raise ValueError("trailing tokens")
    return [r for r in rows if pred(r)]
""",
        "tests": """
rows = [
    {"id": "a", "pool": "ondemand", "cost": 0.5, "ok": True},
    {"id": "b", "pool": "quota", "cost": 0.0, "ok": True},
    {"id": "c", "pool": "ondemand", "cost": 2.0, "ok": False},
    {"id": "d", "pool": "ondemand", "ok": True},
]
assert [r["id"] for r in filter_rows(rows, "pool == 'ondemand' AND cost <= 1.0 AND NOT ok == false")] == ["a"]
assert [r["id"] for r in filter_rows(rows, "cost == null OR id in ['b', 'c']")] == ["b", "c", "d"]
assert [r["id"] for r in filter_rows(rows, "NOT (pool == 'quota' OR cost > 1.0)")] == ["a", "d"]
""",
    },
    {
        "id": "t22_shortest_path_constrained",
        "category": "algorithms",
        "prompt": (
            "Write a Python function `min_cost_path(edges: list[tuple[str, str, int, int]], src: str, dst: str, max_latency: int) -> int | None`.\n"
            "Each directed edge is `(u, v, cost, latency)` with `cost >= 0` and `latency >= 0`.\n"
            "Find the minimum total `cost` of a path from `src` to `dst` whose total `latency <= max_latency`, "
            "or `None` if no such path exists. (If `src == dst`, return `0` when `max_latency >= 0` else `None`.)"
        ),
        "reference": """
import heapq

def min_cost_path(edges, src: str, dst: str, max_latency: int):
    if max_latency < 0:
        return None
    if src == dst:
        return 0
    adj = {}
    for u, v, c, lat in edges:
        adj.setdefault(u, []).append((v, c, lat))
    # Dijkstra over (cost, latency, node) with Pareto dominance pruning per node
    pq = [(0, 0, src)]
    best_lat = {}  # node -> smallest latency seen so far (since costs are popped non-decreasing!)
    while pq:
        cost, lat, u = heapq.heappop(pq)
        if u == dst:
            return cost
        if u in best_lat and lat >= best_lat[u]:
            continue
        best_lat[u] = lat
        for v, ec, el in adj.get(u, ()):
            nlat = lat + el
            if nlat <= max_latency and (v not in best_lat or nlat < best_lat[v]):
                heapq.heappush(pq, (cost + ec, nlat, v))
    return None
""",
        "tests": """
edges = [
    ("A", "B", 1, 10),
    ("B", "D", 1, 10),   # cost 2, lat 20
    ("A", "C", 5, 3),
    ("C", "D", 5, 3),    # cost 10, lat 6
    ("A", "B", 4, 4),    # cost 4, lat 4 -> B->D (1,10) => cost 5, lat 14
    ("B", "C", 0, 1),    # A->B(4,4)->C(0,1)->D(5,3) => cost 9, lat 8
]
assert min_cost_path(edges, "A", "D", 20) == 2
assert min_cost_path(edges, "A", "D", 14) == 5
assert min_cost_path(edges, "A", "D", 8) == 9
assert min_cost_path(edges, "A", "D", 6) == 10
assert min_cost_path(edges, "A", "D", 5) is None
assert min_cost_path(edges, "A", "A", 0) == 0
""",
    },
    {
        "id": "t23_streaming_percentile",
        "category": "debugging",
        "prompt": (
            "Write a Python class `SlidingQuantile` that maintains observations `(timestamp: float, value: float)` "
            "over a sliding time window of length `window_secs`:\n"
            "- `__init__(self, window_secs: float)`\n"
            "- `add(self, ts: float, value: float) -> None`: ignores NaN/inf values; records `(ts, value)`.\n"
            "- `quantile(self, q: float, now: float) -> float | None`: considers all points with "
            "`now - window_secs <= ts <= now` (points strictly older than `now - window_secs` may be pruned; "
            "future points `ts > now` are excluded from the query without being deleted!). "
            "Returns `None` if no points in window. Otherwise computes linear-interpolated quantile `q in [0, 1]` "
            "(matching `sorted_vals[idx]` where `idx = q * (n - 1)`, interpolating between `floor(idx)` and `ceil(idx)`). "
            "Raise `ValueError` if `not (0.0 <= q <= 1.0)`."
        ),
        "reference": """
import math

class SlidingQuantile:
    def __init__(self, window_secs: float):
        self.window_secs = window_secs
        self._pts = []

    def add(self, ts: float, value: float) -> None:
        if math.isfinite(ts) and math.isfinite(value):
            self._pts.append((ts, value))

    def quantile(self, q: float, now: float):
        if not (0.0 <= q <= 1.0):
            raise ValueError("q must be in [0, 1]")
        lo = now - self.window_secs
        vals = sorted(v for t, v in self._pts if lo <= t <= now)
        if not vals:
            return None
        pos = q * (len(vals) - 1)
        i = int(math.floor(pos))
        j = int(math.ceil(pos))
        if i == j:
            return float(vals[i])
        return vals[i] + (pos - i) * (vals[j] - vals[i])
""",
        "tests": """
sq = SlidingQuantile(10.0)
for t, v in [(0.0, 100.0), (5.0, 10.0), (8.0, 20.0), (10.0, 40.0), (12.0, 999.0), (9.0, float("nan"))]:
    sq.add(t, v)
assert sq.quantile(0.5, now=10.0) == 30.0  # [10, 20, 40, 100] -> (20+40)/2 = 30
assert sq.quantile(0.5, now=12.0) == 30.0  # [10, 20, 40, 999] -> (20+40)/2 = 30
assert abs(sq.quantile(0.25, now=12.0) - 17.5) < 1e-9
assert sq.quantile(0.5, now=100.0) is None
""",
    },
    {
        "id": "t24_template_renderer",
        "category": "parsing",
        "prompt": (
            "Write a Python function `render_template(template: str, ctx: dict) -> str` supporting:\n"
            "- Variable substitution `{{ key }}` and dotted paths `{{ a.b.c }}` (missing keys raise `KeyError`)\n"
            "- Escaped literal braces `\\{{` -> `{{`\n"
            "- Conditionals `{% if a.b %}...{% else %}...{% endif %}` (optional `{% else %}`, nestable! "
            "Missing keys in `if` condition evaluate as falsy rather than raising `KeyError`)\n"
            "- Loops `{% for item in items %}...{% endfor %}` (nestable; shadows outer `item` inside the loop only)\n"
            "- Raise `ValueError` on unclosed tags or mismatched `{% endif %}` / `{% endfor %}` / `{% else %}`."
        ),
        "reference": """
import re

_TAG_RE = re.compile(r"(\\\\\\{\\{|\\{\\{.*?\\}\\}|\\{%.*?%\\})", re.DOTALL)

def _lookup(ctx: dict, path: str, strict: bool):
    cur = ctx
    for part in path.split("."):
        if isinstance(cur, dict) and part in cur:
            cur = cur[part]
        else:
            if strict:
                raise KeyError(path)
            return None
    return cur

def _parse_block(tokens, pos, stop_tags):
    nodes = []
    while pos < len(tokens):
        tok = tokens[pos]
        if tok == "\\\\{{":
            nodes.append(("TEXT", "{{"))
            pos += 1
        elif tok.startswith("{{") and tok.endswith("}}"):
            expr = tok[2:-2].strip()
            if not expr:
                raise ValueError("empty var")
            nodes.append(("VAR", expr))
            pos += 1
        elif tok.startswith("{%") and tok.endswith("%}"):
            body = tok[2:-2].strip()
            if body in stop_tags:
                return nodes, body, pos + 1
            if body.startswith("if "):
                cond = body[3:].strip()
                t_nodes, end_tag, pos = _parse_block(tokens, pos + 1, {"else", "endif"})
                if end_tag == "else":
                    f_nodes, end_tag2, pos = _parse_block(tokens, pos, {"endif"})
                    if end_tag2 != "endif":
                        raise ValueError("missing endif")
                elif end_tag == "endif":
                    f_nodes = []
                else:
                    raise ValueError("missing endif")
                nodes.append(("IF", cond, t_nodes, f_nodes))
            elif body.startswith("for "):
                rest = body[4:].strip()
                if " in " not in rest:
                    raise ValueError("bad for tag")
                var, seq = [x.strip() for x in rest.split(" in ", 1)]
                body_nodes, end_tag, pos = _parse_block(tokens, pos + 1, {"endfor"})
                if end_tag != "endfor":
                    raise ValueError("missing endfor")
                nodes.append(("FOR", var, seq, body_nodes))
            else:
                raise ValueError(f"unexpected tag: {body}")
        else:
            nodes.append(("TEXT", tok))
            pos += 1
    if stop_tags:
        raise ValueError(f"unclosed block expecting {stop_tags}")
    return nodes, None, pos

def _eval_nodes(nodes, ctx) -> str:
    out = []
    for n in nodes:
        kind = n[0]
        if kind == "TEXT":
            out.append(n[1])
        elif kind == "VAR":
            out.append(str(_lookup(ctx, n[1], strict=True)))
        elif kind == "IF":
            _, cond, t_nodes, f_nodes = n
            branch = t_nodes if _lookup(ctx, cond, strict=False) else f_nodes
            out.append(_eval_nodes(branch, ctx))
        elif kind == "FOR":
            _, var, seq_expr, body_nodes = n
            seq = _lookup(ctx, seq_expr, strict=True)
            for item in seq:
                child = dict(ctx)
                child[var] = item
                out.append(_eval_nodes(body_nodes, child))
    return "".join(out)

def render_template(template: str, ctx: dict) -> str:
    tokens = [t for t in _TAG_RE.split(template) if t]
    nodes, _, _ = _parse_block(tokens, 0, set())
    return _eval_nodes(nodes, ctx)
""",
        "tests": """
tpl = "Hello \\\\{{ {{ user.name }} }}{% if user.admin %}[ADMIN]{% else %}[USER]{% endif %}: {% for x in items %}{% if x.ok %}{{ x.k }}{% endif %}{% endfor %}|{{ x }}"
res = render_template(tpl, {
    "user": {"name": "Spike", "admin": True},
    "items": [{"k": "a", "ok": True}, {"k": "b", "ok": False}, {"k": "c", "ok": True}],
    "x": "outer",
})
assert res == "Hello {{ Spike }}[ADMIN]: ac|outer", res
assert render_template("{% if missing.key %}yes{% else %}no{% endif %}", {}) == "no"
for bad in ["{% if a %}x", "{% for x in y %}z{% endif %}", "{% else %}"]:
    try:
        render_template(bad, {"a": 1, "y": []})
        assert False, bad
    except ValueError:
        pass
""",
    },
]


def suite_sha256() -> str:
    canonical = json.dumps(
        [{"id": t["id"], "category": t["category"], "prompt": t["prompt"], "tests": t["tests"]} for t in TASKS],
        sort_keys=True,
        separators=(",", ":"),
    ).encode("utf-8")
    return hashlib.sha256(canonical).hexdigest()


def grade_code(code: str, tests: str, timeout_secs: float = 5.0) -> tuple[bool, str]:
    """Run candidate code + hidden tests in an isolated python3 -I subprocess."""
    script = f"{code}\n\n# --- hidden tests ---\n{tests}\n"
    with tempfile.TemporaryDirectory(prefix="arouter-eval-") as tmp:
        path = Path(tmp) / "solution.py"
        path.write_text(script, encoding="utf-8")
        try:
            proc = subprocess.run(
                [sys.executable, "-I", str(path)],
                cwd=tmp,
                capture_output=True,
                text=True,
                timeout=timeout_secs,
            )
        except subprocess.TimeoutExpired:
            return False, "timeout"
        if proc.returncode == 0:
            return True, "ok"
        err = (proc.stderr or proc.stdout).strip().splitlines()
        return False, (err[-1][:200] if err else f"exit {proc.returncode}")


def main() -> int:
    if "--self-test" in sys.argv:
        failed = 0
        for t in TASKS:
            ok, msg = grade_code(t["reference"], t["tests"])
            status = "PASS" if ok else f"FAIL ({msg})"
            print(f"  {t['id']:32} {status}")
            if not ok:
                failed += 1
        print(f"\nSuite {RECIPE_VERSION}: {len(TASKS) - failed}/{len(TASKS)} reference solutions passed (sha256={suite_sha256()[:12]})")
        return 1 if failed else 0
    print(f"Suite {RECIPE_VERSION}: {len(TASKS)} tasks (sha256={suite_sha256()})")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
