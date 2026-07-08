//! nostalgirium — a ZX Spectrum 48K emulator backend.
//!
//! Runs the Z80 + ULA in real time (~50.08 Hz) on a dedicated thread and
//! streams palette-indexed video frames + beeper audio to browser clients
//! over a single WebSocket connection, receiving keyboard input the same way.
//!
//! Usage:
//!   nostalgirium [BIND_ADDR]         default 127.0.0.1:8080
//!   nostalgirium --selftest [FRAMES] run headless, dump the screen as ASCII

mod machine;
mod ws;
mod z80;

use machine::{Spectrum, HEIGHT, PALETTE, WIDTH};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

/// Load the 48 KiB ZX Spectrum 48K ROM at runtime (it is not bundled — see
/// `roms/README.md`). Search order: `$NOSTALGIRIUM_ROM`, then `roms/48.rom`
/// relative to the current directory, then relative to the executable.
fn load_rom() -> Vec<u8> {
    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    if let Ok(path) = std::env::var("NOSTALGIRIUM_ROM") {
        candidates.push(path.into());
    }
    candidates.push("roms/48.rom".into());
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("roms/48.rom"));
            // Also check up from target/release/ during `cargo run`.
            candidates.push(dir.join("../../roms/48.rom"));
        }
    }

    for path in &candidates {
        match std::fs::read(path) {
            Ok(bytes) if bytes.len() == 16384 => {
                eprintln!("[rom] loaded {} ({} bytes)", path.display(), bytes.len());
                return bytes;
            }
            Ok(bytes) => eprintln!("[rom] {} is {} bytes, expected 16384", path.display(), bytes.len()),
            Err(_) => {}
        }
    }

    eprintln!("[rom] no 48K ROM found. Place the 16 KiB image at roms/48.rom");
    eprintln!("       or set NOSTALGIRIUM_ROM=/path/to/48.rom  (see roms/README.md).");
    std::process::exit(1);
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let rom = load_rom();

    if args.iter().any(|a| a == "--keytest") {
        keytest(&rom);
        return;
    }

    // Headless snapshot test: --loadtest <file.sna|file.z80>
    if let Some(i) = args.iter().position(|a| a == "--loadtest" || a == "--snatest") {
        let path = args.get(i + 1).expect("--loadtest needs a path");
        let data = std::fs::read(path).expect("read file");
        let mut spec = Spectrum::new(&rom);
        for _ in 0..50 {
            spec.run_frame();
        }
        let res = if path.to_lowercase().ends_with(".z80") {
            spec.load_z80(&data)
        } else {
            spec.load_sna(&data)
        };
        if let Err(e) = res {
            println!("load error: {}", e);
            return;
        }
        println!("snapshot loaded ok");
        let frames: u64 = args.get(i + 2).and_then(|s| s.parse().ok()).unwrap_or(10);
        for _ in 0..frames {
            spec.run_frame();
        }
        println!("after {} frames, pc={:04X} sp={:04X}", frames, spec.cpu.pc, spec.cpu.sp);
        print_screen(&spec.snapshot());
        let mut hist = [0u32; 16];
        for &p in &spec.snapshot() {
            hist[p as usize] += 1;
        }
        println!("palette histogram: {:?}", hist);
        println!("I/O ports read (low byte -> count):");
        for (port, count) in spec.board.port_read_summary() {
            let note = match port {
                0xFE => "ULA keyboard/EAR",
                0x1F => "Kempston joystick",
                0x7F | 0xDF => "Fuller/other joystick",
                _ if port & 1 == 1 => "(odd/unattached)",
                _ => "(even/ULA)",
            };
            println!("  {:02X}: {:8}  {}", port, count, note);
        }
        return;
    }

    // Headless input probe: load a snapshot, then hold each control key in
    // turn and report how many pixels the screen changes (does input work?).
    if let Some(i) = args.iter().position(|a| a == "--gametest") {
        let path = args.get(i + 1).expect("--gametest needs a path");
        let data = std::fs::read(path).expect("read file");
        let mut spec = Spectrum::new(&rom);
        for _ in 0..50 {
            spec.run_frame();
        }
        let r = if path.to_lowercase().ends_with(".z80") { spec.load_z80(&data) } else { spec.load_sna(&data) };
        r.expect("load");
        for _ in 0..150 {
            spec.run_frame();
        }
        let baseline = spec.snapshot();
        let base_pc = spec.cpu.pc;
        println!("baseline pc={:04X}", base_pc);
        let keys = ["Digit1", "Digit2", "Digit5", "Digit6", "Digit7", "Space", "Enter",
                    "KeyQ", "KeyA", "KeyO", "KeyP", "KeyM", "KeyZ", "KeyH"];
        println!("input probe (fresh load per key; tap key, then measure persistent change):");
        for key in keys {
            // Fresh machine per key so effects are isolated.
            let mut s = Spectrum::new(&rom);
            for _ in 0..50 { s.run_frame(); }
            let _ = if path.to_lowercase().ends_with(".z80") { s.load_z80(&data) } else { s.load_sna(&data) };
            for _ in 0..150 { s.run_frame(); }
            // tap: hold 8 frames, release, settle 50 frames
            s.board.apply_key(key, true);
            for _ in 0..8 { s.run_frame(); }
            s.board.apply_key(key, false);
            for _ in 0..50 { s.run_frame(); }
            let after = s.snapshot();
            let changed = baseline.iter().zip(after.iter()).filter(|(a, b)| a != b).count();
            println!("  {:8} -> {:6} px, pc={:04X} {}", key, changed, s.cpu.pc,
                     if s.cpu.pc != base_pc { "LEFT WAIT LOOP" } else { "" });
        }
        return;
    }

    // Headless TAP test: boot, insert tape, auto-type LOAD "", show result.
    if let Some(i) = args.iter().position(|a| a == "--taptest") {
        let path = args.get(i + 1).expect("--taptest needs a path");
        let data = std::fs::read(path).expect("read tap");
        let mut spec = Spectrum::new(&rom);
        for _ in 0..80 {
            spec.run_frame();
        }
        match spec.load_tap(&data) {
            Ok(()) => println!("tape inserted ({} bytes)", data.len()),
            Err(e) => {
                println!("tap error: {}", e);
                return;
            }
        }
        type_load_command(&mut spec);
        println!("after LOAD \"\": pc={:04X}", spec.cpu.pc);
        let fb = spec.snapshot();
        println!("border index (top-left pixel): {}", fb[0]);
        print_screen(&fb);
        println!("non-empty display rows:");
        for row in 0..24 {
            let t = decode_text_row(&spec, row);
            if !t.is_empty() {
                println!("  row {:2}: \"{}\"", row, t);
            }
        }
        return;
    }

    if args.iter().any(|a| a == "--selftest") {
        let frames = args
            .iter()
            .skip_while(|a| *a != "--selftest")
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or(150);
        selftest(&rom, frames);
        return;
    }

    let addr = args
        .iter()
        .skip(1)
        .find(|a| !a.starts_with("--") && a.contains(':'))
        .cloned()
        .unwrap_or_else(|| "127.0.0.1:8080".to_string());

    // Optional media to load at startup: --sna / --z80 / --tap <path>
    let mut startup: Option<(String, Vec<u8>)> = None;
    for (flag, kind) in [("--sna", "sna"), ("--z80", "z80"), ("--tap", "tap")] {
        if let Some(p) = args.iter().position(|a| a == flag).and_then(|i| args.get(i + 1)) {
            match std::fs::read(p) {
                Ok(b) => {
                    eprintln!("[{}] will load {} ({} bytes)", kind, p, b.len());
                    startup = Some((kind.to_string(), b));
                }
                Err(e) => eprintln!("[{}] cannot read {}: {}", kind, p, e),
            }
        }
    }

    let broadcaster = ws::Broadcaster::new();
    let inputs = ws::InputQueue::new();

    // Emulator thread: runs forever at Spectrum rate, publishing frames.
    {
        let bc = broadcaster.clone();
        let iq = inputs.clone();
        let rom = rom.clone();
        thread::Builder::new()
            .name("emulator".into())
            .spawn(move || emulator_loop(&rom, startup, bc, iq))
            .expect("spawn emulator thread");
    }

    eprintln!("nostalgirium ZX Spectrum 48K");
    eprintln!("  open http://{}/ in a browser (or connect a WebSocket client)", addr);
    if let Err(e) = ws::serve(&addr, broadcaster, inputs) {
        eprintln!("server error: {}", e);
        std::process::exit(1);
    }
}

