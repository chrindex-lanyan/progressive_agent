#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""生成并核对本项目的第三方依赖许可证清单。

用法（必须在项目根目录执行）：

    python3 scripts/license_inventory.py
    python3 scripts/license_inventory.py --check
    python3 scripts/license_inventory.py --output target/license-inventory --export licenses.tar.gz

默认动作：
  1. 在项目根目录执行 "cargo metadata --format-version 1 --locked --offline"；
  2. 取 resolve 图中的全部 registry 依赖（含普通、dev、build 依赖，排除本项目）；
  3. 只从每个 crate 根目录的明确文件名 allowlist 以及 Cargo metadata 的
     license_file 读取许可证/notice 文本（大小写不敏感，不做通配遍历）；
     无可用文本时，仅从可选的 third_party/license-overrides/index.json 登记的精确
     name/version 补充已审核原文，校验固定路径、无符号链接、UTF-8 与 SHA-256；
     仓库仅预置经人工审核且固定来源的少数 override；其余缺少可用文本的
     依赖会报告并失败；
  4. 在 --output 目录（默认 target/license-inventory）生成 THIRD_PARTY_NOTICES.md、
     third_party/licenses/index.json 与 third_party/licenses/<name>-<version>/<原文件名>；
     不改写仓库根目录的旧清单。--export 可另导出单个 tar.gz（父目录须已存在），
     不覆盖已有归档，也不删除生成目录。

--check 只读取并比较现有清单、Cargo.lock 摘要与文本 SHA-256，不写任何文件。

