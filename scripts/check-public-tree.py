"""Audit the staged source without printing matched values."""

from io import BytesIO
import os
from pathlib import Path, PurePosixPath
import re
import shutil
import struct
import subprocess
import sys
import tarfile
import tempfile
import zlib
import xml.etree.ElementTree as ET


BLOCKED_SUFFIXES = {
    ".exe", ".dll", ".lib", ".sys", ".pfx", ".p12", ".key", ".pem", ".db",
    ".sqlite", ".sqlite3", ".pcap", ".pcapng", ".dmp", ".zip", ".log", ".pdb",
    ".7z", ".msi", ".jks", ".sqlite-wal", ".sqlite-shm", ".db-wal", ".db-shm",
}
BLOCKED_SEGMENTS = {
    ".git", ".idea", ".vscode", ".wrangler", "target", "core-target",
    "delivery", "logs", "cache", "scratch",
}
SECRET = re.compile(
    rb"-----BEGIN (?:[A-Z ]+ )?PRIVATE KEY-----"
    rb"|\b(?:gh[pousr]_[A-Za-z0-9]{30,}|github_pat_[A-Za-z0-9_]{30,}"
    rb"|(?:AKIA|ASIA)[A-Z0-9]{16}|AIza[A-Za-z0-9_-]{35}|xox[baprs]-[A-Za-z0-9-]{16,})\b"
)
DEVELOPER_PATH = re.compile(
    r"(?i)(?<![A-Za-z])(?:[A-Z]:[\\/]+(?:Users|TerraLink|Lanori|Toolkit)[\\/]"
    r"|[DE]:[\\/]+(?:tmp|项目|备份|其他开源项目)[\\/])"
)
INTERNAL_DOC = re.compile(r"工作日志|开发日志|任务书|内部测试报告|内部交接|验收截图")


def git(*args):
    return subprocess.check_output(["git", *args])


def file_findings(path, data):
    if SECRET.search(data):
        yield "credential pattern"
    if data.startswith(b"MZ"):
        yield "portable executable"
    if b"\0" not in data or path.suffix.lower() in {".png", ".jpg", ".jpeg", ".webp", ".svg"}:
        if DEVELOPER_PATH.search(data.decode("utf-8", errors="ignore")):
            yield "local developer path"
        if len(data) >= 2 and len(data) % 2 == 0:
            if DEVELOPER_PATH.search(data.decode("utf-16-le", errors="ignore")):
                yield "local UTF-16 path"


SYSTEM_DLLS = {
    b"advapi32.dll", b"api-ms-win-core-synch-l1-2-0.dll", b"bcrypt.dll",
    b"bcryptprimitives.dll", b"comctl32.dll", b"crypt32.dll", b"d3dcompiler_47.dll",
    b"dwmapi.dll", b"gdi32.dll", b"imm32.dll", b"iphlpapi.dll", b"kernel32.dll",
    b"msvcrt.dll", b"ntdll.dll", b"ole32.dll", b"oleaut32.dll", b"opengl32.dll",
    b"psapi.dll", b"rpcrt4.dll", b"shell32.dll", b"user32.dll", b"uxtheme.dll",
    b"wintrust.dll", b"ws2_32.dll",
}


