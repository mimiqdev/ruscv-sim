"""Declarative UDB, Sail 0.17.1, and ACT4 0.3.0 config generation."""
from __future__ import annotations

import copy
import json
from pathlib import Path
import shutil

SCRIPTS_DIR = Path(__file__).resolve().parent
VALID_ISA_PROFILES = frozenset({"rv64ima", "rv64imac", "rv64imafd", "rv64imafdc", "rva23-scalar", "rva23u64", "rva23s64"})
VALID_MAX_PAGING_MODES = frozenset({"sv39", "sv48", "sv57"})
VALID_PMP_ENTRIES = frozenset({0, 16})

DEFAULT_UDB_PARAMS: dict = {
    "NON_STANDARD_EXTENSION_IMPLEMENTED": False,
    "MEI_INTR_IMPL": False,
    "MSI_INTR_IMPL": True,
    "MTI_INTR_IMPL": True,
    "WFI_FINITE": True,
    "WFI_U_MODE": False,
    "MXLEN": 64,
    "PRECISE_SYNCHRONOUS_EXCEPTIONS": True,
    "TRAP_ON_ECALL_FROM_M": True,
    "TRAP_ON_EBREAK": True,
    "MARCHID_IMPLEMENTED": False,
    "MIMPID_IMPLEMENTED": False,
    "VENDOR_ID_BANK": 0,
    "VENDOR_ID_OFFSET": 0,
    "MISALIGNED_LDST": False,
    "MISALIGNED_LDST_EXCEPTION_PRIORITY": "high",
    "TRAP_ON_ILLEGAL_WLRL": False,
    "TRAP_ON_UNIMPLEMENTED_INSTRUCTION": True,
    "TRAP_ON_RESERVED_INSTRUCTION": True,
    "TRAP_ON_UNIMPLEMENTED_CSR": True,
    "REPORT_VA_IN_MTVAL_ON_BREAKPOINT": False,
    "REPORT_VA_IN_MTVAL_ON_LOAD_MISALIGNED": True,
    "REPORT_VA_IN_MTVAL_ON_STORE_AMO_MISALIGNED": True,
    "REPORT_VA_IN_MTVAL_ON_INSTRUCTION_MISALIGNED": True,
    "REPORT_VA_IN_MTVAL_ON_LOAD_ACCESS_FAULT": True,
    "REPORT_VA_IN_MTVAL_ON_STORE_AMO_ACCESS_FAULT": True,
    "REPORT_VA_IN_MTVAL_ON_INSTRUCTION_ACCESS_FAULT": True,
    "REPORT_ENCODING_IN_MTVAL_ON_ILLEGAL_INSTRUCTION": True,
    "MTVAL_WIDTH": 64,
    "CONFIG_PTR_ADDRESS": 0,
    "PMA_GRANULARITY": 3,
    "PHYS_ADDR_WIDTH": 56,
    "M_MODE_ENDIANNESS": "little",
    "MISA_CSR_IMPLEMENTED": True,
    "MTVEC_ACCESS": "rw",
    "MTVEC_MODES": [0, 1],
    "MTVEC_BASE_ALIGNMENT_DIRECT": 4,
    "MTVEC_BASE_ALIGNMENT_VECTORED": 4,
    "MTVEC_ILLEGAL_WRITE_BEHAVIOR": "retain",
    "NUM_PMP_ENTRIES": 0,
    "HPM_COUNTER_EN": [False] * 32,
    "MCOUNTINHIBIT_IMPLEMENTED": True,
    "COUNTINHIBIT_EN": [False] * 32,
    "MCOUNTENABLE_EN": [False] * 32,
}

