# Structured Profiling Store (`profiles/`)

The user's rule (2026-12-08): profiling and benchmark results live in the repository under `profiles/runs/<id>.json` in a strict, machine-comparable structured format (`profiles/schema.json`, documented in [profiles/SCHEMA.md](../../profiles/SCHEMA.md) and managed by `scripts/profiles.py`), rather than only as prose or ad-hoc markdown tables.

- **Record baselines and after-optimization runs in `profiles/runs/`.**
  Whenever you benchmark, profile CPU/allocations/phase latency, or measure an A/B performance change, save both the baseline and candidate runs as structured JSON records with `source.baseline_id` linking them, and compare them via `scripts/profiles.py compare <baseline> <candidate>`.
- **Evolve the schema as profiling needs grow.**
  Unlike `formats/` (which is frozen), the profiling schema is intentionally **living**: when a new kind of profiling or measurement (e.g., flamegraph trees, hardware PMU counters, lock contention, multi-node cluster timelines, memory timelines, bpftrace histograms) does not fit cleanly into the current schema, **evolve the schema** rather than dumping structured data into `notes` or loosening validation.
  Bump `CURRENT_SCHEMA_VERSION` in `scripts/profiles.py`, update `profiles/schema.json` and `profiles/SCHEMA.md` (with a changelog entry), and update `scripts/profiles.py` validation and comparison logic.
- **Always rewrite ALL old records when evolving the schema.**
  In the same commit that bumps `CURRENT_SCHEMA_VERSION`, migrate **every** existing file in `profiles/runs/*.json` to the new schema version losslessly so there is only ever one schema version in the repository and all historical runs remain directly comparable.
  Never leave old-version records behind or add multi-version compatibility branches to `scripts/profiles.py validate`.
- **Validate before committing:** `python3 scripts/profiles.py validate` and `bazel test //scripts/tests:test_profiles` enforce schema conformance and cross-run links in CI.
