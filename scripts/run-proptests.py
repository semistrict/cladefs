#!/usr/bin/env python3
# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Discover and run workspace `proptest!` tests at nightly case counts via Bazel.

Scans `crates/*/src/**/*.rs` and `crates/*/tests/**/*.rs` for both block-form `proptest! { ... }`
macros and inline `proptest!(...)` invocations inside `#[test]` functions, resolves each crate's
Bazel Rust test target (`_bin` when `isolated = True` or `hvf_entitlement = True`), builds the
discovered targets once, and runs only the matched property tests in parallel with
`PROPTEST_CASES`, `PROPTEST_RNG_SEED`, and `PROPTEST_DISABLE_FAILURE_PERSISTENCE=1`.
"""

import argparse
from concurrent.futures import ThreadPoolExecutor, as_completed
import os
from pathlib import Path
import re
import signal
import subprocess
import sys
import threading
import xml.etree.ElementTree as ET

ROOT = Path(__file__).resolve().parent.parent

# Tests that have their own dedicated hunter jobs in `.github/workflows/hunt.yml`.
EXCLUDED_TESTS = frozenset({
    "a_compromised_vm_process_harms_no_tenant_beside_it",
})

# Matches `proptest!` macro invocations followed by `{` or `(`.
PROPTEST_MACRO_RE = re.compile(r"\bproptest!\s*([{(])")
# Matches `#[test]` (or `#[tokio::test...]`) attributes followed by optional attributes/vis and `fn NAME`.
TEST_FN_RE = re.compile(
    r"#\[(?:[a-zA-Z0-9_]+::)*test(?:\([^)]*\))?\]"
    r"(?:\s*#\[[^\]]*\])*"
    r"\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?(?:unsafe\s+)?fn\s+([a-zA-Z_][a-zA-Z0-9_]*)\s*[<(]"
)
RULE_START_RE = re.compile(r"\b(?:cladefs_)?rust_test\s*\(")
ATTR_NAME_RE = re.compile(r'\bname\s*=\s*"([^"]+)"')
ATTR_ISOLATED_RE = re.compile(r"\b(?:isolated|hvf_entitlement)\s*=\s*True\b")
ATTR_SRCS_RE = re.compile(r"\bsrcs\s*=\s*\[([^\]]*)\]", re.DOTALL)
STRING_LIT_RE = re.compile(r'"([^"]+)"')


def strip_rust_comments_and_strings(text: str) -> str:
    """Replace Rust comments and string/char literals with spaces, preserving newlines and offsets.

    Keeping byte/char lengths identical avoids false matches on `proptest!` or `{}` inside
    doc comments, line comments, block comments, or string literals while keeping character
    indices aligned with `text`.
    """
    out = []
    i = 0
    n = len(text)
    while i < n:
        ch = text[i]
        nxt = text[i + 1] if i + 1 < n else ""

        # Line comment: // ... \n
        if ch == "/" and nxt == "/":
            while i < n and text[i] != "\n":
                out.append(" ")
                i += 1
            continue

        # Nested block comment: /* ... */
        if ch == "/" and nxt == "*":
            depth = 1
            out.append("  ")
            i += 2
            while i < n and depth > 0:
                if i + 1 < n and text[i] == "/" and text[i + 1] == "*":
                    depth += 1
                    out.append("  ")
                    i += 2
                elif i + 1 < n and text[i] == "*" and text[i + 1] == "/":
                    depth -= 1
                    out.append("  ")
                    i += 2
                else:
                    out.append("\n" if text[i] == "\n" else " ")
                    i += 1
            continue

        # Raw string literal: r###"..."### or br###"..."###
        if ch == "r" or (ch == "b" and nxt == "r"):
            start = i
            j = i + (2 if ch == "b" else 1)
            hashes = 0
            while j < n and text[j] == "#":
                hashes += 1
                j += 1
            if j < n and text[j] == '"':
                # Only treat as raw string if not preceded by an identifier character.
                prev = text[start - 1] if start > 0 else ""
                if not (prev.isalnum() or prev == "_"):
                    out.append(" " * (j - start + 1))
                    i = j + 1
                    closing = '"' + "#" * hashes
                    while i < n:
                        if text.startswith(closing, i):
                            out.append(" " * len(closing))
                            i += len(closing)
                            break
                        out.append("\n" if text[i] == "\n" else " ")
                        i += 1
                    continue

        # Standard string literal: "..." or b"..."
        if ch == '"' or (ch == "b" and nxt == '"'):
            if ch == "b":
                out.append("  ")
                i += 2
            else:
                out.append(" ")
                i += 1
            while i < n:
                c = text[i]
                if c == "\\" and i + 1 < n:
                    out.append("\n" if text[i + 1] == "\n" else "  ")
                    i += 2
                elif c == '"':
                    out.append(" ")
                    i += 1
                    break
                else:
                    out.append("\n" if c == "\n" else " ")
                    i += 1
            continue

        # Byte / char literal like '{' or '\n' (avoid tripping on lifetimes like `'a`).
        if ch == "'" or (ch == "b" and nxt == "'"):
            start = i
            j = i + (2 if ch == "b" else 1)
            if j < n and text[j] == "\\":
                # Escaped char literal: '\x7f', '\u{...}', '\'', etc.
                k = j + 2
                while k < n and text[k] not in ("'", "\n") and k - j <= 10:
                    k += 1
                if k < n and text[k] == "'":
                    out.append(" " * (k - start + 1))
                    i = k + 1
                    continue
            elif j + 1 < n and text[j] != "'" and text[j] != "\n" and text[j + 1] == "'":
                out.append(" " * (j + 2 - start))
                i = j + 2
                continue

        out.append(ch)
        i += 1
    return "".join(out)


def find_matching_delim(text: str, open_pos: int, open_ch: str, close_ch: str) -> int:
    """Return the index of the matching closing delimiter, or len(text) if unterminated."""
    depth = 0
    i = open_pos
    n = len(text)
    while i < n:
        c = text[i]
        if c == open_ch:
            depth += 1
        elif c == close_ch:
            depth -= 1
            if depth == 0:
                return i
        i += 1
    return n


def extract_proptest_fns(source: str) -> set[str]:
    """Return every Rust test function name driven by `proptest!` in `source`."""
    cleaned = strip_rust_comments_and_strings(source)
    if "proptest!" not in cleaned:
        return set()

    found: set[str] = set()

    # 1. Block-form `proptest! { #[test] fn foo(...) { ... } ... }`.
    block_spans: list[tuple[int, int]] = []
    for match in PROPTEST_MACRO_RE.finditer(cleaned):
        delim = match.group(1)
        if delim != "{":
            continue
        open_pos = match.end() - 1
        close_pos = find_matching_delim(cleaned, open_pos, "{", "}")
        block_spans.append((open_pos, close_pos))
        body = cleaned[open_pos + 1 : close_pos]
        for fn_match in TEST_FN_RE.finditer(body):
            found.add(fn_match.group(1))

    # 2. Inline `proptest!(...)` inside an enclosing `#[test] fn foo(...) { ... }`.
    inline_positions = [
        m.start() for m in PROPTEST_MACRO_RE.finditer(cleaned) if m.group(1) == "("
    ]
    if inline_positions:
        for fn_match in TEST_FN_RE.finditer(cleaned):
            fn_start = fn_match.start()
            if any(start <= fn_start <= end for start, end in block_spans):
                continue
            brace_pos = cleaned.find("{", fn_match.end())
            if brace_pos == -1:
                continue
            fn_end = find_matching_delim(cleaned, brace_pos, "{", "}")
            if any(brace_pos < pos < fn_end for pos in inline_positions):
                found.add(fn_match.group(1))

    return found - EXCLUDED_TESTS


def strip_starlark_comments_and_strings(text: str) -> str:
    """Replace Starlark `#` comments and quoted strings with spaces, preserving offsets."""
    out = []
    i = 0
    n = len(text)
    while i < n:
        ch = text[i]
        if ch == "#":
            while i < n and text[i] != "\n":
                out.append(" ")
                i += 1
            continue
        if ch in ('"', "'"):
            quote = ch
            triple = text[i : i + 3] == quote * 3
            delim = quote * 3 if triple else quote
            out.append(" " * len(delim))
            i += len(delim)
            while i < n:
                if not triple and text[i] == "\\" and i + 1 < n:
                    out.append("\n" if text[i + 1] == "\n" else "  ")
                    i += 2
                elif text.startswith(delim, i):
                    out.append(" " * len(delim))
                    i += len(delim)
                    break
                else:
                    out.append("\n" if text[i] == "\n" else " ")
                    i += 1
            continue
        out.append(ch)
        i += 1
    return "".join(out)


def parse_build_bazel_tests(build_text: str) -> list[dict[str, object]]:
    """Parse `(cladefs_)?rust_test(...)` invocations in a crate's BUILD.bazel."""
    rules = []
    cleaned = strip_starlark_comments_and_strings(build_text)
    for match in RULE_START_RE.finditer(cleaned):
        open_pos = match.end() - 1
        close_pos = find_matching_delim(cleaned, open_pos, "(", ")")
        raw_block = build_text[open_pos + 1 : close_pos]
        name_m = ATTR_NAME_RE.search(raw_block)
        if not name_m:
            continue
        name = name_m.group(1)
        isolated = bool(ATTR_ISOLATED_RE.search(raw_block))
        srcs: list[str] = []
        srcs_m = ATTR_SRCS_RE.search(raw_block)
        if srcs_m:
            srcs = STRING_LIT_RE.findall(srcs_m.group(1))
        rules.append({"name": name, "isolated": isolated, "srcs": srcs})
    return rules


