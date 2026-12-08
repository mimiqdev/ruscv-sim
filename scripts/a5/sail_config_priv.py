"""Derive the privileged / Sv39 oracle configuration from ACT4 Sail 0.10.

Mirrors sail_config.py, enabling exactly I + Zicsr + Zifencei + S + U +
Svbare + Sv39 and hardware A/D PTE updates (`memory.translation.dirty_update =
True`) matching ruscv-sim's Sv39 profile. Sv48, Sv57, Svnapot, Svpbmt, and
hypervisor extensions stay disabled.
"""
import json
import pathlib
import re

source = pathlib.Path(".a5/upstream/config/spike/spike-rv64-max/sail.json")
config = json.loads(re.sub(r"//[^\n]*", "", source.read_text()))
config.pop("$schema", None)


def disable_optional(node):
    if isinstance(node, dict):
        for key, value in node.items():
            if key == "supported":
                node[key] = False
            else:
                disable_optional(value)


disable_optional(config["extensions"])
config["extensions"]["V"]["support_level"] = "Disabled"
for name in ("Zicsr", "Zifencei", "S", "U", "Svbare", "Sv39"):
    config["extensions"][name]["supported"] = True
config["base"]["writable_misa"] = False
config["memory"]["pmp"]["count"] = 0
config["memory"]["pmp"]["usable_count"] = 0
config["memory"]["translation"]["dirty_update"] = True
pathlib.Path(".a5/config/sail.json").write_text(json.dumps(config, indent=2) + "\n")
enabled = sorted(name for name, value in config["extensions"].items()
                 if (value.get("supported") if isinstance(value, dict) else False))
pathlib.Path(".a5/config/sail-enabled.json").write_text(
    json.dumps({"enabled_extensions": enabled,
                "dirty_update": config["memory"]["translation"]["dirty_update"]}, indent=2) + "\n")
if enabled != ["S", "Sv39", "Svbare", "U", "Zicsr", "Zifencei"]:
    raise SystemExit(f"unexpected enabled extensions: {enabled}")
