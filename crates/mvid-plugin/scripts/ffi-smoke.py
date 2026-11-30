#!/usr/bin/env python3
"""Load a built mvid-plugin library through its real C ABI and drive it like
Mumble does, with a fake MumbleAPI_v_1_2_x table implemented in Python.

Checks: struct returns (MumbleStringWrapper / mumble_version_t), API table
registration, init on an already synchronized connection (Hello sent, plain-text
log line posted, discovery file written), onReceiveData filtering, freeMemory
accounting and shutdown time.

Usage: ffi-smoke.py <path to libmvid_plugin.dylib|.so|.dll>
  On Apple Silicon, test the x86_64 slice under Rosetta with:
  arch -x86_64 /usr/bin/python3 ffi-smoke.py dist/libmvid_plugin.dylib
Nothing is installed; no network access. Uses a throw-away IPC socket name.
"""
import ctypes as C
import glob
import os
import platform
import shutil
import sys
import tempfile
import time

lib_path = sys.argv[1]
os.environ["USER"] = f"ffismoke{os.getpid()}"
# Keep the discovery file (see src/discovery.rs) out of the real home.
fake_home = tempfile.mkdtemp(prefix="mvid-ffi-smoke-")
for var in ("HOME", "XDG_RUNTIME_DIR", "LOCALAPPDATA"):
    os.environ[var] = fake_home
os.environ.setdefault("MVID_LOG_FILE", os.path.join(os.environ.get("TMPDIR", "/tmp"), "mvid-ffi-smoke.log"))
lib = C.CDLL(lib_path)


class Version(C.Structure):
    _fields_ = [("major", C.c_int32), ("minor", C.c_int32), ("patch", C.c_int32)]


class StringWrapper(C.Structure):
    _fields_ = [("data", C.c_void_p), ("size", C.c_size_t), ("needsReleasing", C.c_bool)]


E = C.c_int  # mumble_error_t
OK, NOT_FOUND = 0, 1

# Function pointer types, in header order (38 entries).
FIELDS = [
    ("freeMemory", C.CFUNCTYPE(E, C.c_uint32, C.c_void_p)),
    ("getActiveServerConnection", C.CFUNCTYPE(E, C.c_uint32, C.POINTER(C.c_int32))),
    ("isConnectionSynchronized", C.CFUNCTYPE(E, C.c_uint32, C.c_int32, C.POINTER(C.c_bool))),
    ("getLocalUserID", C.CFUNCTYPE(E, C.c_uint32, C.c_int32, C.POINTER(C.c_uint32))),
    ("getUserName", C.CFUNCTYPE(E, C.c_uint32, C.c_int32, C.c_uint32, C.POINTER(C.c_void_p))),
    ("getChannelName", C.CFUNCTYPE(E, C.c_uint32, C.c_int32, C.c_int32, C.POINTER(C.c_void_p))),
    ("getAllUsers", C.c_void_p),
    ("getAllChannels", C.c_void_p),
    ("getChannelOfUser", C.CFUNCTYPE(E, C.c_uint32, C.c_int32, C.c_uint32, C.POINTER(C.c_int32))),
    ("getUsersInChannel", C.CFUNCTYPE(E, C.c_uint32, C.c_int32, C.c_int32,
                                      C.POINTER(C.c_void_p), C.POINTER(C.c_size_t))),
    ("getLocalUserTransmissionMode", C.c_void_p),
    ("isUserLocallyMuted", C.c_void_p),
    ("isLocalUserMuted", C.c_void_p),
    ("isLocalUserDeafened", C.c_void_p),
    ("getUserHash", C.CFUNCTYPE(E, C.c_uint32, C.c_int32, C.c_uint32, C.POINTER(C.c_void_p))),
    ("getServerHash", C.CFUNCTYPE(E, C.c_uint32, C.c_int32, C.POINTER(C.c_void_p))),
    ("getUserComment", C.c_void_p),
    ("getChannelDescription", C.CFUNCTYPE(E, C.c_uint32, C.c_int32, C.c_int32, C.POINTER(C.c_void_p))),
] + [(n, C.c_void_p) for n in [
    "requestLocalUserTransmissionMode", "requestUserMove", "requestMicrophoneActivationOvewrite",
    "requestLocalMute", "requestLocalUserMute", "requestLocalUserDeaf", "requestSetLocalUserComment",
    "findUserByName", "findChannelByName", "getMumbleSetting_bool", "getMumbleSetting_int",
    "getMumbleSetting_double", "getMumbleSetting_string", "setMumbleSetting_bool",
    "setMumbleSetting_int", "setMumbleSetting_double", "setMumbleSetting_string"]] + [
    ("sendData", C.CFUNCTYPE(E, C.c_uint32, C.c_int32, C.POINTER(C.c_uint32), C.c_size_t,
                             C.POINTER(C.c_uint8), C.c_size_t, C.c_char_p)),
    ("log", C.CFUNCTYPE(E, C.c_uint32, C.c_char_p)),
    ("playSample", C.c_void_p),
]
assert len(FIELDS) == 38


class Api(C.Structure):
    _fields_ = FIELDS


allocs = {}
sent = []
logs = []
USERS = {1: (b"alice", b"a" * 40), 2: (b"bob", b"b" * 40)}


def alloc_str(s, out):
    buf = C.create_string_buffer(s)
    allocs[C.addressof(buf)] = buf
    out[0] = C.addressof(buf)
    return OK


