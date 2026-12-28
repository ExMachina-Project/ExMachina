"""File publication shared by the isolated connection reference fixtures."""

import os
from pathlib import Path
from uuid import uuid4


if os.name == "nt":
    import ctypes
    from ctypes import wintypes

    _kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    _move_file = _kernel32.MoveFileExW
    _move_file.argtypes = (wintypes.LPCWSTR, wintypes.LPCWSTR, wintypes.DWORD)
    _move_file.restype = wintypes.BOOL
    _MOVEFILE_REPLACE_EXISTING = 0x1
    _MOVEFILE_WRITE_THROUGH = 0x8


def _publish(temporary: Path, target: Path) -> None:
    if os.name == "nt":
        flags = _MOVEFILE_REPLACE_EXISTING | _MOVEFILE_WRITE_THROUGH
        if not _move_file(str(temporary), str(target), flags):
            raise ctypes.WinError(ctypes.get_last_error())
        return

    os.replace(temporary, target)
    directory = os.open(target.parent, os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fsync(directory)
    finally:
        os.close(directory)


def write_atomic(target: Path, data: bytes) -> None:
    """Flush data before replacing a file in its own directory, or raise on failure."""
    temporary = target.with_name(f".{uuid4()}.tmp")
    output = temporary.open("xb")
    try:
        with output:
            output.write(data)
            output.flush()
            os.fsync(output.fileno())
        _publish(temporary, target)
    finally:
        temporary.unlink(missing_ok=True)