def pe_runtime(data, desktop=False):
    if data[:2] != b"MZ":
        raise ValueError("missing DOS header")
    pe = struct.unpack_from("<I", data, 60)[0]
    if data[pe:pe + 6] != b"PE\0\0\x64\x86":
        raise ValueError("expected a Windows x64 executable")
    sections = struct.unpack_from("<H", data, pe + 6)[0]
    optional_size = struct.unpack_from("<H", data, pe + 20)[0]
    optional = pe + 24
    if optional_size < 224 or struct.unpack_from("<H", data, optional)[0] != 0x20B:
        raise ValueError("invalid PE32+ optional header")

    def directory(index):
        return struct.unpack_from("<II", data, optional + 112 + index * 8)

    def file_offset(rva):
        for section in range(sections):
            header = optional + optional_size + 40 * section
            virtual_size, address, raw_size, raw_at = struct.unpack_from("<IIII", data, header + 8)
            delta = rva - address
            if 0 <= delta < min(virtual_size, raw_size) and raw_at + delta < len(data):
                return raw_at + delta
        raise ValueError("invalid PE directory address")

    if directory(6) != (0, 0):
        raise ValueError("PE has a debug directory")
    names = set()
    for kind, bytes_per_entry, name_offset in ((1, 20, 12), (13, 32, 4)):
        address, size = directory(kind)
        if not address:
            continue
        start = file_offset(address)
        for entry in range(start, start + size - bytes_per_entry + 1, bytes_per_entry):
            fields = data[entry:entry + bytes_per_entry]
            if not any(fields):
                break
            rva = struct.unpack_from("<I", fields, name_offset)[0]
            if kind == 13 and not (fields[0] & 1):
                rva -= struct.unpack_from("<Q", data, optional + 24)[0]
            name = file_offset(rva)
            end = data.index(0, name, min(len(data), name + 256))
            names.add(data[name:end].lower())
    unknown = names - SYSTEM_DLLS
    if unknown:
        raise ValueError(f"PE imports unapproved DLLs: {sorted(n.decode('ascii', 'replace') for n in unknown)}")

    resource_rva, resource_size = directory(2)
    manifests = []
    if resource_rva:
        base = file_offset(resource_rva)

        def entries(relative):
            if relative + 16 > resource_size:
                raise ValueError("invalid PE resource directory")
            directory_at = base + relative
            count = sum(struct.unpack_from("<HH", data, directory_at + 12))
            if relative + 16 + count * 8 > resource_size:
                raise ValueError("invalid PE resource entries")
            return [struct.unpack_from("<II", data, directory_at + 16 + n * 8) for n in range(count)]

        for resource_type, relative in entries(0):
            if resource_type != 24 or not (relative & 0x80000000):
                continue
            for _, languages in entries(relative & 0x7fffffff):
                for _, leaf in entries(languages & 0x7fffffff):
                    if leaf + 16 > resource_size:
                        raise ValueError("invalid PE manifest leaf")
                    rva, size = struct.unpack_from("<II", data, base + leaf)
                    offset = file_offset(rva)
                    manifests.append(ET.fromstring(data[offset:offset + size].rstrip(b"\0")))
    levels = [node.attrib for xml in manifests for node in xml.findall(".//{*}requestedExecutionLevel")]
    # MinGW's default manifest omits uiAccess, which Windows defaults to false.
    ui_access_default = None if desktop else "false"
    if (desktop and len(levels) != 1) or any(
        level.get("level") != "asInvoker" or level.get("uiAccess", ui_access_default) != "false"
        for level in levels
    ):
        raise ValueError("PE execution privileges differ from asInvoker with uiAccess disabled")
    return sorted(name.decode("ascii") for name in names)


def bundled_archive(exe):
    signature = b"7z\xbc\xaf\x27\x1c"
    start = exe.find(signature)
    while start >= 0:
        header = exe[start + 12:start + 32]
        if len(header) == 20:
            header_crc = struct.unpack_from("<I", exe, start + 8)[0]
            if zlib.crc32(header) == header_crc:
                offset, size, checksum = struct.unpack("<QQI", header)
                next_header = start + 32 + offset
                end = next_header + size
                if end <= len(exe) and zlib.crc32(exe[next_header:end]) == checksum:
                    return exe[start:end]
        start = exe.find(signature, start + len(signature))
    raise ValueError("bundled 7z archive was not found")


def sevenzip():
    for name in ("7zz", "7z"):
        program = shutil.which(name)
        if program:
            return program
    if os.name == "nt":
        path = Path(os.environ.get("ProgramFiles", "")) / "7-Zip" / "7z.exe"
        if path.is_file():
            return str(path)
    raise ValueError("7-Zip is required to inspect the embedded archive")