DEFAULT_HYPERVISOR_UDB_PARAMS: dict = {
    "VSXLEN": [64],
    "VUXLEN": [64],
    "VMID_WIDTH": 14,
    "GSTAGE_MODE_BARE": True,
    "VSSTAGE_MODE_BARE": True,
    "VS_MODE_ENDIANNESS": "little",
    "VU_MODE_ENDIANNESS": "little",
    "MUTABLE_MISA_H": False,
    "NUM_EXTERNAL_GUEST_INTERRUPTS": 0,
    "VSTVEC_MODES": [0, 1],
    "TRAP_ON_ECALL_FROM_VS": True,
    "HEDELEG_IAM_WRITABLE": True,
    "IGNORE_INVALID_VSATP_MODE_WRITES_WHEN_V_EQ_ZERO": True,
    "REPORT_ENCODING_IN_VSTVAL_ON_ILLEGAL_INSTRUCTION": True,
    "REPORT_ENCODING_IN_VSTVAL_ON_VIRTUAL_INSTRUCTION": True,
    "REPORT_GPA_IN_HTVAL_ON_GUEST_PAGE_FAULT": True,
    "REPORT_GPA_IN_TVAL_ON_INSTRUCTION_GUEST_PAGE_FAULT": True,
    "REPORT_GPA_IN_TVAL_ON_INTERMEDIATE_GUEST_PAGE_FAULT": True,
    "REPORT_GPA_IN_TVAL_ON_LOAD_GUEST_PAGE_FAULT": True,
    "REPORT_GPA_IN_TVAL_ON_STORE_AMO_GUEST_PAGE_FAULT": True,
    "REPORT_VA_IN_VSTVAL_ON_BREAKPOINT": False,
    "REPORT_VA_IN_VSTVAL_ON_INSTRUCTION_ACCESS_FAULT": True,
    "REPORT_VA_IN_VSTVAL_ON_INSTRUCTION_MISALIGNED": True,
    "REPORT_VA_IN_VSTVAL_ON_INSTRUCTION_PAGE_FAULT": True,
    "REPORT_VA_IN_VSTVAL_ON_LOAD_ACCESS_FAULT": True,
    "REPORT_VA_IN_VSTVAL_ON_LOAD_MISALIGNED": True,
    "REPORT_VA_IN_VSTVAL_ON_LOAD_PAGE_FAULT": True,
    "REPORT_VA_IN_VSTVAL_ON_STORE_AMO_ACCESS_FAULT": True,
    "REPORT_VA_IN_VSTVAL_ON_STORE_AMO_MISALIGNED": True,
    "REPORT_VA_IN_VSTVAL_ON_STORE_AMO_PAGE_FAULT": True,
    "TINST_VALUE_ON_BREAKPOINT": "always zero",
    "TINST_VALUE_ON_FINAL_INSTRUCTION_GUEST_PAGE_FAULT": "always zero",
    "TINST_VALUE_ON_FINAL_LOAD_GUEST_PAGE_FAULT": "always zero",
    "TINST_VALUE_ON_FINAL_STORE_AMO_GUEST_PAGE_FAULT": "always zero",
    "TINST_VALUE_ON_INSTRUCTION_ADDRESS_MISALIGNED": "always zero",
    "TINST_VALUE_ON_LOAD_ACCESS_FAULT": "always zero",
    "TINST_VALUE_ON_LOAD_ADDRESS_MISALIGNED": "always zero",
    "TINST_VALUE_ON_LOAD_PAGE_FAULT": "always zero",
    "TINST_VALUE_ON_MCALL": "always zero",
    "TINST_VALUE_ON_SCALL": "always zero",
    "TINST_VALUE_ON_STORE_AMO_ACCESS_FAULT": "always zero",
    "TINST_VALUE_ON_STORE_AMO_ADDRESS_MISALIGNED": "always zero",
    "TINST_VALUE_ON_STORE_AMO_PAGE_FAULT": "always zero",
    "TINST_VALUE_ON_UCALL": "always zero",
    "TINST_VALUE_ON_VIRTUAL_INSTRUCTION": "always zero",
    "TINST_VALUE_ON_VSCALL": "always zero",
    # Baseline when Zicntr/Zihpm are absent; build_udb_config enables [0:2] for
    # Zicntr and [3:31] for Zihpm (all 32 bits under rva23s64 + Sscofpmf).
    "HCOUNTENABLE_EN": [False] * 32,
}

