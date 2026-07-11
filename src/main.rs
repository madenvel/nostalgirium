//! nostalgirium — a ZX Spectrum 48K/128K emulator backend.
//!
//! Runs the Z80 + ULA (+ AY on the 128K) in real time on a dedicated thread
//! and streams palette-indexed video frames + audio to browser clients over
//! a single WebSocket connection, receiving keyboard input the same way.
//!
//! Usage:
//!   nostalgirium [BIND_ADDR]         default 127.0.0.1:8080
//!   nostalgirium --model 128         boot the 128K (needs roms/128.rom)
//!   nostalgirium --sna|--z80|--tap F load media at startup (model auto-detected)
//!   nostalgirium --tape-realtime     disable the tape trap: authentic loading
//!   nostalgirium --selftest [FRAMES] run headless, dump the screen as ASCII

mod ay;
mod machine;
mod ws;
mod z80;

use machine::{Model, Spectrum, HEIGHT, PALETTE, WIDTH};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

/// The ROM images available to the emulator (they are not bundled — see
/// `roms/README.md`). The 48K ROM is required; the 128K ROM is optional
/// and only needed to run 128K software.
struct Roms {
    r48: Vec<u8>,
    r128: Option<Vec<u8>>,
}

impl Roms {
    fn get(&self, model: Model) -> Option<&[u8]> {
        match model {
            Model::Spectrum48 => Some(&self.r48),
            Model::Spectrum128 => self.r128.as_deref(),
        }
    }
}

/// Find a ROM image: `$<env>`, then `roms/<name>` relative to the current
/// directory, then relative to the executable.
fn find_rom(env: &str, name: &str, size: usize) -> Option<Vec<u8>> {
    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    if let Ok(path) = std::env::var(env) {
        candidates.push(path.into());
    }
    candidates.push(format!("roms/{}", name).into());
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("roms").join(name));
            // Also check up from target/release/ during `cargo run`.
            candidates.push(dir.join("../../roms").join(name));
        }
    }

    for path in &candidates {
        match std::fs::read(path) {
            Ok(bytes) if bytes.len() == size => {
                eprintln!("[rom] loaded {} ({} bytes)", path.display(), bytes.len());
                return Some(bytes);
            }
            Ok(bytes) => eprintln!("[rom] {} is {} bytes, expected {}", path.display(), bytes.len(), size),
            Err(_) => {}
        }
    }
    None
}

fn load_roms() -> Roms {
    let r48 = find_rom("NOSTALGIRIUM_ROM", "48.rom", 16384).unwrap_or_else(|| {
        eprintln!("[rom] no 48K ROM found. Place the 16 KiB image at roms/48.rom");
        eprintln!("       or set NOSTALGIRIUM_ROM=/path/to/48.rom  (see roms/README.md).");
        std::process::exit(1);
    });
    // The 128K ROM (32 KiB: editor + 48K BASIC) is optional.
    let r128 = find_rom("NOSTALGIRIUM_ROM128", "128.rom", 32768);
    Roms { r48, r128 }
}