运行环境原样继承；如项目依赖项目内 Cargo 缓存，请先按项目文档导出
CARGO_HOME。脚本不自行改写 CARGO_HOME，也不访问网络、不读取
credentials/.env、不执行许可证内容、不复制 crate 源代码。
缺少 SPDX 声明或缺少可分发文本的依赖会写入 missing_manual_review，脚本以非零
退出，表示清单尚未完成，不能宣称已覆盖全部第三方许可。
"""

from __future__ import annotations

import argparse
import hashlib
import io
import json
import os
import re
import shlex
import stat
import subprocess
import sys
import tarfile
import tempfile
from dataclasses import dataclass
from pathlib import Path, PurePosixPath
from urllib.parse import urlsplit


PROJECT_ROOT_MARKERS = ("Cargo.toml", "Cargo.lock")
BASE_PARTS = ("third_party", "licenses")
BASE_REL = "third_party/licenses"
INDEX_REL = BASE_REL + "/index.json"
OVERRIDE_REL = "third_party/license-overrides"
OVERRIDE_INDEX_REL = OVERRIDE_REL + "/index.json"
NOTICES_NAME = "THIRD_PARTY_NOTICES.md"

# 仅使用明确文件名，不扩展为通配符；匹配时忽略大小写，以覆盖 License/license 等写法。
LICENSE_FILENAMES = (
    "LICENSE",
    "LICENSE-MIT",
    "LICENSE-APACHE",
    "LICENSE-MIT.md",
    "LICENSE-APACHE.md",
    "LICENSE-ZLIB.md",
    "LICENSE.md",
    "LICENSE.txt",
    "LICENSE-ISC",
    "COPYING",
    "NOTICE",
)
LICENSE_FILENAMES_CASEFOLD = {name.casefold() for name in LICENSE_FILENAMES}

MAX_TEXT_BYTES = 1024 * 1024
CARGO_TIMEOUT_SECONDS = 300
MAX_REPORTED_ITEMS = 80
NO_TEXT_REASON = "未找到可分发许可证文本（allowlist 文件名或 metadata.license_file）"

SAFE_COMPONENT_RE = re.compile(r"^[A-Za-z0-9_][A-Za-z0-9._+-]*$")


class InventoryError(Exception):
    """致命错误：无法继续生成或核对清单。"""


@dataclass(frozen=True)
class PackageRecord:
    name: str
    version: str
    declared_spdx: str | None
    repository: str | None
    manifest_path: str | None
    license_file: str | None
    source: str | None

    @property
    def label(self) -> str:
        return f"{self.name}-{self.version}"


@dataclass
class TextFile:
    original_filename: str
    stored_filename: str
    relative_path: str
    data: bytes
    sha256: str


@dataclass
class PackageResult:
    record: PackageRecord
    directory_name: str
    texts: list[TextFile]
    reasons: list[str]
    override_source: dict[str, object] | None = None

    @property
    def label(self) -> str:
        return self.record.label


def eprint(*args: object) -> None:
    print(*args, file=sys.stderr)


def package_label(name: str, version: str) -> str:
    return f"{name}-{version}"


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    try:
        with path.open("rb") as handle:
            while True:
                chunk = handle.read(1024 * 256)
                if not chunk:
                    break
                digest.update(chunk)
    except OSError as exc:
        raise InventoryError(f"无法读取文件 {path}: {exc}") from exc
    return digest.hexdigest()


def require_unchanged_lock(root: Path, expected_sha: str) -> None:
    """Fail closed on concurrent updates; never rebind an old graph to a new lock."""
    if sha256_file(root / "Cargo.lock") != expected_sha:
        raise InventoryError("Cargo.lock 在采集或校验期间发生变化，请待源码更新完成后重新运行")


def is_within(child: Path, parent: Path) -> bool:
    try:
        child.relative_to(parent)
    except ValueError:
        return False
    return True


def normalize_optional(value: object) -> str | None:
    if isinstance(value, str):
        stripped = value.strip()
        if stripped:
            return stripped
    return None


def require_project_root() -> Path:
    root = Path.cwd().resolve()
    missing = [name for name in PROJECT_ROOT_MARKERS if not (root / name).is_file()]
    if missing:
        raise InventoryError(
            "必须在项目根目录运行（当前目录 "
            + str(root)
            + " 缺少 "
            + "、".join(missing)
            + "）"
        )
    return root


def checked_path(path: Path) -> Path:
    """不创建路径；拒绝 .. 及任一级符号链接，包括悬空链接。"""
    if ".." in path.parts:
        raise InventoryError("输出路径不允许 .. 路径逃逸")
    path = path.absolute()
    if any(part.is_symlink() for part in (path, *path.parents)):
        raise InventoryError("输出路径不允许符号链接")
    return path.resolve(strict=False)


def resolve_project_dir(root: Path, value: str | None) -> Path:
    if value is None:
        return root
    project = checked_path(root / value)
    if not is_within(project, root):
        raise InventoryError("--manifest-dir 必须位于项目根目录内")
    missing = [name for name in PROJECT_ROOT_MARKERS if not (project / name).is_file()]
    if missing:
        raise InventoryError(
            "目标工作区目录 "
            + str(project)
            + " 缺少 "
            + "、".join(missing)
        )
    return project


def resolve_output(root: Path, value: str | None, project: Path | None = None) -> Path:
    target_project = project or root
    default_output = target_project / "target/license-inventory"
    output = checked_path(root / value if value is not None else default_output)
    overrides = root / OVERRIDE_REL
    if (
        is_within(root, output)
        or is_within(target_project, output)
        or is_within(output, overrides)
        or is_within(overrides, output)
    ):
        raise InventoryError("输出目录不能是项目根/祖先目录或与源 override 目录重叠")
    if output.exists() and not output.is_dir():
        raise InventoryError("输出路径已存在且不是目录")
    return output


def resolve_base(root: Path) -> tuple[Path, Path]:
    """返回输出根内固定的 third_party/licenses 目录及其真实路径。"""
    third_party = root / "third_party"
    base = root / "third_party" / "licenses"
    for candidate in (third_party, base):
        if candidate.is_symlink():
            raise InventoryError(f"拒绝使用符号链接作为输出目录: {candidate}")
    try:
        base_real = base.resolve(strict=False)
    except OSError as exc:
        raise InventoryError(f"无法解析输出目录 {base}: {exc}") from exc
    if base_real == root or not is_within(base_real, root):
        raise InventoryError(
            f"许可证目录必须限制在输出根目录内，但 {base} 解析为 {base_real}"
        )
    return base, base_real


def run_cargo_metadata(root: Path) -> dict[str, object]:
    cargo = os.environ.get("CARGO") or "cargo"
    command = [
        cargo,
        "metadata",
        "--format-version",
        "1",
        "--locked",
        "--offline",
    ]
    env = os.environ.copy()
    env.setdefault("CARGO_TERM_COLOR", "never")
    printable = " ".join(shlex.quote(part) for part in command)
    try:
        completed = subprocess.run(
            command,
            cwd=str(root),
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            timeout=CARGO_TIMEOUT_SECONDS,
            check=False,
        )
    except FileNotFoundError as exc:
        raise InventoryError(
            f"未找到 cargo 可执行文件（命令 {printable}）：{exc}"
        ) from exc
    except subprocess.TimeoutExpired as exc:
        raise InventoryError(
            f"cargo metadata 超过 {CARGO_TIMEOUT_SECONDS} 秒未完成（命令 {printable}）"
        ) from exc

    if completed.returncode != 0:
        stderr = completed.stderr.decode("utf-8", errors="replace").strip()
        if len(stderr) > 4000:
            stderr = stderr[-4000:]
        detail = "\n" + stderr if stderr else ""
        raise InventoryError(
            f"cargo metadata 失败（退出码 {completed.returncode}，命令 {printable}）"
            + detail
        )

    try:
        metadata = json.loads(completed.stdout.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise InventoryError(f"cargo metadata 输出不是有效 UTF-8 JSON：{exc}") from exc
    if not isinstance(metadata, dict):
        raise InventoryError("cargo metadata 输出的顶层不是 JSON 对象")
    return metadata


def collect_records(
    metadata: dict[str, object],
) -> tuple[list[PackageRecord], list[str]]:
    raw_packages = metadata.get("packages")
    raw_resolve = metadata.get("resolve")
    raw_workspace = metadata.get("workspace_members")
    if not isinstance(raw_packages, list):
        raise InventoryError("cargo metadata 缺少 packages 数组")
    if not isinstance(raw_resolve, dict):
        raise InventoryError("cargo metadata 缺少 resolve 对象")
    if not isinstance(raw_workspace, list):
        raw_workspace = []

    workspace_ids: set[str] = {
        member for member in raw_workspace if isinstance(member, str)
    }
    packages_by_id: dict[str, dict[str, object]] = {}
    for raw_package in raw_packages:
        if not isinstance(raw_package, dict):
            raise InventoryError("cargo metadata 的 packages 中存在非对象条目")
        package_id = raw_package.get("id")
        if not isinstance(package_id, str) or not package_id:
            raise InventoryError("cargo metadata 的 package 缺少 id")
        packages_by_id[package_id] = raw_package

    raw_nodes = raw_resolve.get("nodes")
    if not isinstance(raw_nodes, list):
        raise InventoryError("cargo metadata 的 resolve 缺少 nodes 数组")

    records: list[PackageRecord] = []
    skipped_non_registry: list[str] = []
    seen_output_keys: set[tuple[str, str]] = set()

    for raw_node in raw_nodes:
        if not isinstance(raw_node, dict):
            raise InventoryError("cargo metadata 的 resolve.nodes 中存在非对象条目")
        package_id = raw_node.get("id")
        if not isinstance(package_id, str) or not package_id:
            raise InventoryError("cargo metadata 的 resolve 节点缺少 id")
        raw_package = packages_by_id.get(package_id)
        if raw_package is None:
            raise InventoryError(
                "cargo metadata 的 resolve 节点没有对应 package: " + package_id
            )
        if package_id in workspace_ids:
            # 本项目自身不计入第三方依赖。
            continue

        name = raw_package.get("name")
        version = raw_package.get("version")
        if not isinstance(name, str) or not name:
            raise InventoryError(f"package {package_id} 缺少有效 name")
        if not isinstance(version, str) or not version:
            raise InventoryError(f"package {package_id} 缺少有效 version")
        label = package_label(name, version)

        source = normalize_optional(raw_package.get("source"))
        if source is None or not (
            source.startswith("registry+") or source.startswith("sparse+")
        ):
            skipped_non_registry.append(f"{label}（{source or '本地路径'}）")
            continue

        key = (name, version)
        if key in seen_output_keys:
            raise InventoryError(
                f"cargo metadata 中存在重复的 registry 包标识，无法决定输出目录: {label}"
            )
        seen_output_keys.add(key)

        records.append(
            PackageRecord(
                name=name,
                version=version,
                declared_spdx=normalize_optional(raw_package.get("license")),
                repository=normalize_optional(raw_package.get("repository")),
                manifest_path=normalize_optional(raw_package.get("manifest_path")),
                license_file=normalize_optional(raw_package.get("license_file")),
                source=source,
            )
        )

    records.sort(key=lambda record: (record.name, record.version))
    return records, skipped_non_registry


def safe_output_component(value: str) -> bool:
    if not value or value in (".", ".."):
        return False
    if len(value) > 200:
        return False
    if any(ord(char) < 32 for char in value):
        return False
    if "/" in value or "\\" in value or "\x00" in value:
        return False
    return SAFE_COMPONENT_RE.fullmatch(value) is not None


def safe_filename(value: str) -> bool:
    if not value or value in (".", ".."):
        return False
    if len(value) > 200:
        return False
    if any(ord(char) < 32 for char in value):
        return False
    if any(char in value for char in ("/", "\\", "\x00", "<", ">", "|")):
        return False
    return True


def read_license_text(path: Path, crate_dir: Path) -> tuple[bytes | None, str | None]:
    """读取并校验一个许可证文本；错误只返回简短原因，不返回文件内容。"""
    try:
        real = path.resolve(strict=True)
    except (OSError, RuntimeError) as exc:
        return None, f"无法解析许可证文件 {path.name}: {exc}"
    if real == crate_dir or not is_within(real, crate_dir):
        return None, f"许可证文件 {path.name} 解析到 crate 目录之外"
    try:
        info = real.stat()
    except OSError as exc:
        return None, f"无法读取许可证文件 {path.name}: {exc}"
    if not stat.S_ISREG(info.st_mode):
        return None, f"许可证文件 {path.name} 不是普通文件"
    if info.st_size > MAX_TEXT_BYTES:
        return None, f"许可证文件 {path.name} 超过 1 MiB 上限"
    try:
        with real.open("rb") as handle:
            data = handle.read(MAX_TEXT_BYTES + 1)
    except OSError as exc:
        return None, f"无法读取许可证文件 {path.name}: {exc}"
    if len(data) > MAX_TEXT_BYTES:
        return None, f"许可证文件 {path.name} 超过 1 MiB 上限"
    try:
        data.decode("utf-8")
    except UnicodeDecodeError:
        return None, f"许可证文件 {path.name} 不是有效 UTF-8"
    if b"\x00" in data:
        return None, f"许可证文件 {path.name} 含 NUL 字节，疑似非文本"
    if not data.strip():
        return None, f"许可证文件 {path.name} 为空或仅含空白"
    return data, None


def choose_stored_filename(
    original: str, digest: str, used: dict[str, str]
) -> str | None:
    """决定包内输出文件名；完全相同内容可去重，重名不同内容加摘要后缀。"""
    if original not in used:
        return original
    if used[original] == digest:
        return None
    stem, extension = os.path.splitext(original)
    for length in (8, 16, 32, 64):
        candidate = f"{stem}.{digest[:length]}{extension}"
        if candidate not in used:
            return candidate
        if used[candidate] == digest:
            return None
    return None


def collect_package_texts(record: PackageRecord) -> PackageResult:
    label = record.label
    directory_name = f"{record.name}-{record.version}"
    reasons: list[str] = []
    texts: list[TextFile] = []

    if not safe_output_component(record.name) or not safe_output_component(
        record.version
    ):
        reasons.append("包名或版本包含不安全的路径字符，未写入许可证文本")
        return PackageResult(record, directory_name, texts, dedupe(reasons))
    if len(directory_name) > 240:
        reasons.append("name-version 目录名过长，未写入许可证文本")
        return PackageResult(record, directory_name, texts, dedupe(reasons))

    manifest_value = record.manifest_path
    if manifest_value is None:
        reasons.append("metadata 缺少 manifest_path，无法定位 crate 目录")
        return PackageResult(record, directory_name, texts, dedupe(reasons))

    manifest = Path(manifest_value)
    if not manifest.is_absolute():
        manifest = Path.cwd() / manifest
    try:
        manifest_real = manifest.resolve(strict=True)
    except (OSError, RuntimeError) as exc:
        reasons.append(f"无法解析 manifest_path: {exc}")
        return PackageResult(record, directory_name, texts, dedupe(reasons))
    if not manifest_real.is_file():
        reasons.append("manifest_path 不是普通文件")
        return PackageResult(record, directory_name, texts, dedupe(reasons))
    crate_dir = manifest_real.parent

    sources: list[tuple[str, Path]] = []
    seen_real: set[str] = set()

    def add_source(original_filename: str, path: Path, origin: str) -> None:
        try:
            real = path.resolve(strict=True)
        except (OSError, RuntimeError) as exc:
            reasons.append(f"{origin} {original_filename} 无法解析: {exc}")
            return
        if real == crate_dir or not is_within(real, crate_dir):
            reasons.append(f"{origin} {original_filename} 解析到 crate 目录之外")
            return
        key = str(real)
        if key in seen_real:
            return
        seen_real.add(key)
        sources.append((original_filename, real))

    # 1) crate 根目录中的明确 allowlist 文件名，不遍历整个项目。
    candidates: list[tuple[str, Path]] = []
    try:
        with os.scandir(crate_dir) as entries:
            for entry in entries:
                try:
                    is_file = entry.is_file()
                except OSError:
                    is_file = False
                if not is_file:
                    continue
                name = entry.name
                if name.casefold() not in LICENSE_FILENAMES_CASEFOLD:
                    continue
                candidates.append((name, Path(entry.path)))
    except OSError as exc:
        reasons.append(f"无法扫描 crate 根目录: {exc}")

    for name, path in sorted(candidates, key=lambda item: (item[0].casefold(), item[0])):
        add_source(name, path, "allowlist 文件")

    # 2) Cargo metadata 明确声明的 license_file，限制在 crate 目录内。
    if record.license_file is not None:
        declared = Path(record.license_file)
        if not declared.is_absolute():
            declared = crate_dir / declared
        try:
            declared_real = declared.resolve(strict=False)
        except (OSError, RuntimeError) as exc:
            reasons.append(f"无法解析 metadata.license_file: {exc}")
        else:
            if declared_real == crate_dir or not is_within(declared_real, crate_dir):
                reasons.append("metadata.license_file 指向 crate 目录之外，已拒绝读取")
            elif not declared_real.is_file():
                reasons.append("metadata.license_file 指向的文件不存在")
            else:
                add_source(
                    declared_real.name,
                    declared_real,
                    "metadata.license_file",
                )

    used_names: dict[str, str] = {}
    for original_filename, real_path in sorted(
        sources, key=lambda item: (item[0].casefold(), item[0], str(item[1]))
    ):
        if not safe_filename(original_filename):
            reasons.append(
                f"许可证文件名 {original_filename!r} 不适合作为输出文件名，已跳过"
            )
            continue
        data, problem = read_license_text(real_path, crate_dir)
        if problem is not None:
            reasons.append(problem)
            continue
        assert data is not None
        digest = sha256_bytes(data)
        stored = choose_stored_filename(original_filename, digest, used_names)
        if stored is None:
            # 同名且内容相同，说明同一文本已收集。
            continue
        used_names[stored] = digest
        relative_path = f"{BASE_REL}/{directory_name}/{stored}"
        texts.append(
            TextFile(
                original_filename=original_filename,
                stored_filename=stored,
                relative_path=relative_path,
                data=data,
                sha256=digest,
            )
        )

    if record.declared_spdx is None:
        reasons.append("metadata.license 缺少 SPDX 声明")
    if not texts:
        reasons.append(NO_TEXT_REASON)

    return PackageResult(record, directory_name, texts, dedupe(reasons))


def dedupe(values: list[str]) -> list[str]:
    return list(dict.fromkeys(values))


def read_override_file(root: Path, relative_path: str) -> bytes:
    """仅供已校验的固定 override 路径使用；逐级拒绝符号链接。"""
    path = root
    for part in PurePosixPath(relative_path).parts:
        path = path / part
        if path.is_symlink():
            raise InventoryError(f"override 路径不允许符号链接: {relative_path}")
    data, problem = read_license_text(path, root / OVERRIDE_REL)
    if problem is not None:
        raise InventoryError(f"override {relative_path}: {problem}")
    assert data is not None
    return data


# Exact standard text, not a domain allowlist or package-name exception.
STANDARD_LICENSE_TEXTS = {
    (
        "MPL-2.0",
        "LICENSE-MPL-2.0",
        "https://www.mozilla.org/media/MPL/2.0/index.txt",
        "3f3d9e0024b1921b067d6f7f88deb4a60cbe7a78e76c64e3f1d7fc3b779b9d04",
    ),
}


def standard_license_text(
    spdx: str, filename: str, item: dict[str, object],
) -> bool:
    key = (spdx, filename, item.get("url"), item.get("sha256"))
    return all(isinstance(value, str) for value in key) and key in STANDARD_LICENSE_TEXTS


def valid_override_url(value: object) -> bool:
    # 当前审核材料仅接受官方 GitHub 仓库的固定提交 URL；只校验，不请求网络。
    if not isinstance(value, str) or not re.fullmatch(r"https://[A-Za-z0-9_./-]+", value):
        return False
    url = urlsplit(value)
    parts = url.path.strip("/").split("/")
    if url.netloc == "raw.githubusercontent.com":
        commit_index = 2
    elif url.netloc == "github.com" and len(parts) > 2 and parts[2] in ("blob", "commit"):
        commit_index = 3
    else:
        return False
    return (
        len(parts) > commit_index
        and all(part not in ("", ".", "..") for part in parts)
        and re.fullmatch(r"[0-9a-f]{40}", parts[commit_index]) is not None
    )


def load_overrides(
    root: Path,
) -> dict[tuple[str, str], tuple[dict[str, object], list[TextFile]]]:
    """校验全部人工补充材料；返回精确 (name, version) 映射，不推断许可或版权。"""
    base = root / OVERRIDE_REL
    for path in (root / "third_party", base):
        if path.is_symlink():
            raise InventoryError(f"override 目录不允许符号链接: {path}")
    if not base.exists():
        return {}
    index_data = read_override_file(root, OVERRIDE_INDEX_REL)
    try:
        document = json.loads(index_data)
    except (ValueError, UnicodeDecodeError) as exc:
        raise InventoryError(f"override 索引不是有效 UTF-8 JSON: {exc}") from exc
    if not isinstance(document, dict) or document.get("schema_version") != 1:
        raise InventoryError("override 索引 schema_version 必须为 1")
    packages = document.get("packages")
    if not isinstance(packages, list) or len(packages) > 100:
        raise InventoryError("override packages 必须为不超过 100 项的数组")
    overrides = {}
    for entry in packages:
        if not isinstance(entry, dict):
            raise InventoryError("override 包记录必须是对象")
        name, version = entry.get("name"), entry.get("version")
        if not all(isinstance(v, str) and safe_output_component(v) for v in (name, version)):
            raise InventoryError("override 包名或版本不是安全路径组件")
        label = package_label(name, version)
        key = (name, version)
        if len(label) > 240 or key in overrides:
            raise InventoryError(f"override 包目录过长或标识重复: {label}")
        if not all(normalize_optional(entry.get(field)) for field in ("declared_spdx", "reason")):
            raise InventoryError(f"{label}: override 缺少 SPDX 或适用原因")
        evidence = entry.get("evidence_urls")
        if not isinstance(evidence, list) or not evidence or not all(map(valid_override_url, evidence)):
            raise InventoryError(f"{label}: override 缺少有效的固定提交证据 URL")
        raw_texts = entry.get("texts")
        if not isinstance(raw_texts, list) or not 1 <= len(raw_texts) <= 16:
            raise InventoryError(f"{label}: override texts 必须含 1 至 16 项")
        texts = []
        seen = set()
        for item in raw_texts:
            if not isinstance(item, dict):
                raise InventoryError(f"{label}: override 文本记录必须是对象")
            relative = item.get("relative_path")
            filename = relative.rsplit("/", 1)[-1] if isinstance(relative, str) else ""
            if (
                not safe_output_component(filename)
                or (
                    filename.casefold() not in LICENSE_FILENAMES_CASEFOLD | {"authors"}
                    and not standard_license_text(entry["declared_spdx"], filename, item)
                )
                or relative != f"{OVERRIDE_REL}/{label}/{filename}"
                or filename.casefold() in seen
            ):
                raise InventoryError(f"{label}: override 文本必须位于固定包目录且不可重名")
            if not valid_override_url(item.get("url")) and not standard_license_text(
                entry["declared_spdx"], filename, item
            ):
                raise InventoryError(f"{label}: override 文本来源必须是固定提交 URL")
            digest = item.get("sha256")
            if not isinstance(digest, str) or not re.fullmatch(r"[0-9a-f]{64}", digest):
                raise InventoryError(f"{label}: override SHA-256 格式无效")
            data = read_override_file(root, relative)
            if sha256_bytes(data) != digest:
                raise InventoryError(f"{label}: override 文本摘要不匹配: {filename}")
            seen.add(filename.casefold())
            texts.append(TextFile(filename, filename, f"{BASE_REL}/{label}/{filename}", data, digest))
        source = dict(entry)
        source["index_relative_path"] = OVERRIDE_INDEX_REL
        source["index_sha256"] = sha256_bytes(index_data)
        overrides[key] = (source, texts)
    return overrides


def collect_all(
    metadata: dict[str, object],
) -> tuple[list[PackageResult], list[str]]:
    records, skipped = collect_records(metadata)
    overrides = load_overrides(Path.cwd().resolve())
    results = [collect_package_texts(record) for record in records]
    for result in results:
        override = overrides.get((result.record.name, result.record.version))
        if override is None:
            continue
        source, texts = override
        repository = (result.record.repository or "").rstrip("/").removesuffix(".git")
        prefixes = (repository + "/", repository.replace(
            "https://github.com/", "https://raw.githubusercontent.com/", 1
        ) + "/")
        if not repository.startswith("https://github.com/") or not (
            all(url.startswith(prefixes) for url in source["evidence_urls"])
            and all(item["url"].startswith(prefixes) or standard_license_text(
                source["declared_spdx"], item["relative_path"].rsplit("/", 1)[-1], item
            ) for item in source["texts"])
        ):
            raise InventoryError(f"{result.label}: override 来源不属于 metadata 声明的仓库")
        if source["declared_spdx"] != result.record.declared_spdx:
            raise InventoryError(f"{result.label}: override SPDX 与 metadata 不一致")
        # 不替换或混入 crate 已有文本，也不掩盖 manifest/license_file 等错误。
        if not result.texts:
            result.texts = texts
            result.override_source = source
            result.reasons = [reason for reason in result.reasons if reason != NO_TEXT_REASON]
    return results, skipped


def index_package_entry(result: PackageResult) -> dict[str, object]:
    return {
        "name": result.record.name,
        "version": result.record.version,
        "declared_spdx": result.record.declared_spdx,
        "repository": result.record.repository,
        **({"override_source": result.override_source} if result.override_source else {}),
        "texts": [
            {
                "original_filename": text.original_filename,
                "relative_path": text.relative_path,
                "sha256": text.sha256,
            }
            for text in result.texts
        ],
    }


def missing_entry(result: PackageResult) -> dict[str, object]:
    return {
        "name": result.record.name,
        "version": result.record.version,
        "declared_spdx": result.record.declared_spdx,
        "repository": result.record.repository,
        "reasons": result.reasons,
    }


def build_index(results: list[PackageResult], lock_sha: str) -> dict[str, object]:
    return {
        "schema_version": 2,
        "generated_by": "scripts/license_inventory.py",
        "scope": (
            "cargo metadata resolve 图中的全部 registry 依赖，包含普通、dev 与 build "
            "依赖；这是保守的完整清单，不代表每一项都打包进最终二进制。"
        ),
        "cargo_lock_sha256": lock_sha,
        "packages": [index_package_entry(result) for result in results],
        "missing_manual_review": [
            missing_entry(result) for result in results if result.reasons
        ],
    }


def md_escape(value: object) -> str:
    text = "" if value is None else str(value)
    text = text.replace("\r", " ").replace("\n", " ")
    return text.replace("|", "\\|")


def md_link(destination: str, label: str) -> str:
    safe_label = (
        label.replace("|", "\\|")
        .replace("[", "\\[")
        .replace("]", "\\]")
    )
    safe_destination = destination.replace("|", "\\|")
    return f"[{safe_label}](<{safe_destination}>)"


def render_notices(index: dict[str, object]) -> str:
    packages = index.get("packages")
    missing = index.get("missing_manual_review")
    if not isinstance(packages, list):
        packages = []
    if not isinstance(missing, list):
        missing = []
    lock_sha = index.get("cargo_lock_sha256")
    if not isinstance(lock_sha, str):
        lock_sha = ""

    lines: list[str] = []
    lines.append("# 第三方声明")
    lines.append("")
    lines.append(
        "> 本文件由 scripts/license_inventory.py 根据 Cargo.lock 与 "
        "cargo metadata --format-version 1 --locked --offline 生成。"
        "这是可再生成/导出的材料目录，无需将数百份文本提交到源仓库；"
        "在源仓库运行 `python3 scripts/license_inventory.py --output DIR` 生成，"
        "追加 `--export FILE.tar.gz` 导出，或以 `--check --output DIR` 只读核对。"
    )
    lines.append("")
    if missing:
        lines.append(
            f"> **状态：未完成。** 有 {len(missing)} 项依赖需要人工复核，"
            "详见下方“待人工复核”。"
        )
        lines.append("")
    lines.append("## 本项目许可")
    lines.append("")
    lines.append(
        "本项目（Progressive Agent）以 MIT 许可证发布，完整文本见源仓库的 LICENSE 文件。"
    )
    lines.append("")
    lines.append("## 依赖")
    lines.append("")
    lines.append(
        "第三方依赖各自保留其原有许可证与版权，本项目不对其重新许可，"
        "也不把任何依赖的许可证改为 MIT。以下 SPDX 表覆盖 cargo metadata "
        "resolve 图中的全部 registry 依赖（包括普通、开发与构建依赖）；"
        "这是保守的完整清单，不代表每一项都最终打包进二进制。"
    )
    lines.append("")
    lines.append(
        "许可证原文优先来自各 crate 内的实际文件；仅当没有可用文本时，才会使用"
        "可选的 third_party/license-overrides/index.json 中按精确包名和版本人工核实"
        "的补充原文；仓库只预置经人工审核且固定来源的少数条目。"
        "补充来源 URL、适用原因与 SHA-256 记录于生成索引的 override_source，"
        "生成与 --check 均离线核验这些材料。文本复制到 "
        "third_party/licenses 下的 name-version 目录，版权文字保持原样；"
        "本文件不根据 authors 字段推断或改写版权。"
    )
    lines.append("")
    lines.append(f"清单对应的 Cargo.lock SHA-256：{lock_sha}。")
    lines.append("")
    lines.append("| 依赖 | 版本 | 声明 SPDX | 许可证原文 | 仓库 |")
    lines.append("| --- | --- | --- | --- | --- |")
    for raw_package in packages:
        if not isinstance(raw_package, dict):
            continue
        name = raw_package.get("name")
        version = raw_package.get("version")
        spdx = raw_package.get("declared_spdx")
        repository = raw_package.get("repository")
        texts = raw_package.get("texts")
        if not isinstance(texts, list):
            texts = []
        links: list[str] = []
        for raw_text in texts:
            if not isinstance(raw_text, dict):
                continue
            relative_path = raw_text.get("relative_path")
            original_filename = raw_text.get("original_filename")
            if isinstance(relative_path, str):
                link_label = (
                    original_filename
                    if isinstance(original_filename, str)
                    else relative_path
                )
                links.append(md_link(relative_path, link_label))
        spdx_cell = md_escape(spdx) if isinstance(spdx, str) and spdx else "缺少 SPDX"
        if links:
            text_cell = "<br>".join(links)
        else:
            text_cell = "待人工补充"
        if isinstance(repository, str) and repository:
            if re.match(r"^https?://", repository):
                repository_cell = md_link(repository, "链接")
            else:
                repository_cell = md_escape(repository)
        else:
            repository_cell = "—"
        lines.append(
            "| "
            + " | ".join(
                (
                    md_escape(name),
                    md_escape(version),
                    spdx_cell,
                    text_cell,
                    repository_cell,
                )
            )
            + " |"
        )
    lines.append("")
    lines.append("## 待人工复核")
    lines.append("")
    if missing:
        lines.append(
            "以下依赖缺少 SPDX 声明或缺少可分发许可证文本，或存在无法自动处理的"
            " license_file 问题。脚本已以非零状态退出，清单尚未完成；请人工核对后"
            "重新运行生成。"
        )
        lines.append("")
        lines.append("| 依赖 | 版本 | 声明 SPDX | 原因 |")
        lines.append("| --- | --- | --- | --- |")
        for raw_missing in missing:
            if not isinstance(raw_missing, dict):
                continue
            reasons = raw_missing.get("reasons")
            if isinstance(reasons, list):
                reason_text = "；".join(
                    md_escape(reason) for reason in reasons if isinstance(reason, str)
                )
            else:
                reason_text = "未提供原因"
            spdx = raw_missing.get("declared_spdx")
            lines.append(
                "| "
                + " | ".join(
                    (
                        md_escape(raw_missing.get("name")),
                        md_escape(raw_missing.get("version")),
                        md_escape(spdx) if isinstance(spdx, str) and spdx else "缺少 SPDX",
                        reason_text,
                    )
                )
                + " |"
            )
    else:
        lines.append("本次扫描未发现需要人工补充的 SPDX 声明或许可证文本。")
    lines.append("")
    lines.append(
        """## 参考工程

