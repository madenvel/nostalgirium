#!/usr/bin/env python3
"""Generate a synthetic 48K .SNA snapshot for testing the loader.

The embedded program sets a red border, fills the pixel area with a stripe
pattern and the attributes with bright-white-on-black, then loops forever.

Usage: python3 make_test_sna.py out.sna
"""
import sys

prog = bytes([
    0x3E, 0x02,        # LD A,2
    0xD3, 0xFE,        # OUT (0xFE),A      ; red border
    0x21, 0x00, 0x40,  # LD HL,0x4000      ; pixel area
    0x11, 0x01, 0x40,  # LD DE,0x4001
    0x01, 0xFF, 0x17,  # LD BC,0x17FF
    0x36, 0xAA,        # LD (HL),0xAA
    0xED, 0xB0,        # LDIR              ; fill pixels
    0x21, 0x00, 0x58,  # LD HL,0x5800      ; attributes
    0x11, 0x01, 0x58,  # LD DE,0x5801
    0x01, 0xFF, 0x02,  # LD BC,0x02FF
    0x36, 0x47,        # LD (HL),0x47      ; bright white ink, black paper
    0xED, 0xB0,        # LDIR              ; fill attributes
    0x18, 0xFE,        # JR $              ; loop
])

def main(path):
    ram = bytearray(0xC000)               # maps 0x4000..0xFFFF
    org = 0x8000
    ram[org - 0x4000: org - 0x4000 + len(prog)] = prog
    sp = 0x7FFE
    ram[sp - 0x4000] = org & 0xFF          # PC lo on the stack
    ram[sp - 0x4000 + 1] = org >> 8        # PC hi

    hdr = bytearray(27)
    hdr[0] = 0x3F                          # I
    hdr[23] = sp & 0xFF; hdr[24] = sp >> 8 # SP
    hdr[25] = 1                            # IM 1
    hdr[26] = 2                            # border red
    # hdr[19] IFF2 left 0 (interrupts disabled)

    with open(path, "wb") as f:
        f.write(bytes(hdr) + bytes(ram))
    print(f"wrote {path} ({27 + len(ram)} bytes)")

if __name__ == "__main__":
    main(sys.argv[1] if len(sys.argv) > 1 else "test.sna")
