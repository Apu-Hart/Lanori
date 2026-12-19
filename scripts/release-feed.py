"""Sign and verify Lanori release feeds with OpenSSL Ed25519."""
import argparse
import base64
import hashlib
import os
import json
from pathlib import Path
import re
import shutil
import struct
import subprocess
import tempfile
import time
import zipfile
from urllib.parse import urlsplit


MAX_FEED = 256 * 1024
PUBLIC_PREFIX = bytes.fromhex("302a300506032b6570032100")


def openssl(program, *arguments):
    return subprocess.run(
        [program, *map(str, arguments)], check=True, stdout=subprocess.PIPE
    ).stdout


def public_key(program, private):
    der = openssl(program, "pkey", "-in", private, "-pubout", "-outform", "DER")
    if len(der) != len(PUBLIC_PREFIX) + 32 or not der.startswith(PUBLIC_PREFIX):
        raise ValueError("expected an Ed25519 private key")
    return der[len(PUBLIC_PREFIX):].hex()


def sign(program, private, payload):
    with tempfile.TemporaryDirectory(prefix="lanori-sign-") as directory:
        path = Path(directory) / "payload"
        path.write_bytes(payload)
        signature = openssl(program, "pkeyutl", "-sign", "-rawin", "-inkey", private, "-in", path)
    if len(signature) != 64:
        raise ValueError("expected an Ed25519 signature")
    envelope = json.dumps(
        {"payload": base64.b64encode(payload).decode("ascii"), "signature": signature.hex()},
        separators=(",", ":"),
    ).encode()
    if len(envelope) > MAX_FEED:
        raise ValueError("signed envelope exceeds 256 KiB")
    return envelope


def unique_fields(pairs):
    fields = dict(pairs)
    if len(fields) != len(pairs):
        raise ValueError("JSON contains a duplicate field")
    return fields


def verify(program, key, data):
    if len(data) > MAX_FEED:
        raise ValueError("signed envelope exceeds 256 KiB")
    document = json.loads(data.decode("utf-8"), object_pairs_hook=unique_fields)
    signature_hex = document["signature"]
    if not re.fullmatch(r"[\da-fA-F]{64}", key, re.ASCII) or not re.fullmatch(
        r"[\da-fA-F]{128}", signature_hex, re.ASCII
    ):
        raise ValueError("invalid Ed25519 public key or signature encoding")
    public = bytes.fromhex(key)
    payload = base64.b64decode(document["payload"], validate=True)
    if base64.b64encode(payload).decode("ascii") != document["payload"]:
        raise ValueError("payload is not canonical Base64")
    signature = bytes.fromhex(signature_hex)
    with tempfile.TemporaryDirectory(prefix="lanori-verify-") as directory:
        root = Path(directory)
        (root / "key").write_bytes(PUBLIC_PREFIX + public)
        (root / "payload").write_bytes(payload)
        (root / "signature").write_bytes(signature)
        openssl(program, "pkeyutl", "-verify", "-rawin", "-pubin", "-keyform", "DER",
                "-inkey", root / "key", "-in", root / "payload", "-sigfile", root / "signature")
    return json.loads(payload.decode("utf-8"), object_pairs_hook=unique_fields)


LEVELS = ("normal", "important", "security")
VERSION = re.compile(r"[0-9]+\.[0-9]+\.[0-9]+(?:-fix[0-9]+)?")


def exe_version(path):
    with path.open("rb") as file:
        header = file.read(64)
        if len(header) != 64 or header[:2] != b"MZ":
            raise ValueError("expected a Windows executable")
        file.seek(struct.unpack_from("<I", header, 60)[0])
        if file.read(6) != b"PE\0\0\x64\x86":
            raise ValueError("expected a Windows x64 executable")
    env = dict(os.environ, TL_RELEASE_TOOL_EXE=str(path.resolve()))
    result = subprocess.run(
        ["powershell.exe", "-NoProfile", "-NonInteractive", "-Command",
         "(Get-Item -LiteralPath $env:TL_RELEASE_TOOL_EXE -ErrorAction Stop).VersionInfo.ProductVersion"],
        check=True, capture_output=True, text=True, env=env,
    ).stdout.strip()
    if not VERSION.fullmatch(result):
        raise ValueError("the executable has no valid Lanori ProductVersion")
    return result


