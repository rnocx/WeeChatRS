"""Interoperate with an independently built Irkki signalproto shim.

Usage: python3 interop_reference.py <protocol_probe executable> <shim shared library>
The shim must export sg_* from Irkki's internal/signalproto/shim.{c,h}, linked
against libsignal v0.109.1. No source or prebuilt libraries are downloaded here.
"""
import base64
import ctypes as c
import json
import re
import subprocess
import sys
import tempfile
import time

lib = c.CDLL(sys.argv[2])
ptr, size, integer = c.c_void_p, c.c_size_t, c.c_int
lib.sg_new.restype = ptr
lib.sg_free.argtypes = [ptr]
lib.sg_free_bytes.argtypes = [ptr]
lib.sg_error.restype = c.c_char_p
lib.sg_make_bundle.argtypes = [ptr, c.c_uint64, c.POINTER(ptr), c.POINTER(size)]
lib.sg_process_bundle.argtypes = [ptr, c.c_char_p, ptr, size, c.c_uint64]
lib.sg_encrypt.argtypes = [ptr, c.c_char_p, ptr, size, c.c_uint64, c.POINTER(ptr), c.POINTER(size), c.POINTER(integer)]
lib.sg_decrypt.argtypes = [ptr, c.c_char_p, integer, ptr, size, c.POINTER(ptr), c.POINTER(size)]
lib.sg_safety_number.argtypes = [ptr, c.c_char_p, c.POINTER(ptr)]


def checked(rc):
    assert rc == 0, lib.sg_error()


def take(out, length):
    data = c.string_at(out, length)
    lib.sg_free_bytes(out)
    return data


def bundle(ctx):
    out, length = ptr(), size()
    checked(lib.sg_make_bundle(ctx, int(time.time() * 1000), c.byref(out), c.byref(length)))
    return take(out, length.value)


def encrypt(ctx, text):
    out, length, kind = ptr(), size(), integer()
    checked(lib.sg_encrypt(ctx, b"alice", text, len(text), int(time.time() * 1000), c.byref(out), c.byref(length), c.byref(kind)))
    return (b"F" if kind.value == 3 else b"M") + base64.b64encode(take(out, length.value))


def decrypt(ctx, body):
    raw = base64.b64decode(body[1:])
    out, length = ptr(), size()
    checked(lib.sg_decrypt(ctx, b"alice", 3 if body[:1] == b"F" else 2, raw, len(raw), c.byref(out), c.byref(length)))
    return take(out, length.value)


def assembled(events):
    frames = [e["Wire"]["text"] for e in events if "Wire" in e]
    frames.sort(key=lambda f: int(f.split("|", 4)[2]))
    return "".join(f.split("|", 4)[4] for f in frames).encode()


def run(reference_requests):
    ctx = lib.sg_new()
    assert ctx
    with tempfile.TemporaryDirectory() as root:
        proc = subprocess.Popen([sys.argv[1], root + "/alice", "alice"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)

        def request(op, text=""):
            proc.stdin.write(json.dumps({"op": op, "peer": "bob", "text": text}) + "\n")
            proc.stdin.flush()
            result = json.loads(proc.stdout.readline())
            assert "Ok" in result, result
            return result["Ok"]

        def receive(body):
            text = body.decode()
            chunks = [text[i:i + 250] for i in range(0, len(text), 250)]
            out = []
            for i, chunk in enumerate(chunks):
                out += request("receive", f"?SIG1|abcdef|{i + 1}|{len(chunks)}|{chunk}")
            return out

        try:
            if reference_requests:
                # Reference receives this client's bundle, then sends a libsignal hello.
                offered = assembled(receive(b"Q"))
                assert offered[:1] == b"B"
                raw = base64.b64decode(offered[1:])
                checked(lib.sg_process_bundle(ctx, b"alice", raw, len(raw), int(time.time() * 1000)))
                ack = assembled(receive(encrypt(ctx, b"\x01")))
                assert decrypt(ctx, ack) == b"\x03"
            else:
                # This client receives the reference's independently encoded bundle.
                assert assembled(request("start", "signal")) == b"Q"
                hello = assembled(receive(b"B" + base64.b64encode(bundle(ctx))))
                assert decrypt(ctx, hello) == b"\x01"
                receive(encrypt(ctx, b"\x03"))
            status = request("status")
            number = next(re.search(r"Safety number: ([\d ]+)\.", e["Notice"]).group(1).replace(" ", "") for e in status if "Notice" in e and "Safety number:" in e["Notice"])
            out = ptr()
            checked(lib.sg_safety_number(ctx, b"alice", c.byref(out)))
            reference_number = c.string_at(out).decode()
            lib.sg_free_bytes(out)
            assert number == reference_number
            request("trust")
            assert decrypt(ctx, assembled(request("send", "hello reference"))) == b"\x02hello reference"
            result = receive(encrypt(ctx, b"\x02hello Rust"))
            assert any(e.get("Plain") == {"text": "hello Rust", "encrypted": True} for e in result), result
        finally:
            proc.stdin.close()
            proc.wait(timeout=10)
            lib.sg_free(ctx)


run(False)
run(True)
print("PASS: ?SIG1 handshakes in both roles, matching safety numbers, bidirectional encrypted chat")