/// Auto-type `LOAD ""` + ENTER via the key matrix (J = LOAD keyword,
/// SYM SHIFT + P = `"`), so an inserted tape starts loading on its own.
fn type_load_command(spec: &mut Spectrum) {
    fn press(spec: &mut Spectrum, codes: &[&str]) {
        for c in codes { spec.board.apply_key(c, true); }
        for _ in 0..5 { spec.run_frame(); }
        for c in codes { spec.board.apply_key(c, false); }
        for _ in 0..7 { spec.run_frame(); }
    }
    press(spec, &["ShiftLeft"]);            // prime the keyboard debounce (types nothing)
    press(spec, &["KeyJ"]);                 // LOAD keyword
    press(spec, &["ControlLeft", "KeyP"]);  // SYM SHIFT + P = "
    press(spec, &["ControlLeft", "KeyP"]);  // "
    press(spec, &["Enter"]);
    for _ in 0..25 { spec.run_frame(); }     // let the trap load + autorun
}

fn report(kind: &str, len: usize, res: Result<(), String>) {
    match res {
        Ok(()) => eprintln!("[{}] loaded {} bytes", kind, len),
        Err(e) => eprintln!("[{}] load failed: {}", kind, e),
    }
}

fn emulator_loop(rom: &[u8], startup: Option<(String, Vec<u8>)>, bc: Arc<ws::Broadcaster>, iq: Arc<ws::InputQueue>) {
    let mut spec = Spectrum::new(rom);
    if let Some((kind, data)) = startup {
        // Let the ROM initialise the system before we touch it.
        for _ in 0..80 {
            spec.run_frame();
        }
        match kind.as_str() {
            "z80" => report("z80", data.len(), spec.load_z80(&data)),
            "tap" => {
                report("tap", data.len(), spec.load_tap(&data));
                type_load_command(&mut spec); // auto-type LOAD ""
            }
            _ => report("sna", data.len(), spec.load_sna(&data)),
        }
    }
    // One frame = 69888 T-states / 3.5 MHz = 19.968 ms exactly.
    let frame_dur = Duration::from_nanos(19_968_000);
    let mut next = Instant::now() + frame_dur;

    loop {
        for ev in iq.drain() {
            match ev {
                machine::Input::Key(code, down) => spec.board.apply_key(&code, down),
                machine::Input::Tap(code) => spec.board.tap(&code),
                machine::Input::Reset => spec.reset(),
                machine::Input::LoadSna(data) => report("sna", data.len(), spec.load_sna(&data)),
                machine::Input::LoadZ80(data) => report("z80", data.len(), spec.load_z80(&data)),
                machine::Input::LoadTap(data) => report("tap", data.len(), spec.load_tap(&data)),
            }
        }

        let frame = spec.run_frame();

        // Tag payloads: 'V' + indexed pixels, 'A' + f32 LE samples.
        let mut vbuf = Vec::with_capacity(1 + frame.video.len());
        vbuf.push(b'V');
        vbuf.extend_from_slice(&frame.video);

        let mut abuf = Vec::with_capacity(1 + frame.audio.len() * 4);
        abuf.push(b'A');
        for s in &frame.audio {
            abuf.extend_from_slice(&s.to_le_bytes());
        }

        bc.publish(ws::video_frame(&vbuf), ws::audio_frame(&abuf));

        // Pace to real time.
        let now = Instant::now();
        if next > now {
            thread::sleep(next - now);
        }
        next += frame_dur;
        if next < Instant::now() {
            // Fell behind (e.g. machine was suspended) — resync.
            next = Instant::now() + frame_dur;
        }
    }
}