DEFAULT_SMSTATEEN_UDB_PARAMS: dict = {
    "MSTATEEN_ENVCFG_TYPE": "rw",
    "MSTATEEN0_C_TYPE": "read-only-0",
    "MSTATEEN0_SE0_TYPE": "rw",
}

DEFAULT_HYPERVISOR_MEDELEG_BITS = (0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 12, 13, 15, 20, 21, 22, 23)
DEFAULT_HYPERVISOR_MIDELEG_BITS = (1, 2, 5, 6, 9, 10)
LCOFI_INTERRUPT_BIT = 13
DEFAULT_HYPERVISOR_MEDELEG_HEX = "0x0000_0000_00F0_B7FF"
DEFAULT_HYPERVISOR_MIDELEG_HEX = "0x0000_0000_0000_0222"
DEFAULT_HYPERVISOR_MIDELEG_SSCOFPMF_HEX = "0x0000_0000_0000_2222"
DEFAULT_HYPERVISOR_VMIDLEN = 14
DEFAULT_TRANSFORMED_INSTRUCTION_KEYS = (
    "load_address_misaligned",
    "load_access_fault",
    "load_page_fault",
    "load_guest_page_fault",
    "samo_address_misaligned",
    "samo_access_fault",
    "samo_page_fault",
    "samo_guest_page_fault",
)


def load_selections(path: Path | None = None) -> dict[str, dict]:
    target = path or (SCRIPTS_DIR / "selections.json")
    data = json.loads(target.read_text(encoding="utf-8"))
    if data.get("schema_version") != 1:
        raise ValueError(f"Unsupported selections schema_version: {data.get('schema_version')}")
    selections: dict[str, dict] = {}
    for entry in data.get("selections", []):
        name = entry.get("name")
        if not isinstance(name, str) or not name:
            raise ValueError(f"Invalid selection name: {entry!r}")
        if name in selections:
            raise ValueError(f"Duplicate selection name: {name}")
        validate_selection(entry)
        selections[name] = entry
    if not selections:
        raise ValueError("selections.json must define at least one selection")
    return selections


def validate_selection(entry: dict) -> None:
    required = (
        "name",
        "description",
        "isa_profile",
        "act_extensions",
        "expected_tests",
        "test_dirs",
        "include_priv_tests",
        "exclude",
        "max_cycles",
        "host_timeout_s",
        "udb_extensions",
        "udb_params",
        "sail_overrides",
    )
    for key in required:
        if key not in entry:
            raise ValueError(f"Selection {entry.get('name')!r} missing required key {key!r}")
    if entry["isa_profile"] not in VALID_ISA_PROFILES:
        raise ValueError(f"Selection {entry['name']!r} has invalid isa_profile {entry['isa_profile']!r}")
    max_paging = entry.get("max_paging")
    if max_paging is not None and max_paging not in VALID_MAX_PAGING_MODES:
        raise ValueError(f"Selection {entry['name']!r} has invalid max_paging {max_paging!r}")
    pmp_entries = entry.get("pmp_entries")
    if pmp_entries is not None and (
        isinstance(pmp_entries, bool)
        or not isinstance(pmp_entries, int)
        or pmp_entries not in VALID_PMP_ENTRIES
    ):
        raise ValueError(f"Selection {entry['name']!r} has invalid pmp_entries {pmp_entries!r}")
    for flag_key in ("svinval", "svnapot", "svade", "svadu", "hypervisor"):
        flag_val = entry.get(flag_key)
        if flag_val is not None and not isinstance(flag_val, bool):
            raise ValueError(f"Selection {entry['name']!r} has invalid {flag_key} {flag_val!r}")
    if not isinstance(entry["act_extensions"], list) or not entry["act_extensions"]:
        raise ValueError(f"Selection {entry['name']!r} must have non-empty act_extensions")
    if isinstance(entry["expected_tests"], bool) or not isinstance(entry["expected_tests"], int) or entry["expected_tests"] <= 0:
        raise ValueError(f"Selection {entry['name']!r} expected_tests must be positive int")
    if not isinstance(entry["test_dirs"], list) or not entry["test_dirs"]:
        raise ValueError(f"Selection {entry['name']!r} must have non-empty test_dirs")
    if not isinstance(entry["include_priv_tests"], bool):
        raise ValueError(f"Selection {entry['name']!r} include_priv_tests must be bool")
    if not isinstance(entry["max_cycles"], int) or entry["max_cycles"] <= 0:
        raise ValueError(f"Selection {entry['name']!r} max_cycles must be positive int")
    if not isinstance(entry["host_timeout_s"], int) or entry["host_timeout_s"] <= 0:
        raise ValueError(f"Selection {entry['name']!r} host_timeout_s must be positive int")