def resolve_bazel_target(crate_dir: Path, rel_path: Path, rules: list[dict[str, object]]) -> str | None:
    """Resolve a Rust source file inside `crate_dir` to its Bazel test binary label."""
    crate_name = crate_dir.name
    rel_posix = rel_path.as_posix()

    chosen = None
    if rel_posix.startswith("tests/"):
        for rule in rules:
            if rel_posix in rule["srcs"]:
                chosen = rule
                break
    else:
        default_name = f"{crate_name}_test"
        for rule in rules:
            if rule["name"] == default_name:
                chosen = rule
                break
        if chosen is None:
            for rule in rules:
                if not rule["srcs"] and not str(rule["name"]).endswith(
                    ("_shuttle_test", "_loom_test", "_fuzz_test")
                ):
                    chosen = rule
                    break

    if chosen is None:
        return None
    target_name = f"{chosen['name']}_bin" if chosen["isolated"] else str(chosen["name"])
    return f"//crates/{crate_name}:{target_name}"


def discover(root: Path = ROOT) -> dict[str, list[str]]:
    """Discover `{bazel_target: sorted_test_fn_names}` across `root/crates`."""
    crates_dir = root / "crates"
    discovered: dict[str, set[str]] = {}
    if not crates_dir.is_dir():
        return {}

    for crate_dir in sorted(p for p in crates_dir.iterdir() if p.is_dir()):
        build_file = crate_dir / "BUILD.bazel"
        if not build_file.is_file():
            continue
        rules = parse_build_bazel_tests(build_file.read_text(encoding="utf-8"))
        if not rules:
            continue

        for sub in ("src", "tests"):
            sub_dir = crate_dir / sub
            if not sub_dir.is_dir():
                continue
            for rs_file in sorted(sub_dir.rglob("*.rs")):
                fns = extract_proptest_fns(rs_file.read_text(encoding="utf-8"))
                if not fns:
                    continue
                target = resolve_bazel_target(crate_dir, rs_file.relative_to(crate_dir), rules)
                if target is None:
                    continue
                discovered.setdefault(target, set()).update(fns)

    return {target: sorted(fns) for target, fns in sorted(discovered.items())}


