"""Verify the frozen RV64A (Zaamo + Zalrsc) selection against pinned ACT4 sources.

This is deliberately specific to ACT4 4.0.0 headers and reuses the exact
metadata parser from inventory.py, so the frozen RV64I inventory's parse
semantics and this selection cannot drift apart. Unknown header syntax,
revisions or coverage groups require review, exactly as there.

Milestone U1 (D1): every source in `tests/rv64i/Zaamo` and `tests/rv64i/Zalrsc`
at the pinned revision is accounted for fail-closed. `Zabha`, `Zacas`, and
`ZacasZabha` stay excluded by directory and extension requirements.

`Zalrsc-sc.w-00.S` and `Zalrsc-sc.d-00.S` are explicitly excluded rather than
silently dropped: ACT4 4.0.0 bakes Sail 0.10's implementation-defined LR/SC
reservation policy (8-byte reservation granule that succeeds on `lr.w` + `sc.d`
and does not invalidate on an intervening same-hart store) into `RVTEST_SELFCHECK`,
whereas `ruscv-sim` follows ADR-0002 (exact access-width reservation coverage and
invalidation on overlapping stores, verified by `tests/bare-metal-riscv-test/rv64a/`).
"""
import argparse
from collections import Counter
import json
from pathlib import Path

from inventory import build, sha256

MANIFEST = Path("docs/verification/a5-a-source-inventory.json")
PROFILE = "a5-rv64ia-nontrapping-proposal-v1"

# directory -> (required extensions, march, disposition reason)
DIRECTORIES = {
    "Zaamo": (["I", "Zaamo"], "rv64i_zicsr_zaamo", "required-zaamo"),
    "Zalrsc": (["I", "Zalrsc"], "rv64i_zicsr_zalrsc", "required-zalrsc"),
}

# Exact Zalrsc sources whose ACT4 4.0.0 self-check signatures depend on
# Sail 0.10's implementation-defined reservation policy.
SAIL_LRSC_POLICY_EXCLUDED = frozenset({
    "tests/rv64i/Zalrsc/Zalrsc-sc.w-00.S",
    "tests/rv64i/Zalrsc/Zalrsc-sc.d-00.S",
})


def selected(manifest):
    identifiers = [s["source"] for s in manifest["sources"]]
    if len(identifiers) != len(set(identifiers)):
        raise ValueError("duplicate A inventory source")
    sources = [s["source"] for s in manifest["sources"] if s["disposition"] == "include"]
    if not sources or len(sources) != len(set(sources)):
        raise ValueError("empty or duplicate selected A sources")
    return sources


def selection(sources):
    """Filter a parsed inventory to the RV64A (Zaamo + Zalrsc) manifest, fail-closed."""
    records = []
    for source in sources:
        parts = Path(source["source"]).parts
        if len(parts) < 4 or parts[:2] != ("tests", "rv64i") or parts[2] not in DIRECTORIES:
            continue
        extensions, march, reason = DIRECTORIES[parts[2]]
        if (source["required_extensions"] != extensions
                or source["params"] != {"MXLEN": 64}
                or source["march"] != march):
            raise ValueError(f"unreviewed {parts[2]} source: {source['source']}")
        record = dict(source)
        if source["source"] in SAIL_LRSC_POLICY_EXCLUDED:
            record["disposition"] = "exclude"
            record["reason"] = "sail-lrsc-reservation-policy"
            record["coverage_consequence"] = (
                "ACT4 4.0.0 self-check expects Sail 0.10's implementation-defined LR/SC "
                "policy (succeeding on same-hart intervening stores and lr.w/sc.d width "
                "mismatch); ruscv-sim enforces ADR-0002 reservation invalidation and width "
                "coverage, verified by tests/bare-metal-riscv-test/rv64a/ instead."
            )
        else:
            record["disposition"] = "include"
            record["reason"] = reason
            record["coverage_consequence"] = (
                "Nontrapping RV64A (Zaamo/Zalrsc) atomic instruction coverage under "
                "--isa rv64ima; failure remains a blocker."
            )
        records.append(record)
    if not records or not any(r["disposition"] == "include" for r in records):
        raise ValueError("empty upstream A inventory")
    return sorted(records, key=lambda source: source["source"])


def build_a(upstream):
    """Build the expected RV64A manifest from the pinned tree, fail-closed."""
    expected = build(upstream)
    sources = selection(expected["sources"])
    counts = dict(sorted(Counter(s["reason"] for s in sources).items()))
    environment_headers = {
        f"tests/env/{path.name}": sha256(path)
        for path in sorted((upstream / "tests/env").iterdir()) if path.is_file()
    }
    return {
        "schema_version": 1,
        "status": expected["status"],
        "act4_commit": expected["act4_commit"],
        "scope": "all tracked tests/rv64i/Zaamo and tests/rv64i/Zalrsc **/*.S at the pinned revision",
        "profile": PROFILE,
        "profile_document": str(MANIFEST),
        "counts": counts,
        "sources": sources,
        "environment_headers": environment_headers,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--upstream", type=Path, default=Path(".a5/upstream"))
    parser.add_argument("--write", action="store_true", help="regenerate proposal for review, never freeze")
    args = parser.parse_args()
    actual = build_a(args.upstream)
    selected(actual)
    if args.write:
        MANIFEST.write_text(json.dumps(actual, indent=2) + "\n")
    elif json.loads(MANIFEST.read_text()) != actual:
        raise ValueError("A selection differs from checked-in manifest")
    print(json.dumps({"status": actual["status"], "sources": len(actual["sources"]),
                      "counts": actual["counts"]}))


if __name__ == "__main__":
    main()
