#!/usr/bin/env python3
"""Generate a .Z80 v1 (RLE-compressed) snapshot with a pre-filled striped
screen, red border, and a JR-self loop at 0x8000 — to exercise the .Z80
loader and its decompressor.

Usage: python3 make_test_z80.py out.z80
"""
import sys

def compress(data):
    """ZX .Z80 v1 RLE: runs >=5 (or >=2 for 0xED) -> ED ED count value."""
    out = bytearray()
    i, n = 0, len(data)
    while i < n:
        b = data[i]
        run = 1
        while i + run < n and data[i + run] == b and run < 255:
            run += 1
        if b == 0xED:
            if run >= 2:
                out += bytes([0xED, 0xED, run, b]); i += run
            else:
                out.append(0xED); i += 1
                if i < n:                    # emit next byte literally
                    out.append(data[i]); i += 1
        else:
            if run >= 5:
                out += bytes([0xED, 0xED, run, b]); i += run
            else:
                out += bytes([b] * run); i += run
    out += bytes([0x00, 0xED, 0xED, 0x00])   # v1 end marker
    return bytes(out)

def main(path):
    ram = bytearray(0xC000)                   # 0x4000..0xFFFF
    ram[0x0000:0x1800] = bytes([0xAA]) * 0x1800   # pixels: stripes
    ram[0x1800:0x1B00] = bytes([0x47]) * 0x0300   # attrs: bright white on black
    ram[0x8000 - 0x4000:0x8000 - 0x4000 + 2] = bytes([0x18, 0xFE])  # JR $

    hdr = bytearray(30)
    # A,F,BC,HL left 0
    hdr[6] = 0x00; hdr[7] = 0x80              # PC = 0x8000 (v1)
    hdr[8] = 0x00; hdr[9] = 0xFF              # SP = 0xFF00
    hdr[10] = 0x3F                            # I
    # byte12: bit5 = compressed, bits1-3 = border (2 = red)
    hdr[12] = 0x20 | (2 << 1)
    hdr[29] = 0x01                            # IM 1
    # IFF1/IFF2 (27,28) = 0 -> interrupts off, JR loop just spins

    with open(path, "wb") as f:
        f.write(bytes(hdr) + compress(ram))
    print(f"wrote {path}")

if __name__ == "__main__":
    main(sys.argv[1] if len(sys.argv) > 1 else "test.z80")
