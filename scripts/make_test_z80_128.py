#!/usr/bin/env python3
"""Generate a .Z80 v3 128K snapshot that verifies bank paging end-to-end.

Every RAM bank carries a marker byte (0xA0+bank) at offset 0x2000. The
embedded program pages each bank in turn at 0xC000 via port 0x7FFD and
compares the marker; it then sets the border GREEN (4) if all eight banks
matched, RED (2) otherwise. Check `--loadtest out.z80` reports border 4.

Usage: python3 make_test_z80_128.py out.z80
"""
import sys

prog = bytes([
    0x01, 0xFD, 0x7F,  # LD BC,0x7FFD
    0x16, 0x00,        # LD D,0            ; bank
    0x1E, 0xA0,        # LD E,0xA0         ; expected marker
    # loop:
    0x7A,              # LD A,D
    0xED, 0x79,        # OUT (C),A         ; page bank D at 0xC000
    0x3A, 0x00, 0xE0,  # LD A,(0xE000)     ; marker at bank offset 0x2000
    0xBB,              # CP E
    0x20, 0x10,        # JR NZ,fail
    0x1C,              # INC E
    0x14,              # INC D
    0x7A,              # LD A,D
    0xFE, 0x08,        # CP 8
    0x20, 0xF0,        # JR NZ,loop
    0xAF,              # XOR A
    0xED, 0x79,        # OUT (C),A         ; bank 0 back
    0x3E, 0x04,        # LD A,4
    0xD3, 0xFE,        # OUT (0xFE),A      ; green border = PASS
    0x18, 0xFE,        # JR $
    # fail:
    0xAF,              # XOR A
    0xED, 0x79,        # OUT (C),A
    0x3E, 0x02,        # LD A,2
    0xD3, 0xFE,        # OUT (0xFE),A      ; red border = FAIL
    0x18, 0xFE,        # JR $
])

def bank_data(bank):
    data = bytearray(0x4000)
    data[0x2000] = 0xA0 + bank
    if bank == 2:                       # bank 2 sits at 0x8000: the program
        data[:len(prog)] = prog
    return bytes(data)

def main(path):
    hdr = bytearray(86)                 # 30 base + 2 length + 54 extension
    hdr[9] = 0xFF                       # SP = 0xFF00 (unused)
    hdr[10] = 0x3F                      # I
    hdr[12] = 7 << 1                    # border white
    hdr[29] = 0x01                      # IM 1; IFF (27,28) = 0
    hdr[30] = 54                        # v3 extension length
    hdr[32] = 0x00; hdr[33] = 0x80      # PC = 0x8000
    hdr[34] = 4                         # hardware: 128K (v3)
    hdr[35] = 0x00                      # port 0x7FFD: bank 0, ROM 0
    # 38 = AY selected reg, 39..54 = AY registers — all 0

    out = bytearray(hdr)
    for page in range(3, 11):           # pages 3..10 = banks 0..7
        out += bytes([0xFF, 0xFF, page])  # length 0xFFFF = uncompressed
        out += bank_data(page - 3)

    with open(path, "wb") as f:
        f.write(bytes(out))
    print(f"wrote {path} ({len(out)} bytes): 128K bank check, autorun")

if __name__ == "__main__":
    main(sys.argv[1] if len(sys.argv) > 1 else "test128.z80")