/// Type a BASIC line via the keyboard matrix and confirm it executes,
/// validating the whole input path (host key -> matrix -> ROM scan).
fn keytest(rom: &[u8]) {
    let mut spec = Spectrum::new(rom);
    for _ in 0..80 {
        spec.run_frame(); // boot to the K cursor
    }
    let mut audio_peak = 0f32;
    let mut press = |spec: &mut Spectrum, codes: &[&str]| {
        for c in codes {
            spec.board.apply_key(c, true);
        }
        for _ in 0..5 {
            let fr = spec.run_frame();
            for s in &fr.audio {
                audio_peak = audio_peak.max(s.abs());
            }
        }
        for c in codes {
            spec.board.apply_key(c, false);
        }
        for _ in 0..7 {
            let fr = spec.run_frame();
            for s in &fr.audio {
                audio_peak = audio_peak.max(s.abs());
            }
        }
    };
    // "PRINT 42" then ENTER.  P => PRINT keyword at the K cursor.
    press(&mut spec, &["Space"]); // prime the keyboard debounce state
    press(&mut spec, &["KeyP"]);
    press(&mut spec, &["Digit4"]);
    press(&mut spec, &["Digit2"]);
    press(&mut spec, &["Enter"]);
    for _ in 0..20 {
        spec.run_frame();
    }
    println!("--- after typing `PRINT 42` + ENTER ---");
    println!("beeper peak amplitude during typing (key-click): {:.3}  ({})",
        audio_peak, if audio_peak > 0.05 { "AUDIBLE" } else { "SILENT" });
    println!("non-empty display rows (decoded text):");
    for row in 0..24 {
        let t = decode_text_row(&spec, row);
        if !t.is_empty() {
            println!("  row {:2}: \"{}\"", row, t);
        }
    }

    // Direct matrix verification: press a key, read its half-row port, and
    // check the expected bit goes low. Unambiguous, independent of BASIC.
    println!("\nkeyboard matrix check (host code -> port bit low):");
    let checks: &[(&str, u16, u8)] = &[
        ("KeyP", 0xDFFE, 0),        // row5 bit0
        ("Enter", 0xBFFE, 0),       // row6 bit0
        ("Space", 0x7FFE, 0),       // row7 bit0
        ("ControlLeft", 0x7FFE, 1), // SYM SHIFT, row7 bit1
        ("ShiftLeft", 0xFEFE, 0),   // CAPS SHIFT, row0 bit0
        ("Digit1", 0xF7FE, 0),      // row3 bit0
        ("KeyB", 0x7FFE, 4),        // row7 bit4
    ];
    let mut fresh = Spectrum::new(rom);
    let mut all_ok = true;
    for &(code, port, bit) in checks {
        fresh.board.apply_key(code, true);
        fresh.run_frame(); // clear the min-hold "fresh" set so release applies
        let v = fresh.board.io_read_dbg(port);
        let pressed = v & (1 << bit) == 0;
        fresh.board.apply_key(code, false);
        let released = fresh.board.io_read_dbg(port) & (1 << bit) != 0;
        let ok = pressed && released;
        all_ok &= ok;
        println!("  {:12} port {:04X} bit{} -> {}", code, port, bit, if ok { "OK" } else { "FAIL" });
    }
    println!("matrix: {}", if all_ok { "ALL OK" } else { "FAILURES" });
}

