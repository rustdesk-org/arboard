"""Logs every clipboard change (WM_CLIPBOARDUPDATE) as one JSON line: wall time, sequence number,
owner process and window class, and the formats on the clipboard. It never opens the clipboard,
so it does not compete with the writer or with RustDesk. Runs until killed.

  python cbmon.py <out.jsonl>
"""
import ctypes
import ctypes.wintypes as wt
import json
import sys
import time

u32 = ctypes.WinDLL("user32", use_last_error=True)
k32 = ctypes.WinDLL("kernel32", use_last_error=True)

LRESULT = ctypes.c_ssize_t
WNDPROC = ctypes.WINFUNCTYPE(LRESULT, wt.HWND, wt.UINT, wt.WPARAM, wt.LPARAM)


class WNDCLASSW(ctypes.Structure):
    _fields_ = [("style", wt.UINT), ("lpfnWndProc", WNDPROC), ("cbClsExtra", ctypes.c_int),
                ("cbWndExtra", ctypes.c_int), ("hInstance", wt.HINSTANCE), ("hIcon", wt.HICON),
                ("hCursor", wt.HANDLE), ("hbrBackground", wt.HBRUSH), ("lpszMenuName", wt.LPCWSTR),
                ("lpszClassName", wt.LPCWSTR)]


u32.DefWindowProcW.restype = LRESULT
u32.DefWindowProcW.argtypes = [wt.HWND, wt.UINT, wt.WPARAM, wt.LPARAM]
u32.CreateWindowExW.restype = wt.HWND
u32.CreateWindowExW.argtypes = [wt.DWORD, wt.LPCWSTR, wt.LPCWSTR, wt.DWORD, ctypes.c_int, ctypes.c_int,
                                ctypes.c_int, ctypes.c_int, wt.HWND, wt.HMENU, wt.HINSTANCE, wt.LPVOID]
u32.GetClipboardOwner.restype = wt.HWND
u32.GetClipboardSequenceNumber.restype = wt.DWORD
u32.GetUpdatedClipboardFormats.argtypes = [ctypes.POINTER(wt.UINT), wt.UINT, ctypes.POINTER(wt.UINT)]
u32.GetClipboardFormatNameW.argtypes = [wt.UINT, wt.LPWSTR, ctypes.c_int]
u32.GetClassNameW.argtypes = [wt.HWND, wt.LPWSTR, ctypes.c_int]
u32.GetWindowThreadProcessId.argtypes = [wt.HWND, ctypes.POINTER(wt.DWORD)]
k32.OpenProcess.restype = wt.HANDLE
k32.QueryFullProcessImageNameW.argtypes = [wt.HANDLE, wt.DWORD, wt.LPWSTR, ctypes.POINTER(wt.DWORD)]

STD = {1: "CF_TEXT", 2: "CF_BITMAP", 7: "CF_OEMTEXT", 8: "CF_DIB", 13: "CF_UNICODETEXT", 16: "CF_LOCALE",
       17: "CF_DIBV5", 3: "CF_METAFILEPICT", 14: "CF_ENHMETAFILE", 9: "CF_PALETTE"}
WM_CLIPBOARDUPDATE = 0x031D
out = open(sys.argv[1], "a", buffering=1, encoding="utf-8")


def fmt_name(f):
    if f in STD:
        return STD[f]
    buf = ctypes.create_unicode_buffer(256)
    return buf.value if u32.GetClipboardFormatNameW(f, buf, 256) else str(f)


def owner():
    hwnd = u32.GetClipboardOwner()
    if not hwnd:
        return None, None, None
    cls = ctypes.create_unicode_buffer(256)
    u32.GetClassNameW(hwnd, cls, 256)
    pid = wt.DWORD()
    u32.GetWindowThreadProcessId(hwnd, ctypes.byref(pid))
    name = str(pid.value)
    h = k32.OpenProcess(0x1000, False, pid.value)
    if h:
        buf = ctypes.create_unicode_buffer(1024)
        n = wt.DWORD(1024)
        if k32.QueryFullProcessImageNameW(h, 0, buf, ctypes.byref(n)):
            name = buf.value.rsplit("\\", 1)[-1]
        k32.CloseHandle(h)
    return name, cls.value, pid.value


@WNDPROC
def proc(hwnd, msg, wp, lp):
    if msg == WM_CLIPBOARDUPDATE:
        arr = (wt.UINT * 64)()
        n = wt.UINT()
        u32.GetUpdatedClipboardFormats(arr, 64, ctypes.byref(n))
        proc_name, cls, pid = owner()
        out.write(json.dumps({"t": time.time(), "seq": u32.GetClipboardSequenceNumber(), "owner": proc_name,
                              "owner_pid": pid, "owner_class": cls,
                              "formats": [fmt_name(arr[i]) for i in range(n.value)]}) + "\n")
        return 0
    return u32.DefWindowProcW(hwnd, msg, wp, lp)


wc = WNDCLASSW(lpfnWndProc=proc, lpszClassName="e2e_cbmon")
if not u32.RegisterClassW(ctypes.byref(wc)):
    raise ctypes.WinError(ctypes.get_last_error())
hwnd = u32.CreateWindowExW(0, "e2e_cbmon", None, 0, 0, 0, 0, 0, wt.HWND(-3), None, None, None)
if not hwnd or not u32.AddClipboardFormatListener(hwnd):
    raise ctypes.WinError(ctypes.get_last_error())
out.write(json.dumps({"t": time.time(), "started": True}) + "\n")
msg = wt.MSG()
while u32.GetMessageW(ctypes.byref(msg), None, 0, 0) > 0:
    u32.TranslateMessage(ctypes.byref(msg))
    u32.DispatchMessageW(ctypes.byref(msg))