def file_info(path):
    with path.open("rb") as file:
        size = os.fstat(file.fileno()).st_size
        if not 0 < size <= 160 * 1024 * 1024:
            raise ValueError("the executable size is out of range")
        return size, hashlib.file_digest(file, "sha256").hexdigest()


def https_url(value):
    url = urlsplit(value)
    if url.scheme != "https" or not url.hostname or url.username is not None or url.query or url.fragment:
        raise ValueError("expected a direct HTTPS download URL")
    return value


def message_text(path, limit):
    value = path.read_bytes().decode("utf-8-sig")
    if not value.strip() or len(value.encode()) > limit or any(
        (ord(c) < 32 or 127 <= ord(c) < 160) and c not in "\n\r\t" for c in value
    ):
        raise ValueError(f"invalid text in {path.name}")
    return value


def write_payload(path, value):
    with path.open("x", encoding="utf-8", newline="\n") as file:
        json.dump(value, file, ensure_ascii=False, indent=2)
        file.write("\n")


def version_key(value):
    if not isinstance(value, str) or not VERSION.fullmatch(value):
        raise ValueError("invalid Lanori version")
    base, _, fix = value.partition("-fix")
    parts = tuple(int(part.lstrip("0") or "0") for part in (*base.split("."), fix))
    if any(part > 0xffffffff for part in parts):
        raise ValueError("Lanori version exceeds u32")
    return parts


def release_files(version):
    version_key(version)
    brand = "TerraLink" if version == "0.4.8" else "Lanori"
    # The previous updater requires its original EXE basename for the bridge.
    installer = "TerraLink" if version == "0.4.9" else brand
    return (
        f"{installer}-{version}-win-x64.exe", f"{brand}-{version}-source.zip",
        f"{brand}-{version}-licenses.zip", "update.json", "update.sig",
        f"{brand}-{version}-SHA256SUMS.txt",
    )


def digest_file(path):
    with path.open("rb") as data:
        return hashlib.file_digest(data, "sha256").hexdigest()


def validate_bundle(args):
    exe, source, licenses, manifest, signature, sums = release_files(args.version)
    expected = {exe, source, licenses, manifest, signature, sums}
    if {p.name for p in args.directory.iterdir()} != expected:
        raise ValueError("unexpected or missing release members")
    directory = args.directory
    payload = verify(args.openssl, args.key, (directory / manifest).read_bytes())
    if payload.get("schema") != 1 or payload.get("kind") != "update":
        raise ValueError("expected a signed update manifest")
    update = payload["update"]
    if (update.get("version"), update.get("platform"), update.get("download"), update.get("mirror")) != (
        args.version, "windows-x64", args.download, args.mirror
    ):
        raise ValueError("update version, platform or endpoints differ")
    if file_info(directory / exe) != (update.get("size"), update.get("sha256")):
        raise ValueError("executable differs from the signed manifest")
    if payload.get("release") != {
        "commit": args.commit,
        "source_sha256": digest_file(directory / source),
        "licenses_sha256": digest_file(directory / licenses),
    }:
        raise ValueError("source, licenses or commit differ from the signed manifest")
    if (directory / signature).read_bytes() != bytes.fromhex(json.loads((directory / manifest).read_bytes())["signature"]):
        raise ValueError("detached signature differs")
    hashes = [f"{digest_file(directory / name)}  {name}" for name in sorted(expected - {sums})]
    if (directory / sums).read_text(encoding="ascii").splitlines() != hashes:
        raise ValueError("release checksums differ")


def github_notes(args):
    raw = args.manifest.read_bytes()
    payload = verify(args.openssl, args.key, raw)
    update = payload.get("update")
    if payload.get("schema") != 1 or payload.get("kind") != "update" or not isinstance(update, dict):
        raise ValueError("expected a signed update manifest")
    version = update["version"]
    version_key(version)
    exe, source, licenses, _, _, sums = release_files(version)
    base, name = https_url(update["mirror"]).rsplit("/", 1)
    if name != exe:
        raise ValueError("unexpected mirror filename")
    if args.download_origin:
        base = f"{https_url(args.download_origin).rstrip('/')}/{version}"
    marker = "<!-- terralink-update-v1"
    notes = update["notes"].rstrip()
    if marker in notes.splitlines():
        raise ValueError("release notes contain the signed manifest marker")
    body = (
        f"{notes}\n\n[完整源码]({base}/{source}) · [第三方许可]({base}/{licenses})"
        f" · [SHA-256 校验]({base}/{sums})\n\n{marker}\n{raw.decode('ascii')}\n-->"
    ).encode("utf-8")
    if len(body) > 65_000:
        raise ValueError("GitHub release body exceeds 65000 bytes")
    with args.output.open("xb") as output:
        output.write(body)