def parse_target_meta(xml_text: str) -> tuple[dict[str, str], list[str]]:
    """Extract `env` and `args` attributes from `bazel query --output=xml`."""
    root = ET.fromstring(xml_text)
    target_env: dict[str, str] = {}
    target_args: list[str] = []
    rule = root.find("rule")
    if rule is not None:
        for child in rule:
            if child.tag == "dict" and child.attrib.get("name") == "env":
                for pair in child.findall("pair"):
                    elems = list(pair)
                    if len(elems) == 2 and "value" in elems[0].attrib and "value" in elems[1].attrib:
                        target_env[elems[0].attrib["value"]] = elems[1].attrib["value"]
            elif child.tag == "list" and child.attrib.get("name") == "args":
                for item in child.findall("string"):
                    if "value" in item.attrib:
                        target_args.append(item.attrib["value"])
    return target_env, target_args


def match_compiled_tests(compiled_names: list[str], fn_names: list[str]) -> list[str]:
    """Return compiled libtest names whose final path segment is in `fn_names`."""
    wanted = set(fn_names)
    return [name for name in compiled_names if name.rsplit("::", 1)[-1] in wanted]


def run_proptests(
    discovered: dict[str, list[str]],
    cases: int,
    seed: int,
    replay_path: Path | None,
    sequential: bool,
    filter_re: re.Pattern[str] | None,
) -> int:
    if filter_re is not None:
        filtered: dict[str, list[str]] = {}
        for target, fns in discovered.items():
            kept = [fn for fn in fns if filter_re.search(f"{target} {fn}")]
            if kept:
                filtered[target] = kept
        discovered = filtered

    if not discovered:
        print("run-proptests: no proptest targets discovered", file=sys.stderr)
        return 1

    targets = sorted(discovered)
    if replay_path is not None:
        replay_path.parent.mkdir(parents=True, exist_ok=True)
        sha = os.environ.get("GITHUB_SHA", "HEAD")
        replay_path.write_text(
            f"# At {sha}:\n"
            f"scripts/run-proptests.py --cases {cases} --seed {seed}\n",
            encoding="utf-8",
        )

    print(
        f"run-proptests: building {len(targets)} targets "
        f"(PROPTEST_CASES={cases}, PROPTEST_RNG_SEED={seed})",
        flush=True,
    )
    subprocess.run(["bazel", "build", *targets], check=True)

    matched: list[tuple[str, str, dict[str, str], str]] = []
    for target in targets:
        cquery = subprocess.run(
            ["bazel", "cquery", "--output=files", target],
            capture_output=True,
            text=True,
            check=True,
        )
        bins = [line.strip() for line in cquery.stdout.splitlines() if line.strip()]
        if not bins:
            print(f"run-proptests: skipping {target} (no executable on this platform)", file=sys.stderr)
            continue
        binary = bins[0]
        if not os.access(binary, os.X_OK):
            print(f"run-proptests: {target} produced non-executable {binary!r}", file=sys.stderr)
            return 1

        xml_proc = subprocess.run(
            ["bazel", "query", "--output=xml", target],
            capture_output=True,
            text=True,
            check=True,
        )
        t_env, t_args = parse_target_meta(xml_proc.stdout)

        listed = subprocess.run(
            [binary, "--list", "--format", "terse", *t_args],
            capture_output=True,
            text=True,
            check=True,
        )
        compiled = [
            line[: -len(": test")]
            for line in listed.stdout.splitlines()
            if line.endswith(": test")
        ]
        target_matches = match_compiled_tests(compiled, discovered[target])
        if not target_matches:
            print(
                f"run-proptests: {target} matched 0 compiled tests for {discovered[target]}",
                file=sys.stderr,
            )
            return 1
        for test_name in target_matches:
            matched.append((target, binary, t_env, test_name))

    if not matched:
        print("run-proptests: 0 compiled tests matched across all targets", file=sys.stderr)
        return 1

    lock = threading.Lock()
    active_pids: set[int] = set()
    stop_signal: list[int] = []

    def kill_pgid(pid: int) -> None:
        try:
            os.killpg(pid, signal.SIGKILL)
        except ProcessLookupError:
            pass

    def handle_signal(signum: int, _frame: object) -> None:
        stop_signal.append(signum)
        for pid in list(active_pids):
            kill_pgid(pid)

    signal.signal(signal.SIGINT, handle_signal)
    signal.signal(signal.SIGTERM, handle_signal)

    def run_one(item: tuple[str, str, dict[str, str], str]) -> tuple[str, str, int, str, str]:
        target, binary, t_env, name = item
        if stop_signal:
            return target, name, 128 + stop_signal[0], "", "interrupted\n"
        env = dict(os.environ)
        for k, v in t_env.items():
            env.setdefault(k, v)
        env["PROPTEST_CASES"] = str(cases)
        env["PROPTEST_RNG_SEED"] = str(seed)
        env["PROPTEST_DISABLE_FAILURE_PERSISTENCE"] = "1"
        abs_bin = os.path.abspath(binary)
        runfiles_main = f"{abs_bin}.runfiles/_main"
        cwd = runfiles_main if os.path.isdir(runfiles_main) else os.getcwd()
        proc = subprocess.Popen(
            [abs_bin, "--exact", "--nocapture", name],
            cwd=cwd,
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            start_new_session=True,
        )
        with lock:
            active_pids.add(proc.pid)
        if stop_signal:
            kill_pgid(proc.pid)
        try:
            out, err = proc.communicate()
            return target, name, proc.returncode, out, err
        finally:
            with lock:
                active_pids.discard(proc.pid)

    workers = 1 if sequential else max(1, min(len(matched), os.cpu_count() or 4))
    failures = []
    with ThreadPoolExecutor(max_workers=workers) as pool:
        for fut in as_completed([pool.submit(run_one, item) for item in matched]):
            target, name, rc, out, err = fut.result()
            if rc != 0:
                failures.append((target, name, rc, out, err))
                print(f"FAIL {target} {name} (exit {rc})", flush=True)
            else:
                print(f"PASS {target} {name}", flush=True)

    for target, name, rc, out, err in sorted(failures):
        print(f"\n=== FAIL {target} {name} (exit {rc}) ===", file=sys.stderr)
        if out:
            sys.stderr.write(out)
        if err:
            sys.stderr.write(err)

    passed = len(matched) - len(failures)
    print(f"run-proptests: {passed}/{len(matched)} passed (cases={cases}, seed={seed})", flush=True)
    return 1 if failures else 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--list", action="store_true", help="print discovered targets and test names")
    parser.add_argument("--cases", type=int, default=256, help="PROPTEST_CASES value (default: 256)")
    parser.add_argument("--seed", type=int, default=1, help="PROPTEST_RNG_SEED value (default: 1)")
    parser.add_argument("--replay", type=Path, help="write replay command to this path")
    parser.add_argument("--filter", default="", help="regex filtering `<target> <test_name>`")
    parser.add_argument("--sequential", action="store_true", help="run matched tests sequentially")
    args = parser.parse_args(argv)

    if args.cases < 1:
        sys.exit("run-proptests: --cases must be >= 1")
    if args.seed < 0:
        sys.exit("run-proptests: --seed must be >= 0")

    discovered = discover(ROOT)
    filter_re = re.compile(args.filter) if args.filter else None

    if args.list:
        for target, fns in discovered.items():
            for fn in fns:
                line = f"{target}\t{fn}"
                if filter_re is None or filter_re.search(line):
                    print(line)
        return 0

    return run_proptests(
        discovered=discovered,
        cases=args.cases,
        seed=args.seed,
        replay_path=args.replay,
        sequential=args.sequential,
        filter_re=filter_re,
    )


if __name__ == "__main__":
    sys.exit(main())