def strip_jsonc_comments(text: str) -> str:
    """Strip `//` and `/* ... */` comments outside JSON string literals."""
    out: list[str] = []
    i = 0
    n = len(text)
    in_string = False
    while i < n:
        ch = text[i]
        if in_string:
            out.append(ch)
            if ch == "\\" and i + 1 < n:
                out.append(text[i + 1])
                i += 2
                continue
            if ch == '"':
                in_string = False
            i += 1
            continue
        if ch == '"':
            in_string = True
            out.append(ch)
            i += 1
        elif ch == "/" and i + 1 < n and text[i + 1] == "/":
            i += 2
            while i < n and text[i] != "\n":
                i += 1
        elif ch == "/" and i + 1 < n and text[i + 1] == "*":
            i += 2
            while i + 1 < n and not (text[i] == "*" and text[i + 1] == "/"):
                if text[i] == "\n":
                    out.append("\n")
                i += 1
            i += 2
        else:
            out.append(ch)
            i += 1
    return "".join(out)


def _is_tagged_union(node: object) -> bool:
    return isinstance(node, dict) and len(node) == 1 and next(iter(node)) in ("Some", "None")


def _deep_merge(base: dict, overrides: dict) -> dict:
    for key, value in overrides.items():
        if isinstance(value, dict) and isinstance(base.get(key), dict) and not _is_tagged_union(value) and not _is_tagged_union(base.get(key)):
            _deep_merge(base[key], value)
        else:
            base[key] = copy.deepcopy(value)
    return base


def _disable_all_sail_extensions(node: object) -> None:
    if isinstance(node, dict):
        for key, value in node.items():
            if key in ("supported", "mutable_misa") and isinstance(value, bool):
                node[key] = False
            else:
                _disable_all_sail_extensions(value)