def license_bundle(root, output):
    required = [
        "LICENSE", "docs/THIRD_PARTY_NOTICES.md", "RELEASE-LICENSES.txt",
        "assets/fonts/OFL-LanoriSans.txt", "easytier-candidate/LICENSE",
    ]
    paths = [root / name for name in required]
    paths.extend(path for path in (root / "licenses").rglob("*") if path.is_file())
    paths.extend((root / "vendor").glob("*/LICENSE"))
    with zipfile.ZipFile(output, "x", zipfile.ZIP_DEFLATED) as archive:
        for path in sorted(paths):
            member = zipfile.ZipInfo(path.relative_to(root).as_posix())
            archive.writestr(member, path.read_bytes(), compress_type=zipfile.ZIP_DEFLATED)


def recovery_bundle(action, version, directory, path):
    names = release_files(version)
    if action == "pack-recovery":
        with zipfile.ZipFile(path, "x", zipfile.ZIP_STORED) as archive:
            for name in names:
                archive.write(directory / name, name)
    else:
        with zipfile.ZipFile(path) as archive:
            entries = archive.infolist()
            if (len(entries) != len(names) or {entry.filename for entry in entries} != set(names)
                    or sum(entry.file_size for entry in entries) > 256 * 1024 * 1024):
                raise ValueError("invalid recovery archive contents")
            directory.mkdir()
            for name in names:
                with archive.open(name) as source, (directory / name).open("xb") as target:
                    shutil.copyfileobj(source, target)


def announcement_eligible(notice, current, now):
    def text(value, limit):
        return isinstance(value, str) and value.strip() and len(value.encode()) <= limit and not any(
            (ord(char) < 32 or 127 <= ord(char) < 160) and char not in "\n\t\r" for char in value
        )
    if not isinstance(notice, dict):
        return False
    identity, revision = notice.get("id"), notice.get("revision", 0)
    start, end = notice.get("starts_at"), notice.get("expires_at")
    if not (isinstance(identity, str) and re.fullmatch(r"[a-zA-Z0-9._-]{1,96}", identity)
            and type(revision) is int and 0 <= revision <= 0xffffffff
            and text(notice.get("title"), 250) and text(notice.get("body"), 36_000)
            and notice.get("level") in LEVELS and type(start) is int and type(end) is int
            and 0 <= start <= now < end <= 0xffffffffffffffff):
        return False
    try:
        minimum, maximum = (notice.get(key) for key in ("min_version", "max_version"))
        return ((minimum is None or version_key(minimum) <= current)
                and (maximum is None or current <= version_key(maximum)))
    except (ValueError, TypeError):
        return False


def verify_first_notice(payload, version, reviewed, now):
    notices = payload.get("announcements")
    if not (type(payload.get("schema")) is int and payload["schema"] == 1
            and payload.get("kind") == "announcements"
            and isinstance(notices, list) and len(notices) <= 64):
        raise ValueError("invalid signed announcement feed")
    for notice in notices:
        if not isinstance(notice, dict) or any(
            not isinstance(notice.get(key), str) for key in ("id", "title", "body", "level")
        ) or notice["level"] not in LEVELS or any(
            type(value) is not int or not 0 <= value <= maximum
            for value, maximum in ((notice.get("revision", 0), 0xffffffff),
                                   (notice.get("starts_at"), 0xffffffffffffffff),
                                   (notice.get("expires_at"), 0xffffffffffffffff))
        ) or any(
            notice.get(key) is not None and not isinstance(notice[key], str)
            for key in ("min_version", "max_version")
        ):
            raise ValueError("the client cannot deserialize an announcement")
    if reviewed is not None:
        title, separator, body = reviewed.read_text(encoding="utf-8-sig").partition("\n\n")
        if not separator:
            raise ValueError("reviewed announcement needs a title and body")
    seen = set()
    current = version_key(version)
    for notice in notices:
        if not announcement_eligible(notice, current, now) or notice["id"] in seen:
            continue
        seen.add(notice["id"])
        if reviewed is None or (
            notice["title"] == title.removeprefix("# ")
            and notice["body"].replace("\r\n", "\n").rstrip("\n") == body.rstrip("\n")
        ):
            return
    raise ValueError("announcement is missing, inactive or inapplicable")


