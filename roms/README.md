# ROM

nostalgirium needs the **ZX Spectrum 48K ROM** (16384 bytes) to boot. It is
**not included** in this repository because it is copyright Amstrad plc.

Amstrad has kindly given permission for the Spectrum ROMs to be redistributed
for use with emulators, but to keep this repo unambiguously clean it ships
without one — you supply it yourself.

## Get the ROM

Place a 16 KiB image here as `roms/48.rom`. It ships with essentially every
Spectrum emulator (Fuse, ZEsarUX, …) and is widely available online, e.g. the
Fuse emulator's ROM set. The canonical file:

```
size:  16384 bytes
sha1:  5ea7c2b824672e914525d1d5c419d71b84a426a2
md5:   4c42a2f075212361c3117015b107ff68
```

Verify what you downloaded:

```bash
sha1sum roms/48.rom   # -> 5ea7c2b824672e914525d1d5c419d71b84a426a2
```

## Where nostalgirium looks

At startup it searches, in order:

1. `$NOSTALGIRIUM_ROM` (a path to a 16 KiB image)
2. `roms/48.rom` relative to the working directory
3. `roms/48.rom` next to the executable

If none is found it prints instructions and exits.
