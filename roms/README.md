# ROMs

nostalgirium needs the **ZX Spectrum 48K ROM** (16384 bytes) to boot, and
optionally the **128K ROM** (32768 bytes) to run 128K software. They are
**not included** in this repository because they are copyright Amstrad plc.

Amstrad has kindly given permission for the Spectrum ROMs to be redistributed
for use with emulators, but to keep this repo unambiguously clean it ships
without them — you supply them yourself.

## Get the ROMs

Both ship with essentially every Spectrum emulator (Fuse, ZEsarUX, …) and are
widely available online, e.g. the Fuse emulator's ROM set.

**`roms/48.rom`** — the 48K BASIC ROM, required:

```
size:  16384 bytes
sha1:  5ea7c2b824672e914525d1d5c419d71b84a426a2
md5:   4c42a2f075212361c3117015b107ff68
```

Verify what you downloaded:

```bash
sha1sum roms/48.rom   # -> 5ea7c2b824672e914525d1d5c419d71b84a426a2
```

**`roms/128.rom`** — optional, 32768 bytes: the 128 editor/menu ROM (ROM 0)
followed by the 128's 48K BASIC ROM (ROM 1). Some distributions ship the two
16 KiB halves separately (e.g. `128-0.rom` + `128-1.rom`); concatenate them:

```bash
cat 128-0.rom 128-1.rom > roms/128.rom
```

## Where nostalgirium looks

At startup it searches, in order:

1. `$NOSTALGIRIUM_ROM` / `$NOSTALGIRIUM_ROM128` (paths to the images)
2. `roms/48.rom` / `roms/128.rom` relative to the working directory
3. the same, next to the executable

Without a 48K ROM it prints instructions and exits; the 128K ROM is only
required when 128K mode is requested (or a 128K snapshot is loaded).