def make_update(args):
    version = exe_version(args.exe)
    size, sha = file_info(args.exe)
    if not 0 < args.min_windows_build <= 2**32 - 1:
        raise ValueError("invalid minimum Windows build")
    update = {
        "version": version, "level": args.level, "platform": "windows-x64",
        "min_windows_build": args.min_windows_build, "notes": message_text(args.notes, 64_000),
        "download": https_url(args.download), "size": size, "sha256": sha,
        "published_at": args.published_at or int(time.time()),
    }
    if args.mirror:
        update["mirror"] = https_url(args.mirror)
    payload = {"schema": 1, "kind": "update", "update": update}
    if args.commit or args.source_zip or args.licenses_zip:
        if not args.commit or not re.fullmatch(r"[0-9a-f]{40}", args.commit) or not args.source_zip or not args.licenses_zip:
            raise ValueError("a release requires the commit and both source and license archives")
        payload["release"] = {
            "commit": args.commit, "source_sha256": digest_file(args.source_zip),
            "licenses_sha256": digest_file(args.licenses_zip),
        }
    if not 0 < update["published_at"] <= int(time.time()) + 300:
        raise ValueError("invalid release timestamp")
    write_payload(args.output, payload)


def make_announcement(args):
    if not re.fullmatch(r"[A-Za-z0-9._-]{1,96}", args.id) or not 0 <= args.starts < args.expires:
        raise ValueError("invalid announcement ID or validity period")
    notice = {
        "id": args.id,
        "revision": args.revision, "title": args.title, "body": message_text(args.body, 36_000),
        "level": args.level, "starts_at": args.starts, "expires_at": args.expires,
    }
    if not 0 <= args.revision <= 0xFFFFFFFF:
        raise ValueError("invalid announcement revision")
    if not notice["title"].strip() or len(notice["title"].encode()) > 250 or not notice["title"].isprintable():
        raise ValueError("invalid announcement title")
    for key, bound in (("min_version", args.min_version), ("max_version", args.max_version)):
        if bound:
            if not VERSION.fullmatch(bound):
                raise ValueError("invalid announcement version bound")
            notice[key] = bound
    if args.min_version and args.max_version and version_key(args.min_version) > version_key(args.max_version):
        raise ValueError("announcement bounds are reversed")
    write_payload(args.output, {"schema": 1, "kind": "announcements", "announcements": [notice]})


def stage_update(args, payload):
    update = payload.get("update")
    if payload.get("kind") != "update" or payload.get("schema") != 1 or not isinstance(update, dict):
        raise ValueError("expected a signed update manifest")
    version = exe_version(args.exe)
    size, sha = file_info(args.exe)
    if (version, size, sha, "windows-x64") != (
        update.get("version"), update.get("size"), update.get("sha256"), update.get("platform")
    ):
        raise ValueError("signed update and executable differ")
    name = release_files(version)[0]
    folders = [args.output / "github", args.output / "r2" / "update",
               args.output / "r2" / "releases" / version]
    args.output.mkdir()
    for folder in folders:
        folder.mkdir(parents=True)
    for dest in [folders[1] / "update.json", folders[2] / "update.json"]:
        shutil.copyfile(args.manifest, dest)
    for dest in [folders[0] / name, folders[2] / name]:
        shutil.copyfile(args.exe, dest)
        if file_info(dest) != (size, sha):
            raise ValueError("staged executable and signed update differ")
    print(f"Prepared {name} and update.json in {args.output}")

