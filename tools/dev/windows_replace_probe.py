"""Windows-only synthetic run-metadata publication test; no real project files are accessed."""
import ctypes as C
from ctypes import wintypes as W
from contextlib import contextmanager, nullcontext
import json
from pathlib import Path
import tempfile

k = C.WinDLL('kernel32', use_last_error=True)


def bind(name, result, *args):
    fn = getattr(k, name)
    fn.restype = result
    fn.argtypes = args
    return fn


create = bind('CreateFileW', W.HANDLE, W.LPCWSTR, W.DWORD, W.DWORD, W.LPVOID, W.DWORD, W.DWORD, W.HANDLE)
close = bind('CloseHandle', W.BOOL, W.HANDLE)
move = bind('MoveFileExW', W.BOOL, W.LPCWSTR, W.LPCWSTR, W.DWORD)
attributes = bind('SetFileAttributesW', W.BOOL, W.LPCWSTR, W.DWORD)
setinfo = bind('SetFileInformationByHandle', W.BOOL, W.HANDLE, C.c_int, W.LPVOID, W.DWORD)
read_file = bind('ReadFile', W.BOOL, W.HANDLE, W.LPVOID, W.DWORD, C.POINTER(W.DWORD), W.LPVOID)


@contextmanager
def opened(path, access, share, flags=0x80):
    handle = create(str(path), access, share, None, 3, flags, None)
    if handle == W.HANDLE(-1).value:
        raise C.WinError(C.get_last_error())
    try:
        yield handle
    finally:
        if not close(handle):
            raise C.WinError(C.get_last_error())


def extended_rename(src, dst):
    class Rename(C.Structure):
        _fields_ = [('Flags', W.DWORD), ('RootDirectory', W.HANDLE), ('Length', W.DWORD), ('Name', W.WCHAR * 1)]
    name = str(dst).encode('utf-16le')
    buf = C.create_string_buffer(max(C.sizeof(Rename), Rename.Name.offset + len(name) + 2))
    data = Rename.from_buffer(buf)
    data.Flags, data.Length = 1 | 2, len(name)
    C.memmove(C.addressof(buf) + Rename.Name.offset, name, len(name))
    with opened(src, 0x10000, 1 | 2 | 4, 0x00200000) as handle:
        ok = setinfo(handle, 22, buf, len(buf))
        return 0 if ok else C.get_last_error()


def case(parent, method, share):
    with tempfile.TemporaryDirectory(dir=parent) as tmp:
        dst, src = Path(tmp) / 'run.json', Path(tmp) / 'run.tmp'
        dst.write_bytes(b'old')
        src.write_bytes(b'new')
        guard = nullcontext(None) if share is None else opened(dst, 0x80000000, share)
        with guard as reader:
            if not attributes(str(src), 0x80):
                raise C.WinError(C.get_last_error())
            if method == 'move-write-through':
                ok = move(str(src), str(dst), 1 | 8)
                error = 0 if ok else C.get_last_error()
            else:
                error = extended_rename(src, dst)
            assert dst.read_bytes() == (b'old' if error else b'new')
            assert src.exists() == bool(error)
            if reader is not None:
                buf, count = C.create_string_buffer(3), W.DWORD()
                if not read_file(reader, buf, len(buf), C.byref(count), None):
                    raise C.WinError(C.get_last_error())
                assert count.value == 3 and buf.raw == b'old'
            return error


with tempfile.TemporaryDirectory() as parent:
    result = {method: {label: case(parent, method, share) for label, share in
                       [('no-reader', None), ('reader-share-delete', 7), ('reader-deny-delete', 3)]}
              for method in ['move-write-through', 'extended-rename']}
    print(json.dumps(result, sort_keys=True), flush=True)
    for row in result.values():
        assert row['no-reader'] == 0, row
        assert row['reader-deny-delete'] != 0, row
    assert result['move-write-through']['reader-share-delete'] == 5, result
    assert result['extended-rename']['reader-share-delete'] == 0, result