以下两个工程仅作为协议行为与设计思路的参考资料，本项目不复制其源代码，也不引入其商标、图标、名称等品牌资产。它们的版权归各自作者所有，不因本项目引用而变更。

| 参考工程 | 许可证 | 版权署名 | 说明 |
| --- | --- | --- | --- |
| deepseek-harness | MIT | Copyright (c) 2026 DeepSeek | 仅作外部协议与设计参考（不随本仓库或本清单导出） |
| hermes-agent | MIT | Copyright (c) 2025 Nous Research | 仅作外部协议与设计参考（不随本仓库或本清单导出） |

上述版权声明属于各自工程，不得以本项目的版权声明替代。
"""
    )
    lines.append("")
    lines.append("## 发行时另需覆盖的系统组件")
    lines.append("")
    lines.append(
        "Cargo 依赖清单不等于完整的二进制发行许可清单，不能用本文件的 SPDX 表替代"
        "对系统库的核对："
    )
    lines.append("")
    lines.append(
        "- rusqlite 的 bundled feature 会编译 SQLite C 源代码；SQLite 属于 "
        "public domain，但仍应在发行材料中单独列出其版本、来源与适用声明。"
    )
    lines.append(
        "- Rust 标准库、musl 运行库以及目标平台的 libc 等由工具链/运行环境提供的"
        "组件，应按实际发行所用工具链和平台单独记录许可证来源。"
    )
    lines.append(
        "- 本脚本只根据本地 Cargo 元数据、crate 内文件及已审核的本地补充材料生成清单，"
        "不自动下载、不联网，"
        "也不声称已覆盖上述系统库。"
    )
    lines.append("")
    return "\n".join(lines)


def ensure_directory_within(
    base: Path, base_real: Path, parts: tuple[str, ...]
) -> Path:
    current = base
    for part in parts:
        current = current / part
        if current.is_symlink():
            raise InventoryError(f"拒绝写入符号链接目录: {current}")
    try:
        current.mkdir(parents=True, exist_ok=True)
        real = current.resolve(strict=True)
    except OSError as exc:
        raise InventoryError(f"无法创建输出目录 {current}: {exc}") from exc
    if real == base_real or not is_within(real, base_real):
        raise InventoryError(f"输出目录解析到固定目录之外: {current} -> {real}")
    if not current.is_dir():
        raise InventoryError(f"输出路径不是目录: {current}")
    return current


def write_file_if_changed(
    path: Path,
    data: bytes,
    allowed_root: Path,
    description: str,
) -> bool:
    """在限定目录内写文件；内容相同则不写入，绝不删除其他文件。"""
    if path.is_symlink():
        raise InventoryError(f"{description} 是符号链接，拒绝写入: {path}")
    if path.exists():
        if not path.is_file():
            raise InventoryError(f"{description} 已存在但不是普通文件: {path}")
        try:
            resolved = path.resolve(strict=True)
        except (OSError, RuntimeError) as exc:
            raise InventoryError(f"无法解析 {description}: {exc}") from exc
        if not is_within(resolved, allowed_root):
            raise InventoryError(f"{description} 解析到允许目录之外: {path}")
        try:
            current = path.read_bytes()
        except OSError as exc:
            raise InventoryError(f"无法读取现有 {description}: {exc}") from exc
        if current == data:
            return False
    else:
        try:
            parent_real = path.parent.resolve(strict=True)
        except (OSError, RuntimeError) as exc:
            raise InventoryError(f"无法解析 {description} 的父目录: {exc}") from exc
        if not is_within(parent_real, allowed_root):
            raise InventoryError(f"{description} 的父目录不在允许范围内: {path}")
    try:
        path.write_bytes(data)
    except OSError as exc:
        raise InventoryError(f"无法写入 {description}: {exc}") from exc
    return True


def list_files_under(base: Path, root: Path) -> set[str]:
    if not base.is_dir():
        return set()
    found: set[str] = set()
    try:
        for dirpath, _dirnames, filenames in os.walk(base, followlinks=False):
            for filename in filenames:
                full = Path(dirpath) / filename
                try:
                    relative = full.relative_to(root)
                except ValueError:
                    continue
                found.add(relative.as_posix())
    except OSError as exc:
        raise InventoryError(f"无法枚举输出目录 {base}: {exc}") from exc
    return found


def expected_output_files(results: list[PackageResult]) -> set[str]:
    files: set[str] = {INDEX_REL}
    for result in results:
        for text in result.texts:
            files.add(text.relative_path)
    return files


def report_extras(extras: set[str]) -> None:
    if not extras:
        return
    ordered = sorted(extras)
    print(
        f"注意: third_party/licenses 下存在 {len(ordered)} 个未在当前清单登记的文件；"
        "脚本不会删除它们，请人工确认是否为旧版本残留。"
    )
    for path in ordered[:MAX_REPORTED_ITEMS]:
        print("  " + path)
    if len(ordered) > MAX_REPORTED_ITEMS:
        print(f"  ... 还有 {len(ordered) - MAX_REPORTED_ITEMS} 个")


def generate(root: Path, output: Path, base: Path, base_real: Path,
             archive: Path | None = None, *, project: Path | None = None) -> int:
    target_project = project or root
    lock_sha = sha256_file(target_project / "Cargo.lock")
    metadata = run_cargo_metadata(target_project)
    results, skipped = collect_all(metadata)
    require_unchanged_lock(target_project, lock_sha)
    index = build_index(results, lock_sha)

    if skipped:
        print(f"注意: 跳过 {len(skipped)} 个非 registry 依赖（不在本清单范围内）:")
        for label in skipped[:MAX_REPORTED_ITEMS]:
            print("  " + label)
        if len(skipped) > MAX_REPORTED_ITEMS:
            print(f"  ... 还有 {len(skipped) - MAX_REPORTED_ITEMS} 个")

    ensure_directory_within(output, output, BASE_PARTS)

    for result in results:
        if not result.texts:
            continue
        try:
            package_dir = ensure_directory_within(
                base, base_real, (result.directory_name,)
            )
        except InventoryError as exc:
            raise InventoryError(f"{result.label}: {exc}") from exc
        for text in result.texts:
            destination = package_dir / text.stored_filename
            try:
                write_file_if_changed(
                    destination,
                    text.data,
                    base_real,
                    f"{result.label} 的许可证文本 {text.stored_filename}",
                )
            except InventoryError as exc:
                raise InventoryError(f"{result.label}: {exc}") from exc

    index_bytes = (
        json.dumps(index, ensure_ascii=False, indent=2, sort_keys=False) + "\n"
    ).encode("utf-8")
    require_unchanged_lock(target_project, lock_sha)
    write_file_if_changed(
        base / "index.json", index_bytes, base_real, "third_party/licenses/index.json"
    )

    notices_path = output / NOTICES_NAME
    notices_bytes = render_notices(index).encode("utf-8")
    write_file_if_changed(notices_path, notices_bytes, output, NOTICES_NAME)

    extras = list_files_under(base, output) - expected_output_files(results)
    report_extras(extras)

    text_count = sum(len(result.texts) for result in results)
    missing_items = index.get("missing_manual_review")
    if not isinstance(missing_items, list):
        missing_items = []
    missing_count = len(missing_items)
    print(
        f"已处理 {len(results)} 个 registry 依赖，"
        f"{text_count} 个许可证文本，{missing_count} 个待人工复核。"
    )
    print(f"输出目录: {output}")
    print(f"清单: {output / INDEX_REL}")
    print(f"声明: {output / NOTICES_NAME}")
    print(
        "范围: resolve 图中的全部 registry 依赖（含 dev/build），"
        "这是保守完整清单，不代表每项都打包进二进制。"
    )
    print(
        "提示: 发行时还须单独覆盖 bundled SQLite（public domain）以及 Rust 标准库/"
        "musl 运行库等系统组件的许可来源；Cargo 依赖清单不包含这些系统库。"
    )

    require_unchanged_lock(target_project, lock_sha)
    if missing_count:
        eprint("")
        eprint(
            f"未完成: {missing_count} 个依赖需要人工复核，"
            "不能宣称清单已覆盖全部第三方许可："
        )
        for item in missing_items[:MAX_REPORTED_ITEMS]:
            assert isinstance(item, dict)
            reasons = item.get("reasons")
            reason_text = "；".join(reasons) if isinstance(reasons, list) else "未提供原因"
            eprint(
                f"  {package_label(str(item.get('name')), str(item.get('version')))}: "
                f"{reason_text}"
            )
        if len(missing_items) > MAX_REPORTED_ITEMS:
            eprint(f"  ... 还有 {len(missing_items) - MAX_REPORTED_ITEMS} 个")
        return 1
    if archive is not None:
        export_archive(output, index, archive)
    return 0


def load_index(path: Path) -> dict[str, object]:
    try:
        data = path.read_bytes()
    except OSError as exc:
        raise InventoryError(f"无法读取现有清单 {path}: {exc}") from exc
    try:
        decoded = data.decode("utf-8")
    except UnicodeDecodeError as exc:
        raise InventoryError(f"现有清单不是有效 UTF-8: {path}: {exc}") from exc
    try:
        index = json.loads(decoded)
    except json.JSONDecodeError as exc:
        raise InventoryError(f"现有清单不是有效 JSON: {path}: {exc}") from exc
    if not isinstance(index, dict):
        raise InventoryError(f"现有清单顶层不是对象: {path}")
    return index


def compare_index(
    expected: dict[str, object], actual: dict[str, object]
) -> list[str]:
    problems: list[str] = []
    for field in ("schema_version", "generated_by", "scope", "cargo_lock_sha256"):
        if actual.get(field) != expected.get(field):
            problems.append(f"清单字段 {field} 与当前生成结果不一致")

    def package_map(
        document: dict[str, object], field: str
    ) -> dict[tuple[str, str], dict[str, object]]:
        raw = document.get(field)
        if not isinstance(raw, list):
            problems.append(f"清单字段 {field} 不是数组")
            return {}
        mapping: dict[tuple[str, str], dict[str, object]] = {}
        for item in raw:
            if not isinstance(item, dict):
                problems.append(f"清单字段 {field} 中存在非对象条目")
                continue
            name = item.get("name")
            version = item.get("version")
            if not isinstance(name, str) or not isinstance(version, str):
                problems.append(f"清单字段 {field} 中存在缺少 name/version 的条目")
                continue
            key = (name, version)
            if key in mapping:
                problems.append(
                    f"清单字段 {field} 中存在重复条目: {package_label(name, version)}"
                )
                continue
            mapping[key] = item
        return mapping

    expected_packages = package_map(expected, "packages")
    actual_packages = package_map(actual, "packages")
    for key in sorted(set(expected_packages) - set(actual_packages)):
        problems.append(
            f"{package_label(*key)}: 清单缺少该依赖，当前 Cargo 解析图已变化"
        )
    for key in sorted(set(actual_packages) - set(expected_packages)):
        problems.append(
            f"{package_label(*key)}: 清单存在多余的依赖，当前 Cargo 解析图已变化"
        )
    for key in sorted(set(expected_packages) & set(actual_packages)):
        if expected_packages[key] != actual_packages[key]:
            problems.append(
                f"{package_label(*key)}: 清单中的 SPDX、仓库、补充来源或文本摘要与当前结果不一致"
            )

    expected_missing = package_map(expected, "missing_manual_review")
    actual_missing = package_map(actual, "missing_manual_review")
    for key in sorted(set(expected_missing) - set(actual_missing)):
        problems.append(
            f"{package_label(*key)}: 待人工复核记录缺失，当前结果仍需要人工复核"
        )
    for key in sorted(set(actual_missing) - set(expected_missing)):
        problems.append(f"{package_label(*key)}: 清单存在过期的待人工复核记录")
    for key in sorted(set(expected_missing) & set(actual_missing)):
        if expected_missing[key] != actual_missing[key]:
            problems.append(
                f"{package_label(*key)}: 待人工复核原因与当前结果不一致"
            )
    return problems


def verify_text_files(
    root: Path, base: Path, base_real: Path, index: dict[str, object]
) -> list[str]:
    problems: list[str] = []
    raw_packages = index.get("packages")
    if not isinstance(raw_packages, list):
        return ["清单 packages 不是数组，无法校验文本"]
    for raw_package in raw_packages:
        if not isinstance(raw_package, dict):
            continue
        name = raw_package.get("name")
        version = raw_package.get("version")
        label = package_label(str(name), str(version))
        raw_texts = raw_package.get("texts")
        if not isinstance(raw_texts, list):
            problems.append(f"{label}: texts 不是数组")
            continue
        for raw_text in raw_texts:
            if not isinstance(raw_text, dict):
                problems.append(f"{label}: texts 中存在非对象条目")
                continue
            relative_path = raw_text.get("relative_path")
            expected_sha = raw_text.get("sha256")
            if not isinstance(relative_path, str) or not relative_path:
                problems.append(f"{label}: 缺少许可证文本 relative_path")
                continue
            if not isinstance(expected_sha, str) or not re.fullmatch(
                r"[0-9a-f]{64}", expected_sha
            ):
                problems.append(f"{label}: 许可证文件摘要格式无效")
                continue
            pure = PurePosixPath(relative_path)
            parts = pure.parts
            if (
                pure.is_absolute()
                or ".." in parts
                or "\\" in relative_path
                or "\x00" in relative_path
            ):
                problems.append(
                    f"{label}: 许可证路径不是受控相对路径: {relative_path}"
                )
                continue
            if parts[:2] != ("third_party", "licenses"):
                problems.append(
                    f"{label}: 许可证路径不在 third_party/licenses 下: {relative_path}"
                )
                continue
            path = root.joinpath(*parts)
            try:
                checked_path(path)
            except InventoryError:
                problems.append(f"{label}: 许可证输出路径不安全: {relative_path}")
                continue
            try:
                real = path.resolve(strict=True)
            except (OSError, RuntimeError) as exc:
                problems.append(f"{label}: 无法解析许可证文件 {relative_path}: {exc}")
                continue
            if not is_within(real, base_real) or not real.is_file():
                problems.append(
                    f"{label}: 许可证文件越出固定目录或不是普通文件: {relative_path}"
                )
                continue
            try:
                data = real.read_bytes()
            except OSError as exc:
                problems.append(f"{label}: 无法读取许可证文件 {relative_path}: {exc}")
                continue
            if len(data) > MAX_TEXT_BYTES:
                problems.append(f"{label}: 许可证文件超过 1 MiB: {relative_path}")
                continue
            if sha256_bytes(data) != expected_sha:
                problems.append(f"{label}: 许可证文本摘要不匹配: {relative_path}")
    return problems


def check(root: Path, output: Path, base: Path, base_real: Path,
          *, project: Path | None = None) -> int:
    target_project = project or root
    if not base.is_dir():
        raise InventoryError(f"未找到清单目录 {base}，请先运行生成模式")
    index_path = base / "index.json"
    if index_path.is_symlink():
        raise InventoryError(f"清单 {index_path} 是符号链接，拒绝读取")
    if not index_path.is_file():
        raise InventoryError(f"未找到清单 {index_path}，请先运行生成模式")
    notices_path = output / NOTICES_NAME
    if notices_path.is_symlink():
        raise InventoryError(f"声明文件 {notices_path} 是符号链接，拒绝读取")
    if not notices_path.is_file():
        raise InventoryError(f"未找到声明文件 {notices_path}，请先运行生成模式")

    actual = load_index(index_path)
    lock_sha = sha256_file(target_project / "Cargo.lock")
    metadata = run_cargo_metadata(target_project)
    results, skipped = collect_all(metadata)
    require_unchanged_lock(target_project, lock_sha)
    expected = build_index(results, lock_sha)

    problems = compare_index(expected, actual)
    problems.extend(verify_text_files(output, base, base_real, actual))

    try:
        expected_notices = render_notices(actual).encode("utf-8")
        current_notices = notices_path.read_bytes()
    except OSError as exc:
        problems.append(f"无法读取或渲染 {NOTICES_NAME}: {exc}")
    else:
        if current_notices != expected_notices:
            problems.append(f"{NOTICES_NAME} 与清单内容不一致，请重新生成")

    extras = list_files_under(base, output) - expected_output_files(results)
    report_extras(extras)

    if skipped:
        print(f"注意: 跳过 {len(skipped)} 个非 registry 依赖（不在本清单范围内）。")

    raw_missing = expected.get("missing_manual_review")
    if not isinstance(raw_missing, list):
        raw_missing = []
    missing_count = len(raw_missing)
    require_unchanged_lock(target_project, lock_sha)
    if problems:
        eprint(f"检查失败: 发现 {len(problems)} 个不一致：")
        for problem in problems[:MAX_REPORTED_ITEMS]:
            eprint("  " + problem)
        if len(problems) > MAX_REPORTED_ITEMS:
            eprint(f"  ... 还有 {len(problems) - MAX_REPORTED_ITEMS} 个")
        return 1
    if missing_count:
        eprint(
            f"检查未完成: 清单内部一致，但仍有 {missing_count} 项待人工复核，"
            "不能宣称已覆盖全部第三方许可。"
        )
        for item in raw_missing[:MAX_REPORTED_ITEMS]:
            assert isinstance(item, dict)
            reasons = item.get("reasons")
            reason_text = "；".join(reasons) if isinstance(reasons, list) else "未提供原因"
            eprint(
                f"  {package_label(str(item.get('name')), str(item.get('version')))}: "
                f"{reason_text}"
            )
        if len(raw_missing) > MAX_REPORTED_ITEMS:
            eprint(f"  ... 还有 {len(raw_missing) - MAX_REPORTED_ITEMS} 个")
        return 1
    print(
        f"检查通过: {output}；{len(results)} 个 registry 依赖、"
        f"{sum(len(result.texts) for result in results)} 个许可证文本，"
        "锁文件、清单与文本摘要一致。"
    )
    print(
        "提示: Cargo 清单不覆盖 bundled SQLite（public domain）及 Rust 标准库/"
        "musl 运行库，发行时仍须另列系统许可来源。"
    )
    return 0


def resolve_archive(root: Path, value: str) -> Path:
    archive = checked_path(root / value)
    if not archive.name.endswith(".tar.gz"):
        raise InventoryError("--export 文件名必须以 .tar.gz 结尾")
    if archive.exists():
        raise InventoryError("导出目标已存在，拒绝覆盖")
    if not archive.parent.is_dir():
        raise InventoryError("导出目标的父目录必须已存在")
    if is_within(archive, root / OVERRIDE_REL):
        raise InventoryError("导出目标不能位于源 override 目录")
    return archive


def export_archive(output: Path, index: dict[str, object], archive: Path) -> None:
    """只导出本次索引中的材料；同目录临时归档以硬链接原子发布，绝不覆盖。"""
    if index.get("missing_manual_review") != []:
        raise InventoryError("存在待人工复核材料，拒绝导出")
    base, base_real = resolve_base(output)
    problems = verify_text_files(output, base, base_real, index)
    if problems:
        raise InventoryError("导出前文本校验失败: " + problems[0])
    index_data = checked_path(output / INDEX_REL).read_bytes()
    notices_data = checked_path(output / NOTICES_NAME).read_bytes()
    if json.loads(index_data) != index or notices_data != render_notices(index).encode("utf-8"):
        raise InventoryError("导出前清单/声明校验失败")
    members = {NOTICES_NAME: (notices_data, None), INDEX_REL: (index_data, None)}
    for package in index["packages"]:
        for text in package["texts"]:
            members[text["relative_path"]] = (None, text["sha256"])
    checked_path(archive)
    if archive.exists():
        raise InventoryError("导出目标已存在，拒绝覆盖")
    temporary = None
    try:
        with tempfile.NamedTemporaryFile(prefix=".license-export-", suffix=".tmp",
                                         dir=archive.parent, delete=False) as handle:
            temporary = Path(handle.name)
            with tarfile.open(fileobj=handle, mode="w:gz") as tar:
                for relative, (data, digest) in sorted(members.items()):
                    if data is None:
                        data = checked_path(output / relative).read_bytes()
                        if sha256_bytes(data) != digest:
                            raise InventoryError("归档时文本摘要不匹配，拒绝导出")
                    entry = tarfile.TarInfo("third-party-licenses/" + relative)
                    entry.size = len(data)
                    entry.mode = 0o644
                    tar.addfile(entry, io.BytesIO(data))
            handle.flush()
            os.fsync(handle.fileno())
        os.link(temporary, archive)  # EEXIST 包括并发出现的文件及悬空符号链接。
    except OSError as exc:
        raise InventoryError("归档写入/发布失败，未报告导出成功") from exc
    finally:
        if temporary is not None:
            temporary.unlink()
    print(f"导出归档: {archive}")
    print(f"保留生成目录: {output}")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="生成或核对第三方依赖许可证清单（必须在项目根目录运行）"
    )
    parser.add_argument("--manifest-dir", metavar="DIR",
                        help="目标 Cargo 工作区子目录（如 desktop 或 desktop/src-tauri），默认项目根目录")
    parser.add_argument("--output", metavar="DIR",
                        help="生成材料目录，默认 <manifest-dir>/target/license-inventory；支持外部目录")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--export", metavar="FILE.tar.gz",
                      help="生成并校验后导出；父目录须存在，绝不覆盖已有归档")
    mode.add_argument(
        "--check",
        action="store_true",
        help="只比较现有清单、Cargo.lock 摘要与许可证文本摘要，不写文件",
    )
    args = parser.parse_args(argv)

    try:
        root = require_project_root()
        project = resolve_project_dir(root, args.manifest_dir)
        output = resolve_output(root, args.output, project)
        base, base_real = resolve_base(output)
        if args.check:
            return check(root, output, base, base_real, project=project)
        archive = resolve_archive(root, args.export) if args.export is not None else None
        return generate(root, output, base, base_real, archive, project=project)
    except InventoryError as exc:
        eprint(f"错误: {exc}")
        return 2
    except KeyboardInterrupt:
        eprint("已中断。")
        return 130
    except Exception as exc:  # 防止把内部异常误报为成功
        eprint(f"错误: 未预期异常 {type(exc).__name__}: {exc}")
        return 2


if __name__ == "__main__":
    sys.exit(main())
