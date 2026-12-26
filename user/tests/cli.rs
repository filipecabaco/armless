//! armless-exec, the command: what its options do with the files it is given.

mod prog;

use std::fs::File;
use std::path::Path;
use std::process::{Command, Output};
use std::time::{Duration, SystemTime};

use prog::*;

/// armless-exec with `args`
fn exec(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_armless-exec"))
        .args(args)
        .output()
        .unwrap()
}

/// process.bin in `dir` as modified at `t`
fn modified(dir: &Path, t: SystemTime) {
    let f = File::options()
        .write(true)
        .open(dir.join("process.bin"))
        .unwrap();
    f.set_modified(t).unwrap();
}

#[test]
fn a_restore_goes_on_by_the_age_of_process_bin() {
    // A program that sleeps an hour and prints "w", saved while it sleeps
    let mut p = Prog::default();
    p.put(0x300, &[3600u64, 0].map(u64::to_le_bytes).concat());
    p.sys(101, &[D(0x300), I(0)]).expect(0);
    p.out(0x380, 1);
    p.put(0x380, b"w");
    let dir = std::env::temp_dir().join(format!("armless-exec-restore-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let elf = dir.join("prog");
    std::fs::write(&elf, p.elf()).unwrap();
    let (d, e) = (dir.to_str().unwrap(), elf.to_str().unwrap());
    let out = exec(&["-m", "128", "--timeout", "1", "--save", d, e]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.stdout, b"");
    // Saved for less than the sleep (and a file from the future: no time): it still sleeps
    let now = SystemTime::now();
    for t in [
        now - Duration::from_secs(1800),
        now + Duration::from_secs(7200),
    ] {
        modified(&dir, t);
        let out = exec(&["-m", "128", "--timeout", "1", "--restore", d]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(out.stdout, b"");
    }
    // Saved for longer: the sleep ran out, and it goes on at once
    modified(&dir, now - Duration::from_secs(3601));
    let out = exec(&["-m", "128", "--timeout", "10", "--restore", d]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.stdout, b"w");
    let _ = std::fs::remove_dir_all(&dir);
}

/// What a run compiled (`--learn`) is known to the next (`--extender`), and learned on top of by it.
#[test]
fn an_extender_is_learned_and_used() {
    // A loop of 20 million passes, then "w"
    let mut p = Prog::default();
    p.li(11, 20_000_000);
    p.code.extend([0xf100_056b, 0x54ff_ffe1]); // subs x11, x11, #1; b.ne back 1
    p.out(0x380, 1);
    p.put(0x380, b"w");
    let dir = std::env::temp_dir().join(format!("armless-exec-extender-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = |f: &str| dir.join(f).to_str().unwrap().to_string();
    let (elf, ext) = (path("prog"), path("loop.ext"));
    std::fs::write(&elf, p.elf()).unwrap();
    let run = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_armless-exec"))
            .env("ARMLESS_JIT", "native")
            .args(["-m", "128"])
            .args(args)
            .arg(&elf)
            .output()
            .unwrap();
        (out.status.success(), out.stdout, String::from_utf8_lossy(&out.stderr).into_owned())
    };
    let read = || armless::extender::Extender::read(&std::fs::read(&ext).unwrap()).unwrap();

    let (ok, stdout, err) = run(&["--learn", &ext]);
    assert!(ok, "{err}");
    assert_eq!(stdout, b"w");
    let learned = read();
    assert_eq!(learned.name, "loop");
    // (no native JIT for this host: nothing is compiled)
    if cfg!(feature = "native-jit") && !err.contains("knows 0 pages") {
        assert_eq!(learned.code.len(), 1, "{err}");
    }
    let (ok, stdout, err) = run(&["--extender", &ext, "--learn", &ext]);
    assert!(ok, "{err}");
    assert_eq!(stdout, b"w");
    assert!(learned.code.keys().all(|k| read().code.contains_key(k)));

    // One that isn't an extender is an error that names it
    let (ok, _, err) = run(&["--extender", &elf]);
    assert!(!ok);
    assert!(err.contains(&elf) && err.contains("not an extender"), "{err}");
    let _ = std::fs::remove_dir_all(&dir);
}
