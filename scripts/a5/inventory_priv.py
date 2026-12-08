"""Verify the frozen privileged / Sv39 selection against pinned ACT4 sources.

This is deliberately specific to ACT4 4.0.0 headers and reuses the exact
metadata parser from inventory.py, so the frozen RV64I inventory's parse
semantics and this selection cannot drift apart. Unknown header syntax,
revisions or coverage groups require review, exactly as there.

Milestone U1 (D1): every RV64/S source in `tests/priv/Svbare` and
`tests/priv/Sv` (excluding Sv32, Sv48, Sv57) is accounted for fail-closed:
- 3 `tests/priv/Svbare/*.S` sources (`required-svbare`)
- 1 `tests/priv/Sv/sv_mstatus_tvm_test.S` source (`required-s-tvm`)
- 28 runnable `tests/priv/Sv/sv39_*.S` sources (`required-sv39`)
- 5 `tests/priv/Sv/sv39_*.S` sources marked `NORUN` upstream, each pinned to
  its exact upstream reason:
  - `sv39_mstatus_sbe_set_Smode.S` and `sv39_mstatus_sbe_and_sum_set_Smode.S`:
    `upstream-norun-sail-big-endian` (pending Sail big-endian support)
  - `sv39_nleaf_pte_DAU_Smode.S` and `sv39_nleaf_pte_DAU_Umode.S`:
    `upstream-norun-sail-0.11` (pending Sail 0.11 release)
  - `sv39_svnapot_not_supported_Smode.S`:
    `upstream-norun-sail-svnapot` (pending Sail Svnapot support)
- 1 `tests/priv/Sv/sv39_satp_access_test.S` source (`sail-asid-width-mismatch`,
  excluded: Sail 0.10 hardcodes ASIDLEN=16 whereas ruscv-sim implements
  ASIDLEN=0 per `tests/bare-metal-riscv-test/rv64i/s4_csr_policy.S`).
"""
import argparse
from collections import Counter
import json
from pathlib import Path

from inventory import build, sha256

MANIFEST = Path("docs/verification/a5-priv-source-inventory.json")
PROFILE = "a5-rv64i-sv39-privileged-proposal-v1"

SAIL_ASID_EXCLUDED = frozenset({
    "tests/priv/Sv/sv39_satp_access_test.S",
})

# Exact pinned upstream NORUN sources mapped to (reason, coverage_consequence)
# matching each file's own upstream ACT4 4.0.0 NORUN comment. Any unreviewed
# NORUN source fails closed instead of inheriting a catch-all reason.
UPSTREAM_NORUN_EXCLUSIONS = {
    "tests/priv/Sv/sv39_mstatus_sbe_and_sum_set_Smode.S": (
        "upstream-norun-sail-big-endian",
        "Marked NORUN in pinned ACT4 4.0.0 pending Sail big-endian support (mstatus.SBE); "
        "ruscv-sim is also little-endian only.",
    ),
    "tests/priv/Sv/sv39_mstatus_sbe_set_Smode.S": (
        "upstream-norun-sail-big-endian",
        "Marked NORUN in pinned ACT4 4.0.0 pending Sail big-endian support (mstatus.SBE); "
        "ruscv-sim is also little-endian only.",
    ),
    "tests/priv/Sv/sv39_nleaf_pte_DAU_Smode.S": (
        "upstream-norun-sail-0.11",
        "Marked NORUN in pinned ACT4 4.0.0 pending Sail 0.11 release (non-leaf PTE D/A/U "
        "checks); non-leaf U/A/D validation is verified by "
        "tests/bare-metal-riscv-test/rv64i/s4_walk_fault.S and tests/s4_sv39_translation.rs.",
    ),
    "tests/priv/Sv/sv39_nleaf_pte_DAU_Umode.S": (
        "upstream-norun-sail-0.11",
        "Marked NORUN in pinned ACT4 4.0.0 pending Sail 0.11 release (non-leaf PTE D/A/U "
        "checks); non-leaf U/A/D validation is verified by "
        "tests/bare-metal-riscv-test/rv64i/s4_walk_fault.S and tests/s4_sv39_translation.rs.",
    ),
    "tests/priv/Sv/sv39_svnapot_not_supported_Smode.S": (
        "upstream-norun-sail-svnapot",
        "Marked NORUN in pinned ACT4 4.0.0 pending Sail Svnapot support; reserved bit 63 "
        "page-fault behavior is verified by tests/bare-metal-riscv-test/rv64i/s4_walk_fault.S.",
    ),
}


