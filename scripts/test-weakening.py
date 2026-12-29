#!/usr/bin/env python3
# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Flags commits that weaken what checks the code, unless their message says why.

A test bent around a bug merges never (AGENTS.md), and models cheat on tests that contradict them,
stronger ones more (ImpossibleBench, doc-17). So a commit that does any of these says why in a
`Weakens-tests:` line of its message (the task of the bug it steps around, or why it is no weaker):

- assertion-removed: more assertions (Rust's assert macros, C's BUG_ON/WARN_ON/lockdep_assert,
  Python's) removed than added, those not moved elsewhere in the commit: a rewrite restating its
  checks isn't flagged, a net loss is.
- bound-loosened: an assertion's bound moved the lenient way (`x < 10` to `x < 20`), the rest of
  it the same. A changed expected value (`assert_eq!(x, 3)` to 4) isn't flagged.
- test-ignored: a test ignored, skipped, or expected to panic, unless the commit adds the test (a
  benchmark run by hand, a test of a panic): one of a name its file had none of before, nor any
  file the commit takes it from, with its test attribute, so that it checks nothing less than
  before (TASK-468).
- test-removed: more #[test]s, or Python test_ methods, removed than added.
- count-lowered: a count of cases, seeds, rounds, iterations or operations lowered.
- generator-narrowed: a property test's inputs filtered or assumed away, or a range in a test's
  file narrowed.
- known-failure-added: a line added to an open bugs' list of failures the runs let be.
- invariant-removed: an invariant or property gone from a Stateright model
  (crates/spec_models/src/*.rs) or historical TLA+ configuration (specs/**/*.cfg), and
  spec-config-narrowed: a model bound constant lowered (`max_takes: 2` to 1, `MaxTakes = 2` to 1).
- mutant-removed: a Stateright spec mutation/reachability check, a spec model file, or a hand
  mutant deleted.
- lint-suppressed: a Rust `#[allow(...)]` / `#![allow(...)]` / `#[cfg_attr(..., allow(...))]`
  lint suppression newly added or broadened (adding `reason = "..."` to an existing allow, or
  moving an allow intact, is not flagged).
- rule-exempted: an inline `scripts/rust-rules.py` exemption marker (`outside the simulation`,
  `sync host_fs:`, `flat-refs-list:`, `real-time-wait:`) newly added in Rust code.
- scope-reduced: a source loses verification, a lint script drops an input or adds an exclusion,
  or a shrink-only legacy allowlist grows. Compare registrations as sets so a replacement cannot
  mask a loss.

Moved lines aren't flagged: a line removed and added back, anywhere in the commit, is a move.

scripts/hooks/commit-msg runs it on what is staged (`git config core.hooksPath scripts/hooks`);
CI on what each push or pull request brings (TASK-444.9), and on what a pull request's squash
lands, its whole change with its title and description for message, which is what main gets
(board 19010). Exits 1, saying each, if a commit weakens a check and its message doesn't say why;
what a message does say why for, it lists.

Usage: scripts/test-weakening.py --staged [--message FILE]
       scripts/test-weakening.py --squash BASE...HEAD --message FILE
       scripts/test-weakening.py RANGE
"""

import json
import re
import sys
from collections import Counter
from dataclasses import dataclass

from pylib import commit_gate, repo
from pylib.layout import KNOWN_LISTS, MUTANTS, SPEC_CONFIG, SPEC_MODEL, TEST_FILE
from pylib.verification import MAP as VERIFICATION, registered

TRAILER = re.compile(r"^Weakens-tests:\s*\S", re.MULTILINE)

# Files whose numbers can be counts of what runs: code, scripts and workflows, not data or notes.
RUNS = re.compile(r"\.(rs|c|h|py|go|ts|tsx|mts|cts|sh|ya?ml|toml)$|^scripts/[^.]+$")


@dataclass(frozen=True)
class Language:
    """What an assertion, an ignored test, a test, a narrowed generator and a function's
    definition, by its `name`, look like in a language's code. A test pattern with a `name` group
    counts tests by name, else all alike. An ignoring line beginning an attribute or a decorator
    (`#[`, `@`) ignores the function defined after it, any other the one it is in."""
    comments: tuple
    assertion: re.Pattern
    ignored: re.Pattern = None
    test: re.Pattern = None
    narrowing: re.Pattern = None
    definition: re.Pattern = None


C = Language(("//", "/*", "*"), re.compile(
    r"\b(BUG_ON|WARN_ON\w*|lockdep_assert\w*|KUNIT_(EXPECT|ASSERT)\w*|static_assert|assert)\s*\("))
TS = Language(
    ("//", "/*", "*"),
    re.compile(r"\bexpect(?:\.\w+)?\s*\(|\bassert(?:\.\w+)?\s*\("),
    ignored=re.compile(
        r"\b(?:it|test|describe)\.(?:skip|todo|fixme)\b|\b(?:xit|xtest|xdescribe)\s*\("
    ),
    test=re.compile(
        r"^\s*(?:it|test)(?:\.(?:only|concurrent|sequential|each|for))?\s*\(\s*[\"'`](?P<name>[^\"'`]+)[\"'`]"
    ),
)
LANGUAGES = {
    ".rs": Language(
        ("//", "/*", "*"),
        re.compile(r"\b(assert(_eq|_ne|_matches)?|debug_assert\w*|prop_assert\w*)!"),
        ignored=re.compile(r"#\[\s*(ignore|should_panic)\b|cfg_attr\(.*\bignore\b"),
        test=re.compile(r"#\[\s*([\w:]+::)?test\b"),
        narrowing=re.compile(r"\bprop_assume!|\.prop_filter(_map)?\("),
        definition=re.compile(r"\bfn\s+(?P<name>\w+)")),
    ".c": C,
    ".h": C,
    ".py": Language(
        ("#",),
        re.compile(r"^\s*assert\s|\bself\.assert\w+\s*\("),
        ignored=re.compile(r"@unittest\.skip|\.skipTest\(|pytest\.mark\.(skip|xfail)"),
        test=re.compile(r"^\s*def\s+(?P<name>test_\w+)"),
        definition=re.compile(r"^\s*def\s+(?P<name>\w+)")),
    ".go": Language(
        ("//", "/*", "*"),
        re.compile(r"\bt\.(Fatal|Error)\w*\(|\b(assert|require)\.\w+\("),
        ignored=re.compile(r"\bt\.Skip\w*\("),
        test=re.compile(r"^func\s+(?P<name>Test\w+)"),
        definition=re.compile(r"^func\s+(?P<name>\w+)")),
    ".ts": TS,
    ".tsx": TS,
    ".mts": TS,
    ".cts": TS,
}
COUNT = re.compile(r"cases|seeds?\b|rounds|iterations|operations|\bops\b|PROPTEST_CASES|\s-s\s")
SPEC_BOUND = re.compile(
    r"\b(max_\w+|num_\w+|MAX_\w+|NUM_\w+|passes|crashes|losses|commits|hosts|readers|children"
    r"|versions|depth|steps|runs|takes|epochs|spans|segs|time)\b")
SPEC_INVARIANT_KEY = re.compile(
    r'\bProperty::(?:always|eventually)\s*\(\s*"([^"]+)"'
    r'|\bcheck_intact(?:_sym)?\s*\(\s*([A-Za-z0-9_:]+)'
    r'|\bcheck_live_config\s*\(\s*"([^"]+)"'
    r'|\b([A-Z]\w*Model::[A-Z][A-Z0-9_]+)\b')
SPEC_MUTANT_KEY = re.compile(
    r'\bcheck_(?:mutation|reaches)\s*\(\s*"([^"]+)"'
    r'|"((?:[^"/]+/)?(?:No|Reaches)[A-Z]\w*)"'
    r'|\(\s*(Rule::[A-Z]\w*)\s*,'
    r'|\bomit:\s*Some\((Rule::[A-Z]\w*)\)')
CONFIG_SECTION = re.compile(r"^([A-Z_]+)\b")
CHECKED = {"INVARIANT", "INVARIANTS", "PROPERTY", "PROPERTIES"}
NUMBER = re.compile(r"\d+")
# A comparison with a number: the operator, and which side the number is on.
BOUND = re.compile(r"(?<![-=<>])(<=?|>=?)\s*(\d+)|(\d+)\s*(<=?|>=?)(?![=>])")
MATCHER_BOUND = re.compile(r"\.toBe(Less|Greater)Than(?:OrEqual)?\s*\(\s*(\d+)\s*\)")


@dataclass(frozen=True)
class Line:
    path: str
    number: int
    text: str


@dataclass(frozen=True)
class Flag:
    rule: str
    line: Line

    def __str__(self):
        return f"{self.line.path}:{self.line.number}: {self.rule}: {self.line.text.strip()}"


def git(*args):
    return repo.git("-c", "core.quotePath=false", *args).stdout


def parse(diff):
    """A unified diff's (-U0) removed and added lines, and the files it deletes."""
    removed, added, deleted = [], [], []
    old_path = new_path = None
    old_line = new_line = 0
    for text in diff.splitlines():
        if text.startswith("diff --git "):
            old_path = new_path = None
        elif text.startswith("--- "):
            old_path = None if text == "--- /dev/null" else text[6:].rstrip("\t")
        elif text.startswith("+++ "):
            new_path = None if text == "+++ /dev/null" else text[6:].rstrip("\t")
            if new_path is None and old_path is not None:
                deleted.append(old_path)
        elif text.startswith("@@"):
            match = re.match(r"@@ -(\d+)(?:,\d+)? \+(\d+)(?:,\d+)? @@", text)
            old_line, new_line = int(match.group(1)), int(match.group(2))
        elif text.startswith("-") and old_path is not None:
            removed.append(Line(old_path, old_line, text[1:]))
            old_line += 1
        elif text.startswith("+") and new_path is not None:
            added.append(Line(new_path, new_line, text[1:]))
            new_line += 1
    return removed, added, deleted


def code(line):
    """The line's language and text, if it is code of a source file, not a comment; else None."""
    language = LANGUAGES.get(re.sub(r"^.*(\.\w+)$", r"\1", line.path))
    if language is None:
        return None
    stripped = line.text.strip()
    if stripped.startswith(language.comments) and not stripped.startswith("#["):
        return None
    return language, stripped


def matches(line, kind):
    """The match of the line's language's pattern `kind` in its code, if any."""
    found = code(line)
    if found is None or getattr(found[0], kind) is None:
        return None
    return getattr(found[0], kind).search(found[1])


def test_key(match):
    return match.groupdict().get("name") or "#[test]"


def skeleton(text):
    return NUMBER.sub("#", " ".join(text.split()))


def numbers(text):
    return [int(n) for n in NUMBER.findall(text)]


def bounds(text):
    """Each comparison with a number in text: +1 where a larger number is more lenient
    (`x < 10`, `10 > x`, `.toBeLessThan(10)`), -1 where a smaller one is, with the number."""
    found = []
    for match in BOUND.finditer(text):
        if match.group(1):
            op, number, right = match.group(1), int(match.group(2)), True
        else:
            op, number, right = match.group(4), int(match.group(3)), False
        found.append(((1 if op.startswith("<") else -1) * (1 if right else -1), number))
    for match in MATCHER_BOUND.finditer(text):
        sense = 1 if match.group(1) == "Less" else -1
        found.append((sense, int(match.group(2))))
    return found


def loosened(old, new):
    """Whether an assertion's bounds moved the lenient way, old to new."""
    before, after = bounds(old), bounds(new)
    return len(before) == len(after) and any(
        sense == sense_after and (number_after - number) * sense > 0
        for (sense, number), (sense_after, number_after) in zip(before, after))


def section(old_text, number):
    """The section of a TLA+ configuration (CONSTANTS, INVARIANTS...) its line `number` is in."""
    current = None
    for text in old_text.splitlines()[:number]:
        if match := CONFIG_SECTION.match(text):
            current = match.group(1)
    return current


def runs(lines):
    """Lines added one after another in a file, each run in order."""
    found = []
    for line in lines:
        if found and found[-1][-1].path == line.path and found[-1][-1].number + 1 == line.number:
            found[-1].append(line)
        else:
            found.append([line])
    return found


def defined(lines):
    """The names of the functions the lines define."""
    return {match.group("name") for line in lines if (match := matches(line, "definition"))}


def ignoring_added_tests(added, removed, old_file):
    """The lines of `added` ignoring, skipping or expecting a panic of a test the commit adds: its
    definition, of a name defined in its file before nowhere, nor in a line the commit removes,
    added with the ignoring line and its test attribute, one run of lines."""
    gone = defined(removed)
    before = {}

    def new(path, name):
        if path not in before:
            text = old_file(path) or ""
            before[path] = defined(Line(path, 0, text) for text in text.splitlines())
        return name not in before[path] and name not in gone

    found = set()
    for run in runs(added):
        definitions = [i for i, line in enumerate(run) if matches(line, "definition")]
        for i, line in enumerate(run):
            if not matches(line, "ignored"):
                continue
            if line.text.strip().startswith(("#[", "@")):
                own = next((d for d in definitions if d > i), None)
            else:
                own = next((d for d in reversed(definitions) if d < i), None)
            if own is None:
                continue
            start = max((d + 1 for d in definitions if d < own), default=0)
            if new(line.path, matches(run[own], "definition").group("name")) and \
                    any(matches(header, "test") for header in run[start:own + 1]):
                found.add(line)
    return found


SCANNER = re.compile(r"^scripts/(?:[^/]*(?:rules|lint|headers|scope)[^/]*|check-[^/]+|cocci-guest)\.(?:py|sh)$")
SHRINK_ONLY_JSON_ALLOWLISTS = frozenset({
    "scripts/rust-rules/legacy-test-sleeps.json",
    "scripts/rust-rules/legacy-divider-comments.json",
})
ALLOW_ATTR_START = re.compile(r"#!?\[(?:\s*cfg_attr\(.*,\s*)?(?:allow|expect)\s*\(")
ALLOW_INNER = re.compile(r"\ballow\s*\((.*)\)", re.DOTALL)
ALLOW_REASON_ARG = re.compile(r'\breason\s*=\s*"(?:\\.|[^"\\])*"', re.DOTALL)
RUST_RULES_EXEMPTION = re.compile(
    r"\b(?:outside the simulation|sync host_fs:|flat-refs-list:|real-time-wait:)",
    re.I,
)


def _strip_rust_line_comment(line):
    """Strip trailing `//` comment outside string literals."""
    in_str = False
    i = 0
    while i < len(line):
        ch = line[i]
        if in_str:
            if ch == "\\" and i + 1 < len(line):
                i += 2
                continue
            if ch == '"':
                in_str = False
        else:
            if ch == '"':
                in_str = True
            elif ch == "/" and i + 1 < len(line) and line[i + 1] == "/":
                return line[:i]
        i += 1
    return line


def _extract_allow_lints(text, path):
    """Return list of `(lint_name, Line)` for every lint in `allow(...)` attributes in `text`."""
    if not text:
        return []
    lines = text.splitlines()
    found = []
    i = 0
    n = len(lines)
    while i < n:
        code = _strip_rust_line_comment(lines[i])
        start_match = ALLOW_ATTR_START.search(code)
        if start_match is None:
            i += 1
            continue
        start_line = i + 1
        buf = [code[start_match.start():]]
        depth = buf[0].count("[") - buf[0].count("]")
        j = i + 1
        while depth > 0 and j < n:
            part = _strip_rust_line_comment(lines[j])
            buf.append(part)
            depth += part.count("[") - part.count("]")
            j += 1
        full_attr = " ".join(buf)
        # Extract the parenthesized contents of `allow(...)` / `expect(...)`, respecting parens.
        attr_kw = re.search(r"\b(?:allow|expect)\s*\(", full_attr)
        if attr_kw is not None:
            open_paren = attr_kw.end() - 1
            if open_paren != -1:
                pdepth = 1
                k = open_paren + 1
                in_str = False
                while k < len(full_attr) and pdepth > 0:
                    c = full_attr[k]
                    if in_str:
                        if c == "\\" and k + 1 < len(full_attr):
                            k += 2
                            continue
                        if c == '"':
                            in_str = False
                    else:
                        if c == '"':
                            in_str = True
                        elif c == "(":
                            pdepth += 1
                        elif c == ")":
                            pdepth -= 1
                    k += 1
                inner = full_attr[open_paren + 1:k - 1]
                cleaned = ALLOW_REASON_ARG.sub("", inner)
                for token in cleaned.split(","):
                    lint = " ".join(token.split())
                    if lint and "=" not in lint:
                        found.append((lint, Line(path, start_line, lines[start_line - 1])))
        i = max(i + 1, j)
    return found


def _lint_suppressions(removed, added, old_file, new_file):
    """Flag newly added or broadened Rust `#[allow(...)]` lint suppressions."""
    touched_rs = sorted({line.path for line in (*removed, *added) if line.path.endswith(".rs")})
    if not touched_rs:
        return []
    added_lines_by_path = {}
    for line in added:
        if line.path.endswith(".rs"):
            added_lines_by_path.setdefault(line.path, set()).add(line.number)
    old_counts = Counter()
    new_occurrences = []
    for path in touched_rs:
        old_text = old_file(path)
        new_text = new_file(path)
        if old_text is None and new_text is None:
            # Fallback for callers passing diff-only without file readers.
            for line in removed:
                if line.path == path:
                    for lint, _ in _extract_allow_lints(line.text, path):
                        old_counts[lint] += 1
            for line in added:
                if line.path == path:
                    for lint, _ in _extract_allow_lints(line.text, path):
                        new_occurrences.append((lint, line, True))
            continue
        for lint, _ in _extract_allow_lints(old_text or "", path):
            old_counts[lint] += 1
        added_nums = added_lines_by_path.get(path, set())
        for lint, loc in _extract_allow_lints(new_text or "", path):
            # Prefer reporting occurrences whose attribute starts on an added line.
            is_new = loc.number in added_nums
            new_occurrences.append((lint, loc, is_new))
    new_counts = Counter(lint for lint, _, _ in new_occurrences)
    flags_out = []
    for lint, count in sorted(new_counts.items()):
        extra = count - old_counts[lint]
        if extra <= 0:
            continue
        cands = [loc for item_lint, loc, is_new in new_occurrences if item_lint == lint and is_new]
        if not cands:
            cands = [loc for item_lint, loc, _ in new_occurrences if item_lint == lint]
        for loc in cands[:extra]:
            flags_out.append(Flag(f"lint-suppressed ({lint})", loc))
    return flags_out


def _rule_exemptions(removed, added):
    """Flag newly added inline `scripts/rust-rules.py` exemption comments in Rust files."""
    def markers_in(lines):
        counts = Counter()
        locs = []
        for line in lines:
            if not line.path.endswith(".rs") or line.path.startswith("scripts/"):
                continue
            if "//" not in line.text:
                continue
            comment = line.text.split("//", 1)[1]
            for match in RUST_RULES_EXEMPTION.finditer(comment):
                key = match.group(0).lower()
                counts[key] += 1
                locs.append((key, line))
        return counts, locs

    old_counts, _ = markers_in(removed)
    new_counts, new_locs = markers_in(added)
    flags_out = []
    for key, count in sorted(new_counts.items()):
        extra = count - old_counts[key]
        if extra <= 0:
            continue
        cands = [loc for k, loc in new_locs if k == key]
        for loc in cands[:extra]:
            flags_out.append(Flag(f"rule-exempted ({key})", loc))
    return flags_out


def scope_losses(removed, added, old_file, new_file):
    # Shrink-only JSON allowlists under scripts/rust-rules/ may only shrink once created.
    for path in sorted(SHRINK_ONLY_JSON_ALLOWLISTS):
        if not any(line.path == path for line in (*removed, *added)):
            continue
        old_raw = old_file(path)
        if old_raw is None:
            continue
        new_raw = new_file(path)
        if new_raw is None:
            continue
        try:
            old_map = json.loads(old_raw)
            new_map = json.loads(new_raw)
        except json.JSONDecodeError:
            yield Line(path, 0, "(invalid JSON)")
            continue
        if isinstance(old_map, dict) and isinstance(new_map, dict):
            for key, new_val in sorted(new_map.items()):
                old_val = old_map.get(key)
                if old_val is None or (isinstance(new_val, int) and isinstance(old_val, int) and new_val > old_val):
                    yield Line(path, 0, f"{key}: {old_val} -> {new_val}")
    # Never import or run a historical script from a PR in the commit hook.
    if any(line.path == VERIFICATION for line in (*removed, *added)):
        previous = registered(old_file(VERIFICATION))
        for path, case in sorted(previous - registered(new_file(VERIFICATION))):
            yield Line(VERIFICATION, 0, " ".join((path, *case)))
    # A removed feature or a narrower libtest filter can leave a test target in the graph
    # with no runnable schedules, even when every source registration stays in place.
    replacements = {(line.path, line.text.strip()) for line in added}
    for line in removed:
        if (line.path.endswith("BUILD.bazel") and
                re.search(r'["\'](?:shuttle|shuttle_tests::)["\']|:.*_shuttle_test["\']', line.text)
                and (line.path, line.text.strip()) not in replacements):
            yield line
    # A multiline tuple can lose a crate without changing its assignment or its loop.
    # Include list literals in scripts that select inputs by name; shrink-only exemption
    # tuples (`OFF_HOST_FS_FILES`, `SYNC_HOST_FS_LEGACY_FILES`) weaken when entries are added.
    exemption_tuples = ("OFF_HOST_FS_FILES", "SYNC_HOST_FS_LEGACY_FILES")

    def enclosing_tuple(text, line_number):
        if not text:
            return None
        lines = text.splitlines()
        for idx in range(min(line_number - 1, len(lines) - 1), -1, -1):
            stripped = lines[idx].strip()
            if idx < line_number - 1 and stripped.startswith(")"):
                return None
            match = re.match(r"^([A-Z][A-Z0-9_]*)\s*=\s*\(", stripped)
            if match:
                return match.group(1)
        return None

    for line in removed:
        if SCANNER.match(line.path) and re.match(r"""^\s*["'][\w./*-]+["']\s*,""", line.text):
            if enclosing_tuple(old_file(line.path), line.number) in exemption_tuples:
                continue
            if not any(a.path == line.path and a.text.strip() == line.text.strip() for a in added):
                yield line
    for line in added:
        if (
            line.path == "crates/cladefs/tests/sim/rpc_inventory.rs"
            and "RpcCoverage::OutOfScope" in line.text
            and not any(
                r.path == line.path and r.text.strip() == line.text.strip() for r in removed
            )
        ):
            yield line
        if SCANNER.match(line.path) and re.match(r"""^\s*["'][\w./*-]+["']\s*,""", line.text):
            if enclosing_tuple(new_file(line.path), line.number) in exemption_tuples:
                if not any(r.path == line.path and r.text.strip() == line.text.strip() for r in removed):
                    yield line
    # Also catch edits to the selectors themselves, even if the inventory didn't change.
    # Arbitrary Python predicates cannot be compared exactly. Require a reason for a
    # potential narrowing, including swapping equally sized globs and adding exclusions.
    for before, after, pattern in (
        (removed, added, r"(?:r?glob|walk|rust_files|ls-files|find |crates/|\.rs['\"]|_CRATES|_FILES)"),
        (added, removed, r"(?:exclude|ignore|skip|not in|endswith|startswith|\bcontinue\b|\breturn \[\])"),
    ):
        kept = {(line.path, line.text.strip()) for line in after}
        for line in before:
            if before is removed and SCANNER.match(line.path) \
                    and re.match(r"""^\s*["'][\w./*-]+["']\s*,""", line.text) \
                    and enclosing_tuple(old_file(line.path), line.number) in exemption_tuples:
                continue
            if SCANNER.match(line.path) and not line.text.lstrip().startswith("#") and \
                    (line.path, line.text.strip()) not in kept and re.search(pattern, line.text, re.I):
                yield line


def flags(diff, old_file=lambda path: None, new_file=lambda path: None):
    """What of a commit's diff weakens a check. old_file(path) is a file's text before it."""
    removed, added, deleted = parse(diff)
    found = [Flag("scope-reduced", line) for line in scope_losses(removed, added, old_file, new_file)]
    found.extend(_lint_suppressions(removed, added, old_file, new_file))
    found.extend(_rule_exemptions(removed, added))
    moved = Counter(" ".join(line.text.split()) for line in added)

    def is_move(line):
        key = " ".join(line.text.split())
        if key and moved[key] > 0:
            moved[key] -= 1
            return True
        return False

    # Lines whose numbers alone changed: an assertion's bound, a count, a generator's range.
    pending = {}
    for line in added:
        pending.setdefault((line.path, skeleton(line.text)), []).append(line)
    changed = set()
    for line in removed:
        partners = pending.get((line.path, skeleton(line.text)))
        if not partners or " ".join(line.text.split()) == " ".join(partners[0].text.split()):
            continue
        new = partners.pop(0)
        changed.add(line)
        lowered = any(b < a for a, b in zip(numbers(line.text), numbers(new.text)))
        if matches(line, "assertion"):
            if loosened(line.text, new.text):
                found.append(Flag("bound-loosened", new))
        elif SPEC_CONFIG.search(line.path):
            if lowered:
                found.append(Flag("spec-config-narrowed", new))
        elif SPEC_MODEL.search(line.path) and code(line) is not None and SPEC_BOUND.search(line.text):
            if lowered:
                found.append(Flag("spec-config-narrowed", new))
        elif lowered and RUNS.search(line.path):
            if COUNT.search(line.text) or (TEST_FILE.search(line.path) and ".." in line.text):
                found.append(Flag("count-lowered" if COUNT.search(line.text)
                                  else "generator-narrowed", new))

    tests = Counter()
    first_removed = {}
    assertions_gone = []
    spec_inv_removed = {}
    spec_mut_removed = {}

    def spec_keys(pattern, text):
        return [next(g for g in m.groups() if g is not None) for m in pattern.finditer(text)]

    for line in removed:
        if line in changed or is_move(line):
            continue
        if matches(line, "assertion"):
            assertions_gone.append(line)
        if match := matches(line, "test"):
            tests[test_key(match)] += 1
            first_removed.setdefault(test_key(match), line)
        if SPEC_CONFIG.search(line.path) and line.text.strip() and \
                not line.text.strip().startswith("\\*"):
            old_text = old_file(line.path)
            if old_text is not None and section(old_text, line.number) in CHECKED:
                found.append(Flag("invariant-removed", line))
        if SPEC_MODEL.search(line.path) and (src := code(line)) is not None:
            for key in spec_keys(SPEC_INVARIANT_KEY, src[1]):
                spec_inv_removed.setdefault(key, line)
            for key in spec_keys(SPEC_MUTANT_KEY, src[1]):
                spec_mut_removed.setdefault(key, line)
    removed_texts = Counter(" ".join(line.text.split()) for line in removed)
    assertions_added = 0
    spec_inv_added = set()
    spec_mut_added = set()
    added_tests = ignoring_added_tests(added, removed, old_file)
    for line in added:
        moved_here = removed_texts[" ".join(line.text.split())] > 0
        if matches(line, "assertion") and not moved_here:
            assertions_added += 1
        if SPEC_MODEL.search(line.path) and (src := code(line)) is not None:
            spec_inv_added.update(spec_keys(SPEC_INVARIANT_KEY, src[1]))
            spec_mut_added.update(spec_keys(SPEC_MUTANT_KEY, src[1]))
        if matches(line, "ignored") and not moved_here and line not in added_tests:
            found.append(Flag("test-ignored", line))
        if matches(line, "narrowing"):
            found.append(Flag("generator-narrowed", line))
        if match := matches(line, "test"):
            tests[test_key(match)] -= 1
        if line.path in KNOWN_LISTS and line.text.strip() and \
                not line.text.strip().startswith("#") and \
                not any(r.path == line.path and r.text == line.text for r in removed):
            found.append(Flag("known-failure-added", line))
    if len(assertions_gone) > assertions_added:
        found.extend(Flag(f"assertion-removed ({len(assertions_gone)} removed, "
                          f"{assertions_added} added)", line) for line in assertions_gone)
    for key, line in spec_inv_removed.items():
        if key not in spec_inv_added:
            found.append(Flag("invariant-removed", line))
    for key, line in spec_mut_removed.items():
        if key not in spec_mut_added:
            found.append(Flag("mutant-removed", line))
    for key, count in tests.items():
        if count > 0 and key in first_removed:
            found.append(Flag(f"test-removed ({count} {key} more removed than added)"
                              if key == "#[test]" else "test-removed", first_removed[key]))
    for path in deleted:
        if MUTANTS.search(path) or SPEC_MODEL.search(path):
            found.append(Flag("mutant-removed", Line(path, 0, "(deleted)")))
    return sorted(found, key=lambda flag: (flag.line.path, flag.line.number, flag.rule))


def old_files(revision):
    """A file's text at revision, or None where it has none."""
    def read(path):
        done = repo.git("show", f"{revision}:{path}", check=False)
        return done.stdout if done.returncode == 0 else None
    return read


def staged():
    diff = git("diff", "--cached", "-U0", "-M", "--no-color", "--no-ext-diff")
    return flags(diff, old_files("HEAD"), old_files(""))


def commits(revisions):
    # Merges bring what their parents' commits did, which those are checked for.
    for sha, _ in commit_gate.commits(git, revisions, merges=False):
        diff = git("show", "--format=", "-U0", "-M", "--no-color", "--no-ext-diff", sha)
        message = commit_gate.message(git, sha)
        yield sha[:12], flags(diff, old_files(f"{sha}^"), old_files(sha)), message


def squashed(base, head):
    fork = commit_gate.fork_point(git, base, head)
    diff = git("diff", "-U0", "-M", "--no-color", "--no-ext-diff", fork, head)
    return flags(diff, old_files(fork), old_files(head))


def main():
    return commit_gate.run(
        __doc__, staged, commits, squashed, TRAILER,
        issue="weakens checks", accepted="as its message says why:",
        refused="and its message doesn't say why:",
        advice=("  Say why in a 'Weakens-tests:' line of the message: the task of the bug it "
                "steps around, or why it is no weaker (AGENTS.md: never write a test around a "
                "bug)."))


if __name__ == "__main__":
    sys.exit(main())
