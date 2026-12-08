"""Derive the privileged / Sv39 oracle configuration from ACT4 Sail 0.10.

Mirrors sail_config.py, enabling exactly I + Zicsr + Zifencei + S + U +
Svbare + Sv39 and aligning Sail's architectural parameters with ruscv-sim:
- hardware A/D PTE updates (`memory.translation.dirty_update = True`),
- misaligned loads/stores trapped before translation
  (`memory.misaligned.supported = False`),
- zero `xtval` on software breakpoints
  (`base.xtval_nonzero.software_breakpoint = False`),
- read-only `misa` and zero PMP entries.

Sv48, Sv57, Svnapot, Svpbmt, and hypervisor extensions stay disabled.
"""
import json
import pathlib
import re

EXPECTED_EXTENSIONS = ["S", "Sv39", "Svbare", "U", "Zicsr", "Zifencei"]


def disable_optional(node):
    if isinstance(node, dict):
        for key, value in node.items():
            if key == "supported":
                node[key] = False
            else:
                disable_optional(value)


def derive_priv_config(source_text):
    """Derive the Sail privileged/Sv39 config dict from an upstream JSONC template."""
    config = json.loads(re.sub(r"//[^\n]*", "", source_text))
    config.pop("$schema", None)
    disable_optional(config["extensions"])
    config["extensions"]["V"]["support_level"] = "Disabled"
    for name in ("Zicsr", "Zifencei", "S", "U", "Svbare", "Sv39"):
        config["extensions"][name]["supported"] = True
    config["base"]["writable_misa"] = False
    config["base"]["xtval_nonzero"]["software_breakpoint"] = False
    config["memory"]["pmp"]["count"] = 0
    config["memory"]["pmp"]["usable_count"] = 0
    config["memory"]["misaligned"]["supported"] = False
    config["memory"]["translation"]["dirty_update"] = True
    enabled = sorted(name for name, value in config["extensions"].items()
                     if (value.get("supported") if isinstance(value, dict) else False))
    if enabled != EXPECTED_EXTENSIONS:
        raise ValueError(f"unexpected enabled extensions: {enabled}")
    return config, enabled


def main():
    source = pathlib.Path(".a5/upstream/config/spike/spike-rv64-max/sail.json")
    config, enabled = derive_priv_config(source.read_text())
    pathlib.Path(".a5/config/sail.json").write_text(json.dumps(config, indent=2) + "\n")
    pathlib.Path(".a5/config/sail-enabled.json").write_text(
        json.dumps({
            "enabled_extensions": enabled,
            "dirty_update": config["memory"]["translation"]["dirty_update"],
            "misaligned_supported": config["memory"]["misaligned"]["supported"],
            "software_breakpoint_tval_nonzero": config["base"]["xtval_nonzero"]["software_breakpoint"],
        }, indent=2) + "\n")


if __name__ == "__main__":
    main()