def selected(manifest):
    identifiers = [s["source"] for s in manifest["sources"]]
    if len(identifiers) != len(set(identifiers)):
        raise ValueError("duplicate priv inventory source")
    sources = [s["source"] for s in manifest["sources"] if s["disposition"] == "include"]
    if not sources or len(sources) != len(set(sources)):
        raise ValueError("empty or duplicate selected priv sources")
    return sources


def selection(sources):
    """Filter a parsed inventory to the RV64 privileged / Sv39 manifest, fail-closed."""
    records = []
    for source in sources:
        parts = Path(source["source"]).parts
        if len(parts) < 4 or parts[0] != "tests" or parts[1] != "priv":
            continue
        directory = parts[2]
        if directory not in ("Svbare", "Sv"):
            continue
        exts = source["required_extensions"]
        # Skip other paging modes (Sv32, Sv48, Sv57) inside tests/priv/Sv.
        if directory == "Sv" and any(e in exts for e in ("Sv32", "Sv48", "Sv57")):
            continue
        if source["params"] != {}:
            raise ValueError(f"unreviewed priv params: {source['source']}: {source['params']}")

        record = dict(source)
        if directory == "Svbare":
            if exts != ["I", "S"] or source["march"] != "rv${XLEN}i_zicsr":
                raise ValueError(f"unreviewed Svbare source: {source['source']}")
            record["disposition"] = "include"
            record["reason"] = "required-svbare"
            record["coverage_consequence"] = (
                "Privileged RV64 Svbare (M/S/U transitions, MPRV, trap handling) coverage "
                "under --isa rv64ima; failure remains a blocker."
            )
        elif exts == ["I", "S"]:
            if source["march"] != "rv${XLEN}i_zicsr":
                raise ValueError(f"unreviewed Sv S-mode source: {source['source']}")
            record["disposition"] = "include"
            record["reason"] = "required-s-tvm"
            record["coverage_consequence"] = (
                "Privileged RV64 mstatus.TVM trapping on satp and sfence.vma under "
                "--isa rv64ima; failure remains a blocker."
            )
        elif exts == ["I", "NORUN", "Sv39"]:
            if source["march"] != "rv64i_zicsr":
                raise ValueError(f"unreviewed Sv39 NORUN source: {source['source']}")
            norun = UPSTREAM_NORUN_EXCLUSIONS.get(source["source"])
            if norun is None:
                raise ValueError(f"unreviewed Sv39 NORUN source: {source['source']}")
            record["disposition"] = "exclude"
            record["reason"], record["coverage_consequence"] = norun
        elif exts == ["I", "Sv39"]:
            if source["march"] != "rv64i_zicsr":
                raise ValueError(f"unreviewed Sv39 source: {source['source']}")
            if source["source"] in SAIL_ASID_EXCLUDED:
                record["disposition"] = "exclude"
                record["reason"] = "sail-asid-width-mismatch"
                record["coverage_consequence"] = (
                    "Sail 0.10 hardcodes ASIDLEN=16 while ruscv-sim implements ASIDLEN=0; "
                    "satp access and WARL policy are verified by "
                    "tests/bare-metal-riscv-test/rv64i/s4_csr_policy.S."
                )
            else:
                record["disposition"] = "include"
                record["reason"] = "required-sv39"
                record["coverage_consequence"] = (
                    "Privileged RV64 Sv39 translation, permission, superpage, SUM/MXR/MPRV, "
                    "and trap-handling coverage under --isa rv64ima; failure remains a blocker."
                )
        else:
            raise ValueError(f"unreviewed priv/Sv source: {source['source']}: {exts}")
        records.append(record)
    if not records or not any(r["disposition"] == "include" for r in records):
        raise ValueError("empty upstream priv/Sv39 inventory")
    return sorted(records, key=lambda source: source["source"])


def build_priv(upstream):
    """Build the expected privileged/Sv39 manifest from the pinned tree, fail-closed."""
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
        "scope": "all tracked tests/priv/Svbare and RV64/S tests/priv/Sv **/*.S at the pinned revision",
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
    actual = build_priv(args.upstream)
    selected(actual)
    if args.write:
        MANIFEST.write_text(json.dumps(actual, indent=2) + "\n")
    elif json.loads(MANIFEST.read_text()) != actual:
        raise ValueError("priv selection differs from checked-in manifest")
    print(json.dumps({"status": actual["status"], "sources": len(actual["sources"]),
                      "counts": actual["counts"]}))


if __name__ == "__main__":
    main()
