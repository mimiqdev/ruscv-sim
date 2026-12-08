"""Audit executable mapping-symbol regions, including startup and exit code.

The audit accepts 8-digit 32-bit words and 4-digit 16-bit parcels. A parcel is
allowed only when its mnemonic maps, in the caller's `allowed_compressed`
mapping, to the parcel's quadrant (bits [1:0] of the 16-bit halfword). The
default rejects every parcel, so the RV64I smoke audit is unchanged. A mapping
keyed by mnemonic, not quadrant alone, is what separates a Zca-only profile
from excluded neighbours: C.ADDI4SPN, C.LW, C.SW, C.LD and C.SD share quadrant
0, the Zcmop instructions share quadrant 1 with C.NOP/C.LI/C.LUI/C.ADDI, and
the FP compressed loads/stores share quadrants 0 and 2. A 4-digit word whose
quadrant is 3 is not a parcel at all and is reported unsupported.

Floating-point, multiply/divide, atomic, and privileged encodings are likewise
opt-in:
- `allowed_fp` extends the 32-bit opcode set with LOAD-FP, STORE-FP, OP-FP and
  R4, and the mnemonic set with exactly the F and D instruction names plus the
  six Zicsr CSR forms restricted to (`mstatus`, `fcsr`, `fflags`, `frm`).
- `allowed_m` extends the mnemonic set with exactly the 13 RV64M multiply and
  divide instructions (sharing OP `0x33` and OP-32 `0x3b`).
- `allowed_a` extends the opcode set with AMO (`0x2f`) and the mnemonic set
  with exactly the 22 RV64A (Zaamo + Zalrsc) instructions and their optional
  `.aq`/`.rl`/`.aqrl` ordering suffixes (rejecting Zabha and Zacas).
- `allowed_priv` extends the opcode set with SYSTEM (`0x73`) and the mnemonic
  set with the six Zicsr forms plus `ecall`, `ebreak`, `mret`, `sret`, and
  `sfence.vma`, restricting CSR accesses to the exact M/S trap and Sv39 CSR
  set used by the privileged selection.

The defaults reject all of them, so the RV64I smoke and Zca audits are
unchanged.
"""
import bisect
import json
import re
import subprocess

# LOAD-FP, STORE-FP, MADD/MSUB/NMSUB/NMADD and OP-FP.
FP_OPCODES = {0x07, 0x27, 0x43, 0x47, 0x4b, 0x4f, 0x53}
# AMO (Zalrsc + Zaamo).
AMO_OPCODE = 0x2f
# SYSTEM, restricted below to the six Zicsr CSR instruction mnemonics and the
# profile-specific CSR set (plus trap/translation instructions under priv).
SYSTEM_OPCODE = 0x73
CSR_MNEMONICS = {"csrrw", "csrrs", "csrrc", "csrrwi", "csrrsi", "csrrci"}
FP_CSRS = {"mstatus", "fcsr", "fflags", "frm", "0x300", "0x003", "0x001", "0x002"}
# CSRs addressed by the privileged / Sv39 selection and ACT4's trap handler.
# `vsatp` (`0x280`) is intentionally excluded from PRIV_CSRS; only the single
# pinned `mstatus.MPV==1`-guarded read emitted by ACT4's `rvtest_trap_handler.h`
# (never executed without H) is admitted by `is_guarded_handler_vsatp_read`.
PRIV_CSRS = {
    "mstatus", "misa", "medeleg", "mideleg", "mie", "mtvec", "menvcfg",
    "mscratch", "mepc", "mcause", "mtval", "mip",
    "sstatus", "sie", "stvec", "sscratch", "sepc", "scause", "stval", "sip",
    "satp",
    "0x300", "0x301", "0x302", "0x303", "0x304", "0x305", "0x30a",
    "0x340", "0x341", "0x342", "0x343", "0x344",
    "0x100", "0x104", "0x105", "0x140", "0x141", "0x142", "0x143", "0x144",
    "0x180",
}
PRIV_NON_CSR_MNEMONICS = frozenset({"ecall", "ebreak", "mret", "sret", "sfence.vma"})
# Exact 5-instruction window in pinned ACT4 `rvtest_trap_handler.h` that guards
# `csrr t2, vsatp` behind `mstatus.MPV == 1` (unreachable without H).
GUARDED_HANDLER_VSATP_WINDOW = (
    ("300025f3", "csrrs"),  # csrrs a1,mstatus,zero
    ("01859393", "slli"),   # slli  t2,a1,0x18
    ("0003de63", "bge"),    # bge   t2,zero,<vmem_adj_Mepc>
    ("280023f3", "csrrs"),  # csrrs t2,vsatp,zero
    ("03c3d393", "srli"),   # srli  t2,t2,0x3c
)


