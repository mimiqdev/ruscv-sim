"""Verify the frozen RV64M selection against every pinned ACT4 M source.

This is deliberately specific to ACT4 4.0.0 headers and reuses the exact
metadata parser from inventory.py, so the frozen RV64I inventory's parse
semantics and this selection cannot drift apart. Unknown header syntax,
revisions or coverage groups require review, exactly as there.

Milestone U1 (D1): every source in `tests/rv64i/M` at the pinned revision,
and nothing else. `Zmmul` and `ZcbM` stay excluded by directory and
extension requirements; a source inside `tests/rv64i/M` whose pinned header
is not the reviewed one raises instead of being carried in.
"""
import argparse
import json
from pathlib import Path

from inventory import build, sha256

MANIFEST = Path("docs/verification/a5-m-source-inventory.json")
PROFILE = "a5-rv64im-nontrapping-proposal-v1"
DIRECTORY = "M"


def selected(manifest):
    identifiers = [s["source"] for s in manifest["sources"]]
    if len(identifiers) != len(set(identifiers)):
        raise ValueError("duplicate M inventory source")
    sources = [s["source"] for s in manifest["sources"] if s["disposition"] == "include"]
    if not sources or len(sources) != len(set(sources)):
        raise ValueError("empty or duplicate selected M sources")
    return sources


def selection(sources):
    """Filter a parsed inventory to the RV64M selection, fail-closed."""
    selected_records = []
    for source in sources:
        parts = Path(source["source"]).parts
        if len(parts) < 4 or parts[:3] != ("tests", "rv64i", DIRECTORY):
            continue
        if (source["required_extensions"] != ["I", "M"]
                or source["params"] != {"MXLEN": 64}
                or source["march"] != "rv64im_zicsr"):
            raise ValueError(f"unreviewed M source: {source['source']}")
        record = dict(source)
        record["disposition"] = "include"
        record["reason"] = "required-m"
        record["coverage_consequence"] = (
            "Nontrapping RV64M integer multiply/divide coverage under --isa rv64ima; "
            "failure remains a blocker.")
        selected_records.append(record)
    if not selected_records:
        raise ValueError("empty upstream M inventory")
    return sorted(selected_records, key=lambda source: source["source"])


def build_m(upstream):
    """Build the expected RV64M manifest from the pinned tree, fail-closed."""
    expected = build(upstream)
    sources = selection(expected["sources"])
    environment_headers = {
        f"tests/env/{path.name}": sha256(path)
        for path in sorted((upstream / "tests/env").iterdir()) if path.is_file()
    }
    return {
        "schema_version": 1,
        "status": expected["status"],
        "act4_commit": expected["act4_commit"],
        "scope": "all tracked tests/rv64i/M/**/*.S at the pinned revision",
        "profile": PROFILE,
        "profile_document": str(MANIFEST),
        "counts": {"required-m": len(sources)},
        "sources": sources,
        "environment_headers": environment_headers,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--upstream", type=Path, default=Path(".a5/upstream"))
    parser.add_argument("--write", action="store_true", help="regenerate proposal for review, never freeze")
    args = parser.parse_args()
    actual = build_m(args.upstream)
    selected(actual)
    if args.write:
        MANIFEST.write_text(json.dumps(actual, indent=2) + "\n")
    elif json.loads(MANIFEST.read_text()) != actual:
        raise ValueError("M selection differs from checked-in manifest")
    print(json.dumps({"status": actual["status"], "sources": len(actual["sources"]),
                      "counts": actual["counts"]}))


if __name__ == "__main__":
    main()
