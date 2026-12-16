"""Run only on the private writable mount supplied by tests/write.rs."""

import mmap
import os
from pathlib import Path
import subprocess
import sys

root = Path(sys.argv[1])
source = root / "mapped"
alias = root / "alias"
copy = root / "copy"
expected = bytearray(b"\x55" * (256 << 10))
with source.open("x+b", buffering=0) as owner:
    assert owner.write(expected) == len(expected)
    os.fsync(owner.fileno())
    os.link(source, alias)
    with mmap.mmap(owner.fileno(), len(expected), access=mmap.ACCESS_WRITE) as pages:
        with alias.open("r+b", buffering=0) as other:
            assert pages[:] == expected
            pages[65534:65540] = expected[65534:65540] = b"mapped"
            assert os.pread(other.fileno(), 6, 65534) == b"mapped"
            assert os.pwrite(other.fileno(), b"writer", 131070) == 6
            expected[131070:131076] = b"writer"
            assert pages[:] == expected
            subprocess.run([sys.argv[2], source, copy], check=True)
            assert copy.read_bytes() == expected
            pages.flush()
            os.fsync(other.fileno())
        assert pages[:] == expected
    os.fsync(owner.fileno())
with copy.open("r+b", buffering=0) as copied:
    os.fsync(copied.fileno())