fn require_128(roms: &Roms) -> &[u8] {
    roms.get(Model::Spectrum128).unwrap_or_else(|| {
        eprintln!("[rom] 128K mode needs the 32 KiB 128K ROM at roms/128.rom");
        eprintln!("       or NOSTALGIRIUM_ROM128=/path/to/128.rom  (see roms/README.md).");
        std::process::exit(1);
    })
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let roms = load_roms();
    let rom = roms.r48.clone();

    // Machine model: --model 48 (default) or --model 128.
    let mut model = match args
        .iter()
        .position(|a| a == "--model")
        .and_then(|i| args.get(i + 1))
        .map(|s| s.as_str())
    {
        None | Some("48") => Model::Spectrum48,
        Some("128") => Model::Spectrum128,
        Some(other) => {
            eprintln!("unknown --model {:?} (use 48 or 128)", other);
            std::process::exit(1);
        }
    };

    if args.iter().any(|a| a == "--keytest") {
        keytest(&rom);
        return;
    }

    if args.iter().any(|a| a == "--banktest") {
        banktest();
        return;
    }

    if args.iter().any(|a| a == "--aytest") {
        aytest();
        return;
    }

    if args.iter().any(|a| a == "--bordertest") {
        bordertest();
        return;
    }

    // Headless snapshot test: --loadtest <file.sna|file.z80>
    if let Some(i) = args.iter().position(|a| a == "--loadtest" || a == "--snatest") {
        let path = args.get(i + 1).expect("--loadtest needs a path");
        let data = std::fs::read(path).expect("read file");
        let is_z80 = path.to_lowercase().ends_with(".z80");
        let want = if is_z80 { machine::z80_model(&data) } else { machine::sna_model(&data) };
        let want = match want {
            Ok(m) => m,
            Err(e) => {
                println!("load error: {}", e);
                return;
            }
        };
        // Snapshots restore the full machine state, so a machine with no
        // ROM still works for testing when the 128K ROM isn't available.
        let test_rom = roms.get(want).unwrap_or(&[]);
        println!("model: {}", want.name());
        let mut spec = Spectrum::new(test_rom, want);
        if !test_rom.is_empty() {
            for _ in 0..50 {
                spec.run_frame();
            }
        }
        let res = if is_z80 { spec.load_z80(&data) } else { spec.load_sna(&data) };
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
        let fb = spec.snapshot();
        println!("border index (top-left pixel): {}", fb[0]);
        print_screen(&fb);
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
        let mut spec = Spectrum::new(&rom, Model::Spectrum48);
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
            let mut s = Spectrum::new(&rom, Model::Spectrum48);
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

    // Headless real-time tape test: like --taptest but with the LD-BYTES
    // trap disabled, so the genuine ROM loader must decode the pulse train
    // (validating the tape player's timing end-to-end). Takes ~10 emulated
    // seconds; runs much faster than real time headless.
    if let Some(i) = args.iter().position(|a| a == "--taptest-rt") {
        let path = args.get(i + 1).expect("--taptest-rt needs a path");
        let data = std::fs::read(path).expect("read tap");
        let mut spec = Spectrum::new(&rom, Model::Spectrum48);
        spec.board.set_trap_enabled(false);
        for _ in 0..80 {
            spec.run_frame();
        }
        spec.load_tap(&data).expect("parse tap");
        println!("tape inserted ({} bytes), trap disabled", data.len());
        type_load_command(&mut spec);
        // Header pilot ≈250 frames + gap + data pilot ≈100 + data; give slack.
        for _ in 0..900 {
            spec.run_frame();
        }
        let fb = spec.snapshot();
        println!("border index (top-left pixel): {}", fb[0]);
        println!("non-empty display rows:");
        for row in 0..24 {
            let t = decode_text_row(&spec, row);
            if !t.is_empty() {
                println!("  row {:2}: \"{}\"", row, t);
            }
        }
        // make_test_tap.py's program runs `10 BORDER 5` on autostart.
        println!(
            "realtime load: {}",
            if fb[0] == 5 { "OK (program loaded and ran)" } else { "FAIL" }
        );
        return;
    }

    // Headless TAP test: boot, insert tape, auto-start loading (48K: type
    // LOAD ""; 128K with --model 128: ENTER on the boot menu's Tape Loader),
    // show the result.
    if let Some(i) = args.iter().position(|a| a == "--taptest") {
        let path = args.get(i + 1).expect("--taptest needs a path");
        let data = std::fs::read(path).expect("read tap");
        let m_rom = if model == Model::Spectrum128 { require_128(&roms).to_vec() } else { rom.clone() };
        let mut spec = Spectrum::new(&m_rom, model);
        let boot = if model == Model::Spectrum128 { 200 } else { 80 };
        for _ in 0..boot {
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
            .unwrap_or(if model == Model::Spectrum128 { 250 } else { 150 });
        let m_rom = if model == Model::Spectrum128 { require_128(&roms).to_vec() } else { rom.clone() };
        selftest(&m_rom, model, frames);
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

    // A startup snapshot dictates the machine model.
    if let Some((kind, data)) = &startup {
        let want = match kind.as_str() {
            "sna" => machine::sna_model(data),
            "z80" => machine::z80_model(data),
            _ => Ok(model),
        };
        match want {
            Ok(m) if m != model => {
                eprintln!("[model] {} snapshot requires the {} machine", kind, m.name());
                model = m;
            }
            Ok(_) => {}
            Err(e) => {
                eprintln!("[{}] {}", kind, e);
                std::process::exit(1);
            }
        }
    }

    // Fail early if 128K mode is needed without the ROM to run it.
    if model == Model::Spectrum128 {
        require_128(&roms);
    }

    let broadcaster = ws::Broadcaster::new();
    let inputs = ws::InputQueue::new();

    // Optional: disable the LD-BYTES trap so even standard loads run from
    // real-time pulses (authentic speed, loading stripes and sound).
    let tape_realtime = args.iter().any(|a| a == "--tape-realtime");

    let has_128 = roms.r128.is_some();

    // Emulator thread: runs forever at Spectrum rate, publishing frames.
    {
        let bc = broadcaster.clone();
        let iq = inputs.clone();
        thread::Builder::new()
            .name("emulator".into())
            .spawn(move || emulator_loop(roms, model, startup, tape_realtime, bc, iq))
            .expect("spawn emulator thread");
    }

    eprintln!("nostalgirium ZX Spectrum emulator — booting the {}", model.name());
    if !has_128 {
        eprintln!("  (no roms/128.rom found: 128K mode unavailable)");
    }
    eprintln!("  open http://{}/ in a browser (or connect a WebSocket client)", addr);
    if let Err(e) = ws::serve(&addr, broadcaster, inputs) {
        eprintln!("server error: {}", e);
        std::process::exit(1);
    }
}

/// Auto-start tape loading. 48K: type `LOAD ""` + ENTER via the key matrix
/// (J = LOAD keyword, SYM SHIFT + P = `"`). 128K: the boot menu's first
/// entry is the Tape Loader, so a single ENTER starts it.
fn type_load_command(spec: &mut Spectrum) {
    fn press(spec: &mut Spectrum, codes: &[&str]) {
        for c in codes { spec.board.apply_key(c, true); }
        for _ in 0..5 { spec.run_frame(); }
        for c in codes { spec.board.apply_key(c, false); }
        for _ in 0..7 { spec.run_frame(); }
    }
    if spec.model() == Model::Spectrum128 {
        press(spec, &["Enter"]);             // menu: Tape Loader
        for _ in 0..25 { spec.run_frame(); }
        return;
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

/// Make sure the machine matches the model a snapshot needs, rebuilding it
/// (and re-announcing the stream config) when it doesn't. Returns false if
/// the ROM for the wanted model isn't available.
fn ensure_model(
    spec: &mut Spectrum,
    want: Model,
    roms: &Roms,
    bc: &ws::Broadcaster,
    frame_dur: &mut Duration,
    tape_realtime: bool,
) -> bool {
    if spec.model() == want {
        return true;
    }
    match roms.get(want) {
        Some(rom) => {
            eprintln!("[model] switching to ZX Spectrum {}", want.name());
            let volume = spec.volume();
            *spec = Spectrum::new(rom, want);
            spec.board.set_trap_enabled(!tape_realtime);
            spec.set_volume(volume);
            bc.publish_config(&machine::config_json(want, spec.volume()));
            *frame_dur = Duration::from_nanos(want.frame_duration_ns());
            true
        }
        None => {
            eprintln!(
                "[model] {} software needs the 128K ROM (roms/128.rom, see roms/README.md) — load ignored",
                want.name()
            );
            false
        }
    }
}

fn emulator_loop(
    roms: Roms,
    model: Model,
    startup: Option<(String, Vec<u8>)>,
    tape_realtime: bool,
    bc: Arc<ws::Broadcaster>,
    iq: Arc<ws::InputQueue>,
) {
    let mut spec = Spectrum::new(roms.get(model).expect("ROM presence checked at startup"), model);
    spec.board.set_trap_enabled(!tape_realtime);
    bc.publish_config(&machine::config_json(model, spec.volume()));

    if let Some((kind, data)) = startup {
        // Let the ROM initialise the system before we touch it (the 128K
        // takes longer to reach its boot menu).
        let boot = if model == Model::Spectrum128 { 200 } else { 80 };
        for _ in 0..boot {
            spec.run_frame();
        }
        match kind.as_str() {
            "z80" => report("z80", data.len(), spec.load_z80(&data)),
            "tap" => {
                report("tap", data.len(), spec.load_tap(&data));
                type_load_command(&mut spec); // auto-start loading
            }
            _ => report("sna", data.len(), spec.load_sna(&data)),
        }
    }
    // One frame = frame_ts / cpu_hz (19.968 ms on the 48K).
    let mut frame_dur = Duration::from_nanos(spec.model().frame_duration_ns());
    let mut next = Instant::now() + frame_dur;

    loop {
        for ev in iq.drain() {
            match ev {
                machine::Input::Key(code, down) => spec.board.apply_key(&code, down),
                machine::Input::Tap(code) => spec.board.tap(&code),
                machine::Input::Reset => spec.reset(),
                machine::Input::LoadSna(data) => match machine::sna_model(&data) {
                    Ok(m) => {
                        if ensure_model(&mut spec, m, &roms, &bc, &mut frame_dur, tape_realtime) {
                            report("sna", data.len(), spec.load_sna(&data));
                        }
                    }
                    Err(e) => eprintln!("[sna] load failed: {}", e),
                },
                machine::Input::LoadZ80(data) => match machine::z80_model(&data) {
                    Ok(m) => {
                        if ensure_model(&mut spec, m, &roms, &bc, &mut frame_dur, tape_realtime) {
                            report("z80", data.len(), spec.load_z80(&data));
                        }
                    }
                    Err(e) => eprintln!("[z80] load failed: {}", e),
                },
                machine::Input::LoadTap(data) => report("tap", data.len(), spec.load_tap(&data)),
                machine::Input::TapeToggle => spec.board.tape_toggle(),
                machine::Input::SetModel(m) => {
                    // Cold boot into the requested machine (no-op if already it).
                    ensure_model(&mut spec, m, &roms, &bc, &mut frame_dur, tape_realtime);
                }
                machine::Input::SetVolume(p) => {
                    spec.set_volume(p);
                    // Re-announce so every client's slider tracks the value.
                    bc.publish_config(&machine::config_json(spec.model(), spec.volume()));
                }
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

/// Headless 128K banking check. Runs a small machine-code program (no ROM
/// needed) that pages each RAM bank at 0xC000 via port 0x7FFD and writes a
/// marker byte into it, then sets the paging lock bit and verifies further
/// paging writes are ignored.
fn banktest() {
    let mut spec = Spectrum::new(&[], Model::Spectrum128);
    #[rustfmt::skip]
    let prog: &[u8] = &[
        0x01, 0xFD, 0x7F,       // ld bc,0x7FFD
        0x16, 0x00,             // ld d,0
        // loop:
        0x7A,                   // ld a,d
        0xED, 0x79,             // out (c),a       ; page bank D at 0xC000
        0x7A,                   // ld a,d
        0xC6, 0xB0,             // add a,0xB0
        0x32, 0x00, 0xC0,       // ld (0xC000),a   ; marker 0xB0+bank
        0x14,                   // inc d
        0x7A,                   // ld a,d
        0xFE, 0x08,             // cp 8
        0x20, 0xF1,             // jr nz,loop
        0x3E, 0x25,             // ld a,0x25       ; lock bit + bank 5
        0xED, 0x79,             // out (c),a
        0x3E, 0x01,             // ld a,1
        0xED, 0x79,             // out (c),a       ; locked: must be ignored
        0x3E, 0x99,             // ld a,0x99
        0x32, 0x00, 0xC0,       // ld (0xC000),a   ; bank 5 iff the lock held
        0x18, 0xFE,             // jr $
    ];
    for (i, &b) in prog.iter().enumerate() {
        spec.board.poke(0x8000 + i as u16, b);
    }
    spec.cpu.pc = 0x8000;
    for _ in 0..3 {
        spec.run_frame();
    }
    let mut ok = true;
    for bank in 0..8usize {
        // Bank 5 is overwritten by the post-lock store; the rest keep their
        // loop markers. A lock failure would leave 0x99 in bank 1 instead.
        let want = if bank == 5 { 0x99 } else { 0xB0 + bank as u8 };
        let got = spec.board.peek_bank(bank, 0);
        let pass = got == want;
        ok &= pass;
        println!("  bank {}: {:02X} (want {:02X}) {}", bank, got, want, if pass { "OK" } else { "FAIL" });
    }
    println!("128K banking + paging lock: {}", if ok { "ALL OK" } else { "FAILURES" });
}

/// Headless mid-scanline border check: a tight loop flips the border
/// between blue and red every ~24 T-states (≈48 pixels), so a single
/// border scanline must show both colours.
fn bordertest() {
    let mut spec = Spectrum::new(&[], Model::Spectrum48);
    #[rustfmt::skip]
    let prog: &[u8] = &[
        0x3E, 0x01,             // ld a,1
        0xD3, 0xFE,             // out (0xFE),a    ; blue
        0x3E, 0x02,             // ld a,2
        0xD3, 0xFE,             // out (0xFE),a    ; red
        0x18, 0xF6,             // jr loop
    ];
    for (i, &b) in prog.iter().enumerate() {
        spec.board.poke(0x8000 + i as u16, b);
    }
    spec.cpu.pc = 0x8000;
    spec.run_frame();
    let frame = spec.run_frame();
    // Row 0 is pure border: count colour runs across it.
    let row = &frame.video[0..WIDTH];
    let runs = 1 + row.windows(2).filter(|w| w[0] != w[1]).count();
    let blue = row.iter().filter(|&&p| p == 1).count();
    let red = row.iter().filter(|&&p| p == 2).count();
    let ok = runs >= 4 && blue > 0 && red > 0;
    println!(
        "border row 0: {} colour runs, {} blue px, {} red px {}",
        runs, blue, red, if ok { "OK" } else { "FAIL" }
    );
    println!("mid-scanline border: {}", if ok { "ALL OK" } else { "FAILURES" });
}

/// Headless AY check: program the chip for a ~438 Hz square wave on
/// channel A (period 253) at full volume and verify the rendered audio
/// carries a tone of that frequency and sensible amplitude.
fn aytest() {
    let mut spec = Spectrum::new(&[], Model::Spectrum128);
    #[rustfmt::skip]
    let prog: &[u8] = &[
        0x01, 0xFD, 0xFF,       // ld bc,0xFFFD
        0x3E, 0x07,             // ld a,7
        0xED, 0x79,             // out (c),a       ; select mixer
        0x06, 0xBF,             // ld b,0xBF       ; -> 0xBFFD
        0x3E, 0x3E,             // ld a,0x3E       ; tone A only
        0xED, 0x79,             // out (c),a
        0x06, 0xFF,             // ld b,0xFF
        0x3E, 0x00,             // ld a,0
        0xED, 0x79,             // out (c),a       ; select tone A period low
        0x06, 0xBF,             // ld b,0xBF
        0x3E, 0xFD,             // ld a,0xFD       ; period 253 -> ~438 Hz
        0xED, 0x79,             // out (c),a
        0x06, 0xFF,             // ld b,0xFF
        0x3E, 0x08,             // ld a,8
        0xED, 0x79,             // out (c),a       ; select volume A
        0x06, 0xBF,             // ld b,0xBF
        0x3E, 0x0F,             // ld a,0x0F       ; full fixed volume
        0xED, 0x79,             // out (c),a
        0x18, 0xFE,             // jr $
    ];
    for (i, &b) in prog.iter().enumerate() {
        spec.board.poke(0x8000 + i as u16, b);
    }
    spec.cpu.pc = 0x8000;
    for _ in 0..3 {
        spec.run_frame(); // let the writes + DC blocker settle
    }
    let mut crossings = 0u32;
    let mut sumsq = 0f64;
    let mut n = 0u32;
    let mut prev_pos = false;
    const FRAMES: u32 = 5;
    for _ in 0..FRAMES {
        let fr = spec.run_frame();
        for &s in &fr.audio {
            let pos = s > 0.0;
            if n > 0 && pos != prev_pos {
                crossings += 1;
            }
            prev_pos = pos;
            sumsq += (s as f64) * (s as f64);
            n += 1;
        }
    }
    let rms = (sumsq / n as f64).sqrt();
    // 1_773_450 Hz / (16 * 253) ≈ 438 Hz -> ~17.5 crossings per 20 ms frame.
    let expect = (2.0 * 438.1 * FRAMES as f64 * 881.0 / 44_068.0).round() as u32;
    let cross_ok = crossings >= expect * 8 / 10 && crossings <= expect * 12 / 10;
    let rms_ok = rms > 0.03;
    println!("AY tone A: {} zero crossings over {} frames (expect ≈{}) {}",
        crossings, FRAMES, expect, if cross_ok { "OK" } else { "FAIL" });
    println!("AY level: rms {:.4} {}", rms, if rms_ok { "OK" } else { "FAIL" });
    // Volume control: 50 % maps to 0.25 amplitude (squared taper).
    spec.set_volume(50);
    spec.run_frame();
    let mut sumsq2 = 0f64;
    let mut n2 = 0u32;
    for _ in 0..FRAMES {
        let fr = spec.run_frame();
        for &s in &fr.audio {
            sumsq2 += (s as f64) * (s as f64);
            n2 += 1;
        }
    }
    let ratio = (sumsq2 / n2 as f64).sqrt() / rms;
    let vol_ok = (0.2..=0.3).contains(&ratio);
    println!("volume 50%: rms ratio {:.3} (expect ≈0.25) {}", ratio, if vol_ok { "OK" } else { "FAIL" });
    println!("AY: {}", if cross_ok && rms_ok && vol_ok { "ALL OK" } else { "FAILURES" });
}

/// Type a BASIC line via the keyboard matrix and confirm it executes,
/// validating the whole input path (host key -> matrix -> ROM scan).
fn keytest(rom: &[u8]) {
    let mut spec = Spectrum::new(rom, Model::Spectrum48);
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
    let mut fresh = Spectrum::new(rom, Model::Spectrum48);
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
fn selftest(rom: &[u8], model: Model, frames: u64) {
    let mut spec = Spectrum::new(rom, model);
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