def derive_sail_config(template_text: str, sail_overrides: dict, *, pmp_entries: int = 0) -> dict:
    """Build a Sail 0.17.1 config from the pinned upstream template."""
    config = json.loads(strip_jsonc_comments(template_text))
    config.pop("$schema", None)
    _disable_all_sail_extensions(config["extensions"])
    config["extensions"]["V"]["support_level"] = "Disabled"
    config["extensions"]["Zicsr"]["supported"] = True
    config["extensions"]["Zifencei"]["supported"] = True
    config["extensions"]["Svbare"]["sfence_vma_illegal_if_svbare_only"] = False
    config["extensions"]["S"]["interrupts"] = {
        "software": {"supported": False},
        "external": {"supported": False},
        "timer": {"supported": False},
    }

    config["base"]["xlen"] = 64
    config["base"]["E"] = False
    config["base"]["misa"]["implemented"] = True
    config["base"]["medeleg"]["delegatable_bits"]["value"] = "0x0000_0000_0000_B3FF"
    config["base"]["xtval_nonzero"]["software_breakpoint"] = False

    config["memory"]["pmp"]["count"] = pmp_entries
    config["memory"]["pmp"]["usable_count"] = pmp_entries
    if pmp_entries > 0:
        config["memory"]["pmp"]["grain"] = 0
        config["memory"]["pmp"]["tor_supported"] = True
        config["memory"]["pmp"]["na4_supported"] = True
        config["memory"]["pmp"]["napot_supported"] = True
    config["memory"]["asidlen"] = 0
    config["memory"]["misaligned"]["exceptions"]["load_store"] = {"Some": "AlignmentException"}
    config["memory"]["misaligned"]["exceptions"]["amo"] = {"Some": "AlignmentException"}
    config["memory"]["misaligned"]["exceptions"]["lrsc"] = {"Some": "AlignmentException"}

    merged = _deep_merge(config, sail_overrides)
    exts = merged["extensions"]
    s_on = bool(exts.get("S", {}).get("supported", False))
    f_on = bool(exts.get("F", {}).get("supported", False))
    v_on = exts.get("V", {}).get("support_level", "Disabled") != "Disabled"
    h_on = bool(exts.get("H", {}).get("supported", False))
    mstatus_override = sail_overrides.get("base", {}).get("mstatus", {})
    if "fs_legal_states" not in mstatus_override:
        merged["base"]["mstatus"]["fs_legal_states"] = (
            "ExtContext_FourState" if (s_on or f_on) else "ExtContext_Off"
        )
    if "vs_legal_states" not in mstatus_override:
        merged["base"]["mstatus"]["vs_legal_states"] = (
            "ExtContext_FourState" if (s_on or v_on) else "ExtContext_Off"
        )
    if h_on:
        sscofpmf_on = bool(exts.get("Sscofpmf", {}).get("supported", False))
        if "medeleg" not in sail_overrides.get("base", {}):
            merged["base"]["medeleg"]["delegatable_bits"]["value"] = DEFAULT_HYPERVISOR_MEDELEG_HEX
        if "mideleg" not in sail_overrides.get("base", {}):
            merged["base"]["mideleg"] = {
                "delegatable_bits": {
                    "len": "xlen",
                    "value": (
                        DEFAULT_HYPERVISOR_MIDELEG_SSCOFPMF_HEX
                        if sscofpmf_on
                        else DEFAULT_HYPERVISOR_MIDELEG_HEX
                    ),
                },
                "read_only_one_bits": {
                    "len": "xlen",
                    "value": "0x0000_0000_0000_0000",
                },
            }
        if "vmidlen" not in sail_overrides.get("memory", {}):
            merged["memory"]["vmidlen"] = DEFAULT_HYPERVISOR_VMIDLEN
        h_override = sail_overrides.get("extensions", {}).get("H", {})
        h_cfg = merged["extensions"]["H"]
        if "mutable_misa" not in h_override:
            h_cfg["mutable_misa"] = False
        if "geilen" not in h_override:
            h_cfg["geilen"] = 0
        if "hedeleg_zero_writable" not in h_override:
            h_cfg["hedeleg_zero_writable"] = True
        if "implicit_vs_pte_access_sets_gstage_d" not in h_override:
            h_cfg["implicit_vs_pte_access_sets_gstage_d"] = False
        if "guest_page_fault_writes_htval" not in h_override:
            h_cfg["guest_page_fault_writes_htval"] = True
        ti_override = h_override.get("transformed_instruction", {})
        ti_cfg = h_cfg.setdefault("transformed_instruction", {})
        for key in DEFAULT_TRANSFORMED_INSTRUCTION_KEYS:
            if key not in ti_override:
                ti_cfg[key] = False
        sv39_on = bool(exts.get("Sv39", {}).get("supported", False))
        sv48_on = bool(exts.get("Sv48", {}).get("supported", False))
        sv57_on = bool(exts.get("Sv57", {}).get("supported", False))
        if "hgatp_modes" not in h_override:
            h_cfg["hgatp_modes"] = {
                "Sv32x4": False,
                "Sv39x4": sv39_on,
                "Sv48x4": sv48_on,
                "Sv57x4": sv57_on,
            }
        if "vsatp_modes" not in h_override:
            h_cfg["vsatp_modes"] = {
                "Sv32": False,
                "Sv39": sv39_on,
                "Sv48": sv48_on,
                "Sv57": sv57_on,
            }
    stateen_cfg = exts.get("Stateen", {})
    if bool(stateen_cfg.get("Smstateen", {}).get("supported", False)):
        stateen_override = sail_overrides.get("extensions", {}).get("Stateen", {})
        h_stateen_bit = "CSRBit_Writable" if h_on else "CSRBit_ReadOnlyZero"
        stateen_defaults = {
            "mstateen0": {
                "SE0": "CSRBit_Writable",
                "ENVCFG": "CSRBit_Writable",
                "CSRIND": "CSRBit_ReadOnlyZero",
                "CONTEXT": "CSRBit_ReadOnlyZero",
                "P1P13": "CSRBit_ReadOnlyZero",
                "SRMCFG": "CSRBit_ReadOnlyZero",
                "FCSR": "CSRBit_ReadOnlyZero",
                "C": "CSRBit_ReadOnlyZero",
            },
            "mstateen1": {"SE1": h_stateen_bit},
            "mstateen2": {"SE2": h_stateen_bit},
            "mstateen3": {"SE3": h_stateen_bit},
            "hstateen0": {
                "ENVCFG": h_stateen_bit,
                "CSRIND": "CSRBit_ReadOnlyZero",
                "CONTEXT": "CSRBit_ReadOnlyZero",
                "FCSR": "CSRBit_ReadOnlyZero",
                "C": "CSRBit_ReadOnlyZero",
            },
            "sstateen0": {
                "FCSR": "CSRBit_ReadOnlyZero",
                "C": "CSRBit_ReadOnlyZero",
            },
        }
        for reg_name, bit_defaults in stateen_defaults.items():
            reg_override = stateen_override.get(reg_name, {})
            reg_cfg = stateen_cfg.setdefault(reg_name, {})
            for bit_name, bit_value in bit_defaults.items():
                if bit_name not in reg_override:
                    reg_cfg[bit_name] = bit_value
    return merged


