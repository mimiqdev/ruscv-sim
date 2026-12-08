"""Derive the RV64M oracle configuration from the pinned ACT4 Sail 0.10 example.

Mirrors sail_config.py, enabling exactly I + Zicsr + Zifencei + M. Everything
else stays disabled so the oracle cannot accept instructions outside the
selected RV64M profile.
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
for name in ("Zicsr", "Zifencei", "M"):
    config["extensions"][name]["supported"] = True
config["base"]["writable_misa"] = False
config["memory"]["pmp"]["count"] = 0
config["memory"]["pmp"]["usable_count"] = 0
pathlib.Path(".a5/config/sail.json").write_text(json.dumps(config, indent=2) + "\n")
enabled = sorted(name for name, value in config["extensions"].items()
                 if (value.get("supported") if isinstance(value, dict) else False))
pathlib.Path(".a5/config/sail-enabled.json").write_text(
    json.dumps({"enabled_extensions": enabled}, indent=2) + "\n")
if enabled != ["M", "Zicsr", "Zifencei"]:
    raise SystemExit(f"unexpected enabled extensions: {enabled}")