def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--openssl", default="openssl")
    commands = parser.add_subparsers(dest="action", required=True)
    public = commands.add_parser("public")
    public.add_argument("private", type=Path)
    signing = commands.add_parser("sign")
    signing.add_argument("private", type=Path)
    signing.add_argument("payload", type=Path)
    signing.add_argument("output", type=Path)
    verifying = commands.add_parser("verify")
    verifying.add_argument("key")
    verifying.add_argument("manifest", type=Path)
    update = commands.add_parser("update-payload")
    update.add_argument("exe", type=Path)
    update.add_argument("notes", type=Path)
    update.add_argument("output", type=Path)
    update.add_argument("--download", required=True)
    update.add_argument("--mirror")
    update.add_argument("--level", choices=LEVELS, required=True)
    update.add_argument("--min-windows-build", type=int, required=True)
    update.add_argument("--published-at", type=int)
    update.add_argument("--commit")
    update.add_argument("--source-zip", type=Path)
    update.add_argument("--licenses-zip", type=Path)
    bundle = commands.add_parser("check-bundle")
    for field in ("key", "version", "commit", "download", "mirror"):
        bundle.add_argument(field)
    bundle.add_argument("directory", type=Path)
    notes = commands.add_parser("github-notes")
    notes.add_argument("key")
    notes.add_argument("manifest", type=Path)
    notes.add_argument("output", type=Path)
    notes.add_argument("--download-origin")
    commands.add_parser("installer-name").add_argument("version")
    mirror = commands.add_parser("mirror-origin")
    mirror.add_argument("version")
    mirror.add_argument("download_origin")
    licenses = commands.add_parser("license-bundle")
    licenses.add_argument("root", type=Path)
    licenses.add_argument("output", type=Path)
    for action in ("pack-recovery", "unpack-recovery"):
        recovery = commands.add_parser(action)
        recovery.add_argument("version")
        recovery.add_argument("directory", type=Path)
        recovery.add_argument("archive", type=Path)
    first_notice = commands.add_parser("check-announcement")
    first_notice.add_argument("key")
    first_notice.add_argument("manifest", type=Path)
    first_notice.add_argument("version")
    first_notice.add_argument("reviewed", nargs="?", type=Path, default=None)
    first_notice.add_argument("--now", type=int, default=None)
    announcement = commands.add_parser("announcement-payload")
    announcement.add_argument("id")
    announcement.add_argument("title")
    announcement.add_argument("body", type=Path)
    announcement.add_argument("output", type=Path)
    announcement.add_argument("--level", choices=LEVELS, required=True)
    announcement.add_argument("--revision", type=int, default=0)
    announcement.add_argument("--starts", type=int, required=True)
    announcement.add_argument("--expires", type=int, required=True)
    announcement.add_argument("--min-version")
    announcement.add_argument("--max-version")
    stage = commands.add_parser("stage-update")
    for key in ("manifest", "exe", "output"):
        stage.add_argument(key, type=Path)
    stage.add_argument("key")
    args = parser.parse_args()
    if args.action == "public":
        print(public_key(args.openssl, args.private))
    elif args.action == "sign":
        payload = args.payload.read_bytes()
        parsed = json.loads(payload)
        if parsed.get("schema") != 1 or parsed.get("kind") not in ("update", "announcements"):
            parser.error("expected schema 1 and kind update or announcements")
        signed = sign(args.openssl, args.private, payload)
        verify(args.openssl, public_key(args.openssl, args.private), signed)
        with args.output.open("xb") as output:
            output.write(signed)
    elif args.action == "update-payload":
        make_update(args)
    elif args.action == "announcement-payload":
        make_announcement(args)
    elif args.action == "check-bundle":
        validate_bundle(args)
    elif args.action == "github-notes":
        github_notes(args)
    elif args.action == "installer-name":
        print(release_files(args.version)[0])
    elif args.action == "mirror-origin":
        version_key(args.version)
        origin = https_url(args.download_origin)
        if args.version == "0.4.9" and origin == "https://wihe.dpdns.org/releases/":
            origin = "https://terralink-distribution.yunye-update.workers.dev/releases/"
        print(origin)
    elif args.action == "license-bundle":
        license_bundle(args.root, args.output)
    elif args.action in ("pack-recovery", "unpack-recovery"):
        recovery_bundle(args.action, args.version, args.directory, args.archive)
    elif args.action == "check-announcement":
        payload = verify(args.openssl, args.key, args.manifest.read_bytes())
        verify_first_notice(payload, args.version, args.reviewed,
                            int(time.time()) if args.now is None else args.now)
    else:
        payload = verify(args.openssl, args.key, args.manifest.read_bytes())
        if args.action == "stage-update":
            stage_update(args, payload)
        else:
            print(json.dumps(payload, indent=2))


if __name__ == "__main__":
    main()