/// Decode one 32-column character row of the Spectrum display back to ASCII
/// by matching each 8x8 cell against the ROM's character bitmaps (0x3D00).
fn decode_text_row(spec: &Spectrum, char_row: usize) -> String {
    let mut s = String::new();
    for col in 0..32 {
        // Gather the 8 bytes of this cell from the display file.
        let mut cell = [0u8; 8];
        for r in 0..8 {
            let y = char_row * 8 + r;
            let addr = 0x4000
                | ((y & 0x07) << 8)
                | ((y & 0x38) << 2)
                | ((y & 0xc0) << 5)
                | col;
            cell[r] = spec.board.peek(addr as u16);
        }
        // Match against ROM font (chars 32..127 live at 0x3D00 + (c-32)*8).
        let mut best = ' ';
        for c in 32u8..127 {
            let base = 0x3D00 + (c as u16 - 32) * 8;
            let mut ok = true;
            for r in 0..8 {
                if spec.board.peek(base + r as u16) != cell[r] {
                    ok = false;
                    break;
                }
            }
            if ok {
                best = c as char;
                break;
            }
        }
        s.push(best);
    }
    s.trim_end().to_string()
}

/// Render an indexed framebuffer as ASCII art (luminance ramp).
fn print_screen(fb: &[u8]) {
    let lum: [u8; 16] = {
        let mut l = [0u8; 16];
        for (i, c) in PALETTE.iter().enumerate() {
            l[i] = ((c[0] as u32 * 30 + c[1] as u32 * 59 + c[2] as u32 * 11) / 100) as u8;
        }
        l
    };
    let ramp = b" .:-=+*#%@";
    let cols = 100usize;
    let rows = 40usize;
    let border: String = std::iter::once('+').chain(std::iter::repeat('-').take(cols)).chain(std::iter::once('+')).collect();
    println!("{}", border);
    for ry in 0..rows {
        let mut line = String::from("|");
        for rx in 0..cols {
            let px = rx * WIDTH / cols;
            let py = ry * HEIGHT / rows;
            let idx = fb[py * WIDTH + px] as usize;
            let l = lum[idx] as usize;
            line.push(ramp[l * (ramp.len() - 1) / 255] as char);
        }
        line.push('|');
        println!("{}", line);
    }
    println!("{}", border);
}

