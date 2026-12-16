"""Linux mapping and close checks on the disposable mount from mount.rs."""

import errno
import mmap
import os
from pathlib import Path
import resource
import signal
import sys


def mapped(root):
    path, alias = root / "mapped", root / "alias"
    with path.open("x+b", buffering=0) as owner:
        assert owner.write(b"A" * 8192) == 8192
        os.link(path, alias)
        with alias.open("rb", buffering=0) as reader, mmap.mmap(owner.fileno(), 8192) as pages:
            assert os.pread(reader.fileno(), 5, 0) == b"AAAAA"
            pages[:5] = b"DIRTY"
            assert os.pread(reader.fileno(), 5, 0) == b"DIRTY"
            pages.flush()  # MS_SYNC
            os.fsync(owner.fileno())
            assert os.pwrite(owner.fileno(), b"overwrite", 4094) == 9
            assert pages[4094:4103] == b"overwrite"
            with (root / "copy").open("x+b", buffering=0) as dest:
                assert dest.write(b"B" * 8192) == 8192
                with mmap.mmap(dest.fileno(), 8192) as target:
                    assert target[:] == b"B" * 8192
                    assert os.copy_file_range(reader.fileno(), dest.fileno(), 8192, 0, 0) == 8192
                    assert target[:] == pages[:]
                os.fsync(dest.fileno())
            owner.close()
            pages[8190:] = b"VM"
            assert os.pread(reader.fileno(), 2, 8190) == b"VM"


def failed(path):
    fd = os.open(path, os.O_RDWR)
    assert os.pwrite(fd, b"dirty", 0) == 5
    for operation in [os.fsync, os.fdatasync, lambda fd: os.ftruncate(fd, 0), os.close]:
        try:
            operation(fd)
        except OSError as error:
            assert error.errno == errno.EIO, error
        else:
            raise AssertionError(operation)


if sys.argv[1] == "limit":
    # Fail publication to the image without affecting writes to /dev/fuse.
    signal.signal(signal.SIGXFSZ, signal.SIG_IGN)
    resource.setrlimit(resource.RLIMIT_FSIZE, (0, 0))
    os.execv(sys.argv[2], sys.argv[2:])
else:
    {"mapped": mapped, "failed": failed}[sys.argv[1]](Path(sys.argv[2]))
