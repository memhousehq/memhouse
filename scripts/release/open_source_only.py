#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""Check that release artefacts hold nothing from ee/ (ADR 0009, RP-02).

    scripts/release/open_source_only.py <file or directory>...
    scripts/release/open_source_only.py --self-test

Every artefact is Apache-2.0 (docs: CC BY 4.0), so none may contain a file of the commercial
directory, a program built with one of its crates, or a bill of materials that lists one.
Archives are read through to the files in them, container images included. A program is
recognised by the crate paths the compiler leaves in it, which is why every crate of ee/ is
named `memhouse-ee-*` (`cargo xtask boundary` holds them to that).
"""

import gzip
import io
import re
import sys
import tarfile
import zipfile
from pathlib import Path

# A member of an archive that is, or is under, the commercial directory or one of its crates.
MEMBER = re.compile(r"(^|/)ee/(crates|Cargo\.(toml|lock)|LICENSE|README\.md)|(^|/)memhouse-ee-")
# ELF, Mach-O (thin and universal), PE.
PROGRAM = (b"\x7fELF", b"\xcf\xfa\xed\xfe", b"\xca\xfe\xba\xbe", b"MZ")
# How a crate of ee/ shows in a program: in symbol and module names, and in source paths.
IN_PROGRAM = (b"memhouse_ee_", b"memhouse-ee-")
# The licence line every source file of ee/ starts with, whatever its comment syntax. Written in
# two parts so that this file is not one of them.
LICENCE = b"SPDX-License-Identifier: LicenseRef-" + b"MemHouse-Commercial"


def check(name, data, found):
    """Add to `found` what makes `data`, the content of `name`, not open source."""
    if data.startswith(PROGRAM):
        for mark in IN_PROGRAM:
            if mark in data:
                found.append(f"{name}: is built with a crate of ee/ ({mark.decode()}*)")
                break
        return
    if LICENCE in data[:512]:
        found.append(f"{name}: carries the commercial licence")
    if name.endswith((".json", ".lock")) and b"memhouse-ee-" in data:
        found.append(f"{name}: lists a crate of ee/")
    if data.startswith(b"PK\x03\x04"):
        with zipfile.ZipFile(io.BytesIO(data)) as z:
            for m in z.infolist():
                if not m.is_dir():
                    member(name, m.filename, z.read(m), found)
        return
    # Compressed or not; a layer of an image has no file name to tell it by.
    try:
        with tarfile.open(fileobj=io.BytesIO(data)) as t:
            for m in t:
                member(name, m.name, t.extractfile(m).read() if m.isfile() else b"", found)
    except tarfile.ReadError:
        if data.startswith(b"\x1f\x8b"):  # one compressed file, such as a changelog in a base image
            check(f"{name}!", gzip.decompress(data), found)
        elif data.startswith(b"\x28\xb5\x2f\xfd"):
            raise SystemExit(f"open_source_only: {name}: compressed with zstd, which this check can't read")


def member(archive, path, data, found):
    name = f"{archive}!{path}"
    if MEMBER.search(path):
        found.append(f"{name}: is from ee/")
    check(name, data, found)


def self_test():
    """Each way in is found, alone and nested, and an open source artefact passes."""

    def tar(files, mode="w:gz"):
        out = io.BytesIO()
        with tarfile.open(fileobj=out, mode=mode) as t:
            for path, data in files.items():
                info = tarfile.TarInfo(path)
                info.size = len(data)
                t.addfile(info, io.BytesIO(data))
        return out.getvalue()

    def zipped(files):
        out = io.BytesIO()
        with zipfile.ZipFile(out, "w") as z:
            for path, data in files.items():
                z.writestr(path, data)
        return out.getvalue()

    program = b"\x7fELF...crates/memhouse-core/src/policy.rs"
    clean = {
        "memhouse/memhouse": program,
        "memhouse/CHANGELOG.md": b"`memhouse-ee-policy` is in ee/",
        "tree/employee/crates.md": b"",
        "doc/changelog.gz": gzip.compress(b"changes"),
    }
    bad = {
        "a program": {"m/memhouse": program + b"crates/memhouse-ee-policy/src/merge.rs"},
        "a source file": {"m/src/x.rs": b"// " + LICENCE + b"\n"},
        "the directory": {"m/ee/Cargo.toml": b""},
        "a crate": {"memhouse-ee-policy-2.0.0/Cargo.toml": b""},
        "a compressed program": {"m/memhouse.gz": gzip.compress(program + b"memhouse_ee_policy")},
        "a bill of materials": {"m/sbom.cdx.json": b'{"name": "memhouse-ee-policy"}'},
    }
    for wrap in (tar, zipped, lambda f: tar({"blobs/sha256/0a": tar(f)}, "w")):
        found = []
        check("clean", wrap(clean), found)
        assert not found, found
        for what, files in bad.items():
            found = []
            check(what, wrap({**clean, **files}), found)
            assert found, f"{what} was not found"
    print("open_source_only: self-test ok")


def main(args):
    if args == ["--self-test"]:
        return self_test()
    if not args or any(a.startswith("-") for a in args):
        raise SystemExit("usage: scripts/release/open_source_only.py <file or directory>... | --self-test")
    files = []
    for a in map(Path, args):
        files += sorted(f for f in a.rglob("*") if f.is_file()) if a.is_dir() else [a]
    # A directory that is empty because a step before this one failed is not a release that passed.
    if not files:
        raise SystemExit("open_source_only: no artefact to check")
    found = []
    for f in files:
        check(str(f), f.read_bytes(), found)
    for line in found:
        print(f"open_source_only: {line}", file=sys.stderr)
    if found:
        raise SystemExit(1)
    print(f"open_source_only: {len(files)} artefact(s) hold nothing from ee/")


if __name__ == "__main__":
    main(sys.argv[1:])
