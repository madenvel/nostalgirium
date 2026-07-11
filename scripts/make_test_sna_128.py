#!/usr/bin/env python3
"""Generate a 128K .SNA snapshot (131103 bytes) that verifies bank paging.

Same check as make_test_z80_128.py: every bank carries marker 0xA0+bank at
offset 0x2000, the program pages each in turn and compares, then sets the
border GREEN (4) on success or RED (2) on failure.

Usage: python3 make_test_sna_128.py out.sna
"""
import sys
from make_test_z80_128 import bank_data

def main(path):
    hdr = bytearray(27)
    hdr[0] = 0x3F                          # I
    hdr[23] = 0xFE; hdr[24] = 0x7F         # SP (not used for the 128K PC)
    hdr[25] = 1                            # IM 1
    hdr[26] = 7                            # border white
    # hdr[19] IFF2 left 0 (interrupts disabled)

    out = bytearray(hdr)
    # Banks 5, 2 and the one paged at 0xC000 (paging byte 0 -> bank 0).
    out += bank_data(5) + bank_data(2) + bank_data(0)
    out += bytes([0x00, 0x80])             # PC = 0x8000
    out += bytes([0x00])                   # port 0x7FFD: bank 0, ROM 0
    out += bytes([0x00])                   # TR-DOS not paged
    for bank in (1, 3, 4, 6, 7):           # the rest, ascending
        out += bank_data(bank)

    with open(path, "wb") as f:
        f.write(bytes(out))
    print(f"wrote {path} ({len(out)} bytes): 128K bank check via SNA")

if __name__ == "__main__":
    main(sys.argv[1] if len(sys.argv) > 1 else "test128.sna")