def effective_pmp_entries(selection: dict) -> int:
    if selection.get("pmp_entries") is not None:
        return selection["pmp_entries"]
    return 16 if selection.get("isa_profile") == "rva23s64" else 0


def _bitmask_list(bits: tuple[int, ...], width: int = 64) -> list[bool]:
    bit_set = set(bits)
    return [i in bit_set for i in range(width)]


def build_udb_config(selection: dict) -> dict:
    params = copy.deepcopy(DEFAULT_UDB_PARAMS)
    pmp_entries = effective_pmp_entries(selection)
    params["NUM_PMP_ENTRIES"] = pmp_entries
    if pmp_entries > 0:
        params["NUM_USABLE_PMP_ENTRIES"] = pmp_entries
        params["PMP_GRANULARITY"] = 2
        params["PMP_NA4_SUPPORTED"] = True
        params["PMP_NAPOT_SUPPORTED"] = True
        params["PMP_TOR_SUPPORTED"] = True

    ext_names = {ext.get("name") for ext in selection.get("udb_extensions", []) if isinstance(ext, dict)}
    if "H" in ext_names:
        params.update(copy.deepcopy(DEFAULT_HYPERVISOR_UDB_PARAMS))
        params["SV39_VSMODE_TRANSLATION"] = "Sv39" in ext_names
        params["SV39X4_TRANSLATION"] = "Sv39" in ext_names
        params["SV48_VSMODE_TRANSLATION"] = "Sv48" in ext_names
        params["SV48X4_TRANSLATION"] = "Sv48" in ext_names
        params["SV57_VSMODE_TRANSLATION"] = "Sv57" in ext_names
        params["SV57X4_TRANSLATION"] = "Sv57" in ext_names
        params["MEDELEG_DELEGATABLE"] = _bitmask_list(DEFAULT_HYPERVISOR_MEDELEG_BITS)
        mideleg_bits = DEFAULT_HYPERVISOR_MIDELEG_BITS + (
            (LCOFI_INTERRUPT_BIT,) if "Sscofpmf" in ext_names else ()
        )
        params["MIDELEG_DELEGATABLE"] = _bitmask_list(mideleg_bits)
        params["HCOUNTENABLE_EN"] = ["Zicntr" in ext_names] * 3 + ["Zihpm" in ext_names] * 29
    if "Sscofpmf" in ext_names or "Zihpm" in ext_names:
        if "Zicntr" in ext_names:
            params["TIME_CSR_IMPLEMENTED"] = True
        params["HPM_COUNTER_EN"] = [False] * 3 + [True] * 29
        for idx in range(3, 32):
            params[f"HPM_COUNTER{idx}_WIDTH"] = 64
        params["HPM_EVENTS"] = [0, 1]
        params["COUNTINHIBIT_EN"] = [True, False, True] + [True] * 29
        counteren_bits = ["Zicntr" in ext_names] * 3 + [True] * 29
        params["MCOUNTENABLE_EN"] = list(counteren_bits)
        if "S" in ext_names:
            params["SCOUNTENABLE_EN"] = list(counteren_bits)
    if "Smstateen" in ext_names:
        params.update(copy.deepcopy(DEFAULT_SMSTATEEN_UDB_PARAMS))
        h_se_type = "rw" if "H" in ext_names else "read-only-0"
        params["MSTATEEN1_SE1_TYPE"] = h_se_type
        params["MSTATEEN2_SE2_TYPE"] = h_se_type
        params["MSTATEEN3_SE3_TYPE"] = h_se_type
        if "Ssstateen" in ext_names:
            params["SSTATEEN0_C_TYPE"] = "read-only-0"
        if "H" in ext_names:
            params["HSTATEEN_ENVCFG_TYPE"] = "rw"
            params["HSTATEEN0_C_TYPE"] = "read-only-0"

    params.update(selection.get("udb_params", {}))
    return {
        "$schema": "config_schema.json#",
        "kind": "architecture configuration",
        "type": "fully configured",
        "name": selection["name"],
        "description": selection["description"],
        "implemented_extensions": copy.deepcopy(selection["udb_extensions"]),
        "params": params,
    }