/// Headless boot check: run N frames and print the screen as ASCII art plus
/// some statistics, so the emulator can be validated without a browser.
fn selftest(rom: &[u8], frames: u64) {
    let mut spec = Spectrum::new(rom);
    let mut last = None;
    for _ in 0..frames {
        last = Some(spec.run_frame());
    }
    let frame = last.unwrap();
    let fb = &frame.video;

    println!("--- frame after {} frames ({}x{}) ---", frames, WIDTH, HEIGHT);
    print_screen(fb);

    // Stats: colour histogram + a crude "is the screen non-blank" check.
    let mut hist = [0u32; 16];
    for &p in fb.iter() {
        hist[p as usize] += 1;
    }
    let non_border: u32 = hist.iter().sum::<u32>() - hist[7] - hist[0];
    println!("palette histogram: {:?}", hist);
    println!("non-black/non-white pixels: {}", non_border);
    println!("cpu tstates carry: {}", spec.cpu.tstates);

    // --- diagnostics ---
    let c = &spec.cpu;
    println!(
        "cpu: pc={:04X} sp={:04X} a={:02X} f={:02X} bc={:02X}{:02X} de={:02X}{:02X} hl={:02X}{:02X} ix={:04X} iy={:04X} i={:02X} iff1={} im={} halted={}",
        c.pc, c.sp, c.a, c.f, c.b, c.c, c.d, c.e, c.h, c.l, c.ix, c.iy, c.i, c.iff1, c.im, c.halted
    );
    let b = &spec.board;
    let nz_pix = (0x4000..0x5800).filter(|&a| b.peek(a) != 0).count();
    let nz_attr = (0x5800..0x5b00).filter(|&a| b.peek(a) != 0).count();
    println!("screen: {} non-zero pixel bytes, {} non-zero attr bytes", nz_pix, nz_attr);
    print!("attr[0..16]:");
    for a in 0x5800..0x5810 {
        print!(" {:02X}", b.peek(a));
    }
    println!();
    // Sysvars: BORDCR (5C48), ATTR-P (5C8D), last-K (5C08)
    println!(
        "sysvars: BORDCR={:02X} ATTR_P={:02X} P_FLAG={:02X} LAST_K={:02X}",
        b.peek(0x5C48), b.peek(0x5C8D), b.peek(0x5C91), b.peek(0x5C08)
    );
}