def is_guarded_handler_vsatp_read(instructions, index):
    """True only for the exact pinned contiguous `mstatus.MPV==1`-guarded vsatp read."""
    if index < 3 or index + 1 >= len(instructions):
        return False
    start = index - 3
    base_addr = instructions[start][0]
    for offset, expected in enumerate(GUARDED_HANDLER_VSATP_WINDOW):
        addr, word, op, _ = instructions[start + offset]
        if addr != base_addr + offset * 4 or (word, op) != expected:
            return False
    return csr_operand(instructions[index][3]) in ("vsatp", "0x280")


def m_mnemonics():
    """Every RV64M instruction name, enumerated explicitly."""
    return frozenset({
        "mul", "mulh", "mulhsu", "mulhu", "div", "divu", "rem", "remu",
        "mulw", "divw", "divuw", "remw", "remuw",
    })


def a_mnemonics():
    """Every RV64A (Zaamo + Zalrsc) instruction name with ordering suffixes.

    Zabha (`.b`/`.h`) and Zacas (`amocas.*`) stay excluded by name.
    """
    bases = (
        "lr.w", "sc.w", "lr.d", "sc.d",
        "amoswap.w", "amoadd.w", "amoxor.w", "amoand.w", "amoor.w",
        "amomin.w", "amomax.w", "amominu.w", "amomaxu.w",
        "amoswap.d", "amoadd.d", "amoxor.d", "amoand.d", "amoor.d",
        "amomin.d", "amomax.d", "amominu.d", "amomaxu.d",
    )
    suffixes = ("", ".aq", ".rl", ".aqrl")
    return frozenset(f"{base}{suffix}" for base in bases for suffix in suffixes)


def priv_mnemonics():
    """Every privileged / Sv39 SYSTEM instruction name admitted by the priv gate."""
    return frozenset(CSR_MNEMONICS | PRIV_NON_CSR_MNEMONICS)


def csr_operand(operands):
    """The CSR field of a SYSTEM instruction: the second objdump operand."""
    fields = [field.strip() for field in operands.split(",")]
    return fields[1] if len(fields) > 1 else ""


def fp_mnemonics():
    """Every F and D instruction name, plus the Zicsr forms FP tests need.

    The set is enumerated rather than inferred from the opcode, so a mnemonic
    outside the selected profile still fails the audit closed.
    """
    names = {"flw", "fsw", "fld", "fsd"}
    for fmt in ("s", "d"):
        for operation in ("fadd", "fsub", "fmul", "fdiv", "fsqrt",
                          "fsgnj", "fsgnjn", "fsgnjx", "fmin", "fmax",
                          "feq", "flt", "fle", "fclass",
                          "fmadd", "fmsub", "fnmsub", "fnmadd"):
            names.add(f"{operation}.{fmt}")
        for width in ("w", "wu", "l", "lu"):
            names.add(f"fcvt.{width}.{fmt}")
            names.add(f"fcvt.{fmt}.{width}")
    names.update({"fcvt.s.d", "fcvt.d.s",
                  "fmv.x.w", "fmv.x.d", "fmv.w.x", "fmv.d.x"})
    return frozenset(names | CSR_MNEMONICS)


