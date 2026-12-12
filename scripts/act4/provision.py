"""Provision and verify pinned ACT4 0c9b3c9, Sail 0.17.1, and RISC-V GCC tools."""
from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess


SCRIPTS_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPTS_DIR.parent.parent


def load_pins(pins_path: Path | None = None) -> dict:
    path = pins_path or (SCRIPTS_DIR / "pins.json")
    return json.loads(path.read_text(encoding="utf-8"))


def resolve_workdir(workdir: str | Path | None = None) -> Path:
    if workdir is not None:
        return Path(workdir).resolve()
    env_dir = os.environ.get("ACT4_WORKDIR")
    if env_dir:
        return Path(env_dir).resolve()
    return (REPO_ROOT / "target" / "act4").resolve()


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def verify_upstream(upstream_dir: Path, pins: dict, *, allow_clone: bool = True) -> None:
    act4 = pins["act4"]
    commit = act4["commit"]
    repo = act4["repository"]

    if not (upstream_dir / ".git").exists():
        if not allow_clone:
            raise FileNotFoundError(f"Missing ACT4 upstream checkout at {upstream_dir}")
        upstream_dir.mkdir(parents=True, exist_ok=True)
        subprocess.run(["git", "init", str(upstream_dir)], check=True)
        subprocess.run(["git", "-C", str(upstream_dir), "remote", "add", "origin", repo], check=True)
        subprocess.run(["git", "-C", str(upstream_dir), "fetch", "--depth", "1", "origin", commit], check=True)
        subprocess.run(["git", "-C", str(upstream_dir), "checkout", "--detach", "FETCH_HEAD"], check=True)

    head = subprocess.check_output(["git", "-C", str(upstream_dir), "rev-parse", "HEAD"], text=True).strip()
    if head != commit:
        raise ValueError(f"ACT4 commit mismatch: expected {commit}, got {head}")
    status_out = subprocess.check_output(
        ["git", "-C", str(upstream_dir), "status", "--porcelain", "--untracked-files=all"],
        text=True,
    )
    if status_out.strip():
        raise ValueError(f"ACT4 upstream checkout is dirty at {upstream_dir}: {status_out.strip()}")

    for rel_path, expected_sha in act4["dependency_files_sha256"].items():
        target = upstream_dir / rel_path
        if not target.is_file():
            raise FileNotFoundError(f"Missing ACT4 pinned dependency file: {target}")
        actual_sha = sha256_file(target)
        if actual_sha != expected_sha:
            raise ValueError(f"ACT4 file SHA-256 mismatch for {rel_path}: expected {expected_sha}, got {actual_sha}")


def ensure_tarball_tool(
    tool_spec: dict,
    dest_dir: Path,
    archive_dir: Path,
    sentinel_rel: str,
    *,
    allow_download: bool = True,
) -> Path:
    url = tool_spec["url"]
    expected_sha = tool_spec["sha256"]
    archive_name = url.rsplit("/", 1)[1]
    archive_dir.mkdir(parents=True, exist_ok=True)
    archive = archive_dir / archive_name

    if not archive.is_file() or sha256_file(archive) != expected_sha:
        if not allow_download:
            raise FileNotFoundError(f"Missing or invalid archive for {archive_name} in {archive_dir}")
        tmp_archive = archive_dir / f".{archive_name}.part"
        if tmp_archive.exists():
            tmp_archive.unlink()
        subprocess.run(
            ["curl", "--fail", "--location", "--retry", "3", "--max-time", "600", url, "-o", str(tmp_archive)],
            check=True,
        )
        actual_sha = sha256_file(tmp_archive)
        if actual_sha != expected_sha:
            tmp_archive.unlink(missing_ok=True)
            raise ValueError(f"SHA-256 mismatch for {archive_name}: expected {expected_sha}, got {actual_sha}")
        tmp_archive.replace(archive)

    sentinel = dest_dir / sentinel_rel
    marker = dest_dir / ".act4-pin-sha256"
    marker_ok = marker.is_file() and marker.read_text(encoding="utf-8").strip() == expected_sha
    if not (sentinel.is_file() and marker_ok):
        if dest_dir.exists():
            shutil.rmtree(dest_dir)
        dest_dir.mkdir(parents=True, exist_ok=True)
        subprocess.run(["tar", "xf", str(archive), "--strip-components=1", "-C", str(dest_dir)], check=True)
        if not sentinel.is_file():
            raise FileNotFoundError(f"Extracted tool missing expected binary: {sentinel}")
        marker.write_text(expected_sha + "\n", encoding="utf-8")

    return dest_dir


def provision_all(
    workdir: str | Path | None = None,
    *,
    pins_path: Path | None = None,
    allow_network: bool = True,
) -> dict[str, Path]:
    pins = load_pins(pins_path)
    root = resolve_workdir(workdir)
    upstream_dir = root / "upstream"
    tools_dir = root / "tools"
    sail_dir = tools_dir / "sail"
    gcc_dir = tools_dir / "gcc"
    cache_dir = root / "cache" / "uv"
    python_dir = tools_dir / "python"
    for d in (tools_dir, cache_dir, python_dir, root / "config", root / "work", root / "evidence"):
        d.mkdir(parents=True, exist_ok=True)

    verify_upstream(upstream_dir, pins, allow_clone=allow_network)
    ensure_tarball_tool(pins["sail"], sail_dir, tools_dir, "bin/sail_riscv_sim", allow_download=allow_network)
    ensure_tarball_tool(pins["gcc"], gcc_dir, tools_dir, "bin/riscv64-unknown-elf-gcc", allow_download=allow_network)

    return {
        "workdir": root,
        "upstream": upstream_dir,
        "sail_bin": sail_dir / "bin",
        "gcc_bin": gcc_dir / "bin",
        "uv_cache": cache_dir,
        "uv_python": python_dir,
    }
