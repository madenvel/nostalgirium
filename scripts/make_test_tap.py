#!/usr/bin/env python3
"""Generate a .TAP containing an auto-running BASIC program: `10 BORDER 5`
(sets the border to cyan). Loading it with LOAD "" should run line 10.

Usage: python3 make_test_tap.py out.tap
"""
import sys

def number(n):
    # BASIC stores a number as its digits + 0x0E + 5-byte integer form.
    return bytes(str(n), "ascii") + bytes([0x0E, 0x00, 0x00, n & 0xFF, (n >> 8) & 0xFF, 0x00])

def basic_program():
    # Line 10: BORDER 5   (BORDER token = 0xE7, line ends with 0x0D)
    body = bytes([0xE7]) + number(5) + bytes([0x0D])
    line = bytes([0x00, 0x0A]) + bytes([len(body) & 0xFF, len(body) >> 8]) + body  # line# big-endian
    return line

def block(flag, data):
    b = bytes([flag]) + data
    checksum = 0
    for x in b:
        checksum ^= x
    b += bytes([checksum])
    return bytes([len(b) & 0xFF, len(b) >> 8]) + b  # 2-byte length prefix + block

def main(path):
    prog = basic_program()
    name = b"border5   "[:10].ljust(10, b" ")
    header = bytes([0x00])            # type 0 = Program
    header += name                     # 10-char name
    header += bytes([len(prog) & 0xFF, len(prog) >> 8])   # data length
    header += bytes([0x0A, 0x00])      # autostart line = 10
    header += bytes([len(prog) & 0xFF, len(prog) >> 8])   # program length (no vars)

    tap = block(0x00, header) + block(0xFF, prog)
    with open(path, "wb") as f:
        f.write(tap)
    print(f"wrote {path} ({len(tap)} bytes): '10 BORDER 5', autostart")

if __name__ == "__main__":
    main(sys.argv[1] if len(sys.argv) > 1 else "test.tap")