def audit(elf, evidence, *, allowed_compressed=None, allowed_fp=False,
          allowed_m=False, allowed_a=False, allowed_priv=False):
    evidence.mkdir(parents=True, exist_ok=True)
    objdump = subprocess.check_output(
        ["riscv64-unknown-elf-objdump", "-d", "-M", "no-aliases", str(elf)], text=True)
    symbols = subprocess.check_output(
        ["riscv64-unknown-elf-nm", "--special-syms", "-n", str(elf)], text=True)
    (evidence / "linked.objdump").write_text(objdump)
    (evidence / "symbols.txt").write_text(symbols)
    mapping = sorted((int(address, 16), name.startswith("$d")) for address, name in
                     re.findall(r"^([0-9a-f]+) \w (\$[dx]\S*)$", symbols, re.M))
    addresses = [address for address, _ in mapping]
    mnemonics = set("""lui auipc jal jalr beq bne blt bge bltu bgeu
lb lh lw ld lbu lhu lwu sb sh sw sd
addi slti sltiu xori ori andi slli srli srai
add sub sll slt sltu xor srl sra or and
addiw slliw srliw sraiw addw subw sllw srlw sraw fence fence.tso""".split())
    allowed = {0x03, 0x0f, 0x13, 0x17, 0x1b, 0x23, 0x33, 0x37, 0x3b, 0x63, 0x67, 0x6f}
    allowed_csrs = set()
    if allowed_fp:
        mnemonics |= fp_mnemonics()
        allowed |= FP_OPCODES | {SYSTEM_OPCODE}
        allowed_csrs |= FP_CSRS
    if allowed_m:
        mnemonics |= m_mnemonics()
    if allowed_a:
        mnemonics |= a_mnemonics()
        allowed.add(AMO_OPCODE)
    if allowed_priv:
        mnemonics |= priv_mnemonics()
        allowed.add(SYSTEM_OPCODE)
        allowed_csrs |= PRIV_CSRS
    compressed = allowed_compressed or {}
    instructions, inline_data = [], []
    parcels = 0
    for address, word, op, operands in re.findall(
            r"^\s*([0-9a-f]+):\s+([0-9a-f]{4,8})\s+(\S+)(.*)$", objdump, re.M):
        index = bisect.bisect_right(addresses, int(address, 16)) - 1
        if index >= 0 and mapping[index][1]:
            inline_data.append((address, word, op))
        else:
            if len(word) == 4:
                parcels += 1
            instructions.append((int(address, 16), word, op, operands))
    # A word that is neither an 8-digit 32-bit encoding nor a 4-digit parcel
    # is malformed objdump output and fails closed, exactly as before.
    unsupported = [(word, op) for _, word, op, _ in instructions if len(word) not in (4, 8)]
    unsupported += [(word, op) for _, word, op, _ in instructions
                    if len(word) == 8 and (int(word, 16) & 0x7f not in allowed or op not in mnemonics)]
    if allowed_fp or allowed_priv:
        # SYSTEM CSR instructions are restricted to the selected profile's CSR
        # set, plus the single pinned MPV-guarded `vsatp` read in ACT4's trap
        # handler when `allowed_priv` is enabled.
        for index, (_, word, op, operands) in enumerate(instructions):
            if len(word) != 8 or int(word, 16) & 0x7f != SYSTEM_OPCODE or op not in CSR_MNEMONICS:
                continue
            if csr_operand(operands) in allowed_csrs:
                continue
            if allowed_priv and is_guarded_handler_vsatp_read(instructions, index):
                continue
            unsupported.append((word, op))
    for _, word, op, _ in instructions:
        if len(word) == 4:
            parcel = int(word, 16)
            if parcel & 3 == 3 or compressed.get(op) != parcel & 3:
                unsupported.append((word, op))
    report = {"instructions": len(instructions), "unsupported": unsupported,
              "compressed_parcels": parcels,
              "mapped_inline_data_words": len(inline_data),
              "mnemonics": sorted({op for _, word, op, _ in instructions})}
    (evidence / "audit.json").write_text(json.dumps(report, indent=2) + "\n")
    if not instructions or unsupported:
        raise ValueError(f"empty or unsupported linked instruction audit: {report}")
    return symbols