def check_release(exe, core, cli, licenses=None):
    paths = [Path(name) for name in (exe, core, cli)]
    try:
        binaries = [path.read_bytes() for path in paths]
        for index, (path, data) in enumerate(zip(paths, binaries)):
            try:
                imports = pe_runtime(data, desktop=index == 0)
                print(f"{path.name} imports: {', '.join(imports)}")
            except (ValueError, struct.error, ET.ParseError) as error:
                raise ValueError(f"{path.name}: {error}") from error
        key = os.environ.get("TERRALINK_RELEASE_PUBLIC_KEY")
        if key and (not re.fullmatch(r"[a-fA-F0-9]{64}", key) or key.lower().encode() not in binaries[0].lower()):
            raise ValueError("the configured release public key is missing from the EXE")
        tool = sevenzip()
        with tempfile.TemporaryDirectory(prefix="lanori-audit-") as directory:
            archive = Path(directory) / "runtime.7z"
            archive.write_bytes(bundled_archive(binaries[0]))
            listing = subprocess.check_output(
                [tool, "l", "-slt", "-ba", "-sccUTF-8", "--", archive], encoding="utf-8"
            )
            members = [
                line.removeprefix("Path = ").replace("\\", "/")
                for line in listing.splitlines() if line.startswith("Path = ")
            ]
            expected = {
                "runtime/easytier-core.exe", "runtime/easytier-cli.exe",
                "licenses/LICENSE-Terracotta-AGPL.txt", "licenses/LICENSE-EasyTier-LGPL.txt",
                "licenses/LICENSE-GPL-3.0.txt", "licenses/OFL-LanoriSans.txt",
                "licenses/RELEASE-LICENSES.txt",
            }
            if licenses is not None:
                expected.add("licenses/licenses.zip")
            if len(members) != len(expected) or set(members) != expected:
                raise ValueError("unexpected members in the embedded runtime archive")
            subprocess.run([tool, "t", "-bso0", "-bsp0", "--", archive], check=True)
            required = dict(zip(("runtime/easytier-core.exe", "runtime/easytier-cli.exe"), binaries[1:]))
            required.update({
                "licenses/OFL-LanoriSans.txt": Path("assets/fonts/OFL-LanoriSans.txt").read_bytes(),
                "licenses/RELEASE-LICENSES.txt": Path("RELEASE-LICENSES.txt").read_bytes(),
            })
            if licenses is not None:
                required["licenses/licenses.zip"] = Path(licenses).read_bytes()
            for member, data in required.items():
                if subprocess.check_output(
                    [tool, "x", "-so", "-bsp0", "--", archive, member]
                ) != data:
                    raise ValueError(f"{member} differs from the audited build input")
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        print(f"Release artifact check failed: {error}", file=sys.stderr)
        return 1
    return check_binaries(paths)


def check_binaries(paths):
    problems = False
    for name in paths:
        path = Path(name)
        data = path.read_bytes()
        findings = set()
        if SECRET.search(data):
            findings.add("credential pattern")
        for encoding in ("utf-8", "utf-16-le"):
            for offset in range(1 if encoding == "utf-8" else 2):
                if DEVELOPER_PATH.search(data[offset:].decode(encoding, errors="ignore")):
                    findings.add("local developer path")
        for finding in sorted(findings):
            print(f"{finding}: {path.name}", file=sys.stderr)
        problems |= bool(findings)
    return int(problems)


def main():
    if len(sys.argv) in (5, 6) and sys.argv[1] == "--release-exe":
        return check_release(*sys.argv[2:])
    if len(sys.argv) > 2 and sys.argv[1] == "--binary":
        return check_binaries(sys.argv[2:])
    if subprocess.call(["git", "diff", "--quiet", "--"]):
        print("Audit requires tracked working files to match the index.", file=sys.stderr)
        return 1
    raw = git("ls-files", "--stage", "-z").decode()
    entries = {}
    for row in raw.split("\0"):
        if row:
            header, name = row.split("\t", 1)
            mode, _, stage = header.split()
            if mode not in {"100644", "100755"} or stage != "0":
                print(f"unsupported entry: {name}", file=sys.stderr)
                return 1
            entries[name] = mode
    if not entries:
        print("No source files are staged.", file=sys.stderr)
        return 1
    tree = git("write-tree").decode().strip()
    archive = git("-c", "core.autocrlf=false", "archive", "--format=tar", tree)
    problems = []
    seen = set()
    with tarfile.open(fileobj=BytesIO(archive)) as source:
        for item in source:
            if item.isdir():
                continue
            seen.add(item.name)
            path = PurePosixPath(item.name)
            if (not item.isfile() or path.is_absolute() or ".." in path.parts
                    or path.suffix.lower() in BLOCKED_SUFFIXES or set(path.parts) & BLOCKED_SEGMENTS
                    or INTERNAL_DOC.search(path.name) or path.name == ".env"
                    or (path.name.startswith(".env.") and path.name != ".env.example")):
                problems.append((item.name, "blocked path"))
                continue
            data = source.extractfile(item).read()
            problems.extend((item.name, reason) for reason in file_findings(path, data))
    if seen != entries.keys():
        problems.append(("<tree>", "archive content differs from indexed paths"))
    if problems:
        for name, reason in problems:
            print(f"{reason}: {name}", file=sys.stderr)
        return 1
    print(f"Checked {len(entries)} files in staged tree {tree}.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