def generate_selection_configs(
    selection: dict,
    config_dir: Path,
    upstream_dir: Path,
    *,
    compiler_exe: Path,
    objdump_exe: Path,
    ref_model_exe: Path,
) -> Path:
    """Write `dut.yaml`, `sail.json`, `rvmodel_macros.h`, `link.ld`, and `test_config.yaml`."""
    config_dir.mkdir(parents=True, exist_ok=True)

    dut_yaml_path = config_dir / "dut.yaml"
    dut_yaml_path.write_text(json.dumps(build_udb_config(selection), indent=2) + "\n", encoding="utf-8")

    sail_template = upstream_dir / "config" / "sail" / "sail-rv64-max" / "sail.json"
    sail_cfg = derive_sail_config(
        sail_template.read_text(encoding="utf-8"),
        selection.get("sail_overrides", {}),
        pmp_entries=effective_pmp_entries(selection),
    )
    (config_dir / "sail.json").write_text(json.dumps(sail_cfg, indent=2) + "\n", encoding="utf-8")

    shutil.copyfile(SCRIPTS_DIR / "rvmodel_macros.h", config_dir / "rvmodel_macros.h")
    shutil.copyfile(SCRIPTS_DIR / "link.ld", config_dir / "link.ld")

    test_config = {
        "name": selection["name"],
        "compiler_exe": str(compiler_exe),
        "objdump_exe": str(objdump_exe),
        "ref_model_exe": str(ref_model_exe),
        "udb_config": "dut.yaml",
        "linker_script": "link.ld",
        "dut_include_dir": ".",
        "include_priv_tests": selection["include_priv_tests"],
    }
    test_config_path = config_dir / "test_config.yaml"
    test_config_path.write_text(json.dumps(test_config, indent=2) + "\n", encoding="utf-8")
    return test_config_path