def free_memory(_id, p):
    return OK if allocs.pop(p, None) is not None else NOT_FOUND


def active(_id, out):
    out[0] = 1
    return OK


def synced(_id, _c, out):
    out[0] = True
    return OK


def local_id(_id, _c, out):
    out[0] = 1
    return OK


def user_name(_id, _c, u, out):
    return alloc_str(USERS[u][0], out) if u in USERS else 3


def user_hash(_id, _c, u, out):
    return alloc_str(USERS[u][1], out) if u in USERS else 3


def channel_name(_id, _c, _ch, out):
    return alloc_str(b"Root", out)


def channel_of(_id, _c, _u, out):
    out[0] = 0
    return OK


def users_in(_id, _c, _ch, out, count):
    arr = (C.c_uint32 * 2)(1, 2)
    allocs[C.addressof(arr)] = arr
    out[0] = C.addressof(arr)
    count[0] = 2
    return OK


def server_hash(_id, _c, out):
    return alloc_str(b"serverhash", out)


def description(_id, _c, _ch, out):
    return alloc_str(b"mvid:v1;h=" + b"c" * 40, out)


def send_data(_id, _c, users, n, data, length, data_id):
    sent.append((data_id.decode(), [users[i] for i in range(n)], length))
    return OK


def log(_id, msg):
    logs.append(msg.decode())
    return OK


impl = dict(freeMemory=free_memory, getActiveServerConnection=active, isConnectionSynchronized=synced,
            getLocalUserID=local_id, getUserName=user_name, getChannelName=channel_name,
            getChannelOfUser=channel_of, getUsersInChannel=users_in, getUserHash=user_hash,
            getServerHash=server_hash, getChannelDescription=description, sendData=send_data, log=log)
api = Api()
keep = []
for name, ty in FIELDS:
    if name in impl:
        f = ty(impl[name])
        keep.append(f)
        setattr(api, name, f)

lib.mumble_getName.restype = StringWrapper
lib.mumble_getDescription.restype = StringWrapper
lib.mumble_getAPIVersion.restype = Version
lib.mumble_getVersion.restype = Version
lib.mumble_getPluginFunctionsVersion.restype = Version
lib.mumble_init.restype = C.c_int
lib.mumble_init.argtypes = [C.c_uint32]
lib.mumble_getFeatures.restype = C.c_uint32
lib.mumble_onReceiveData.restype = C.c_bool
lib.mumble_onReceiveData.argtypes = [C.c_int32, C.c_uint32, C.c_char_p, C.c_size_t, C.c_char_p]
lib.mumble_registerAPIFunctions.argtypes = [C.c_void_p]
lib.mumble_setMumbleInfo.argtypes = [Version, Version, Version]


def check(cond, what):
    print(("ok   " if cond else "FAIL ") + what)
    if not cond:
        sys.exit(1)


print(f"python arch: {platform.machine()}  lib: {lib_path}")
lib.mumble_setMumbleInfo(Version(1, 5, 857), Version(1, 2, 0), Version(1, 0, 0))
name = lib.mumble_getName()
check(C.string_at(name.data, name.size) == b"mvid" and not name.needsReleasing, "getName struct return")
v = lib.mumble_getAPIVersion()
check((v.major, v.minor, v.patch) == (1, 2, 0), "getAPIVersion == 1.2.0")
fv = lib.mumble_getPluginFunctionsVersion()
check((fv.major, fv.minor, fv.patch) == (1, 1, 0), "getPluginFunctionsVersion == 1.1.0")
check(lib.mumble_getFeatures() == 0, "getFeatures == NONE")
lib.mumble_registerAPIFunctions(C.addressof(api))
check(lib.mumble_init(7) == 0, "init returns OK")

deadline = time.time() + 3
while time.time() < deadline and not (any(s[0] == "mvid/hello" for s in sent) and logs):
    time.sleep(0.02)  # releases the GIL so worker-thread API calls can run
check(any(s[0] == "mvid/hello" and s[1] == [2] for s in sent), "Hello sent to bob after init-on-synced")
check(any("Start the mvid app" in line for line in logs), "ready log line posted")
check(all("<" not in line and "token" not in line for line in logs), "log lines are plain text, no token")
disc = glob.glob(os.path.join(fake_home, "**", "*.url"), recursive=True)
check(len(disc) == 1 and "token=" in open(disc[0]).read(), "discovery file written")

check(not lib.mumble_onReceiveData(1, 2, b"x", 1, b"other/x"), "foreign dataID not claimed")
check(lib.mumble_onReceiveData(1, 2, b"\x01\x00garbage", 9, b"mvid/hello"), "mvid/ dataID claimed")

t = time.time()
lib.mumble_shutdown()
dt = time.time() - t
check(dt < 1.0, f"shutdown took {dt * 1000:.0f} ms (< 1 s)")
check(not os.path.exists(disc[0]), "discovery file removed at shutdown")
time.sleep(0.1)
check(not allocs, f"all API allocations freed ({len(allocs)} left)")
# Re-enable on the same loaded library (Mumble does this on toggle).
check(lib.mumble_init(7) == 0, "re-init after shutdown")
time.sleep(0.2)
lib.mumble_shutdown()
shutil.rmtree(fake_home, ignore_errors=True)
print("all good")
