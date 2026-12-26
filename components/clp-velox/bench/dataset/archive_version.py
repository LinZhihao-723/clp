"""Prints the format versions of the single-file clp-s archives in a directory, with the number of archives of each.

The header is described in CLP, components/core/src/clp_s/SingleFileArchiveDefs.hpp.
"""
import collections, os, struct, sys

MAGIC = bytes([0xFD, 0x2F, 0xC5, 0x30])
versions = collections.Counter()
for name in sorted(os.listdir(sys.argv[1])):
    with open(os.path.join(sys.argv[1], name), "rb") as f:
        magic, version = struct.unpack("<4sI", f.read(8))
    if magic != MAGIC:
        raise SystemExit(f"{name} isn't a single-file archive")
    versions[f"{version >> 24}.{version >> 16 & 0xFF}.{version & 0xFFFF}"] += 1
print(", ".join(f"{v} ({n} archives)" for v, n in versions.items()))
