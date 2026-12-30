//! A program replaces another one on this computer, for real.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

use nerve_update::{Program, Release, ReleaseFile, SecretKey, VERSION, Version, pack};

/// Starts, and answers to `--version`, just like the app.
const WORKS: &str = env!("CARGO_BIN_EXE_stand-in");

struct Computer {
    dir: tempfile::TempDir,
    installed: PathBuf,
}

impl Computer {
    /// With an old Nerve, in a folder with a difficult name.
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("Мои игры $x 'new'");
        std::fs::create_dir(&folder).unwrap();
        let installed = folder.join(format!("nerve{}", std::env::consts::EXE_SUFFIX));
        std::fs::copy(WORKS, &installed).unwrap();
        // Programs may have anything at their end.
        let mut old = std::fs::read(&installed).unwrap();
        old.extend_from_slice(b"old");
        std::fs::write(&installed, old).unwrap();
        Self { dir, installed }
    }

    fn is_old(&self) -> bool {
        std::fs::read(&self.installed).unwrap().ends_with(b"old")
    }

    fn files(&self) -> usize {
        std::fs::read_dir(self.installed.parent().unwrap())
            .unwrap()
            .count()
    }

    /// `program` as a release of `version`.
    fn release(&self, program: &Path, version: &str) -> (Release, Vec<u8>) {
        let version = Version::parse(version).unwrap();
        let key = SecretKey::new().unwrap();
        let out = self.dir.path();
        let release = pack(version, 1, &[("here", program)], &key, out).unwrap();
        let packed = std::fs::read(out.join(&release.files["here"].name)).unwrap();
        (release, packed)
    }

    fn update(&self, program: &Path, version: &str) -> anyhow::Result<()> {
        let (release, packed) = self.release(program, version);
        Program::at(&self.installed).replace(&packed, &release.files["here"], &release.version)
    }
}

#[test]
fn a_new_version_takes_the_place_of_the_running_one() {
    let computer = Computer::new();
    // It runs until its input ends.
    let mut running = Command::new(&computer.installed)
        .arg(computer.dir.path().join("notes"))
        .env("NERVE_AFTER_UPDATE", "1")
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();

    computer.update(Path::new(WORKS), VERSION).unwrap();
    assert!(!computer.is_old());
    let new = Command::new(&computer.installed).arg("--version").output();
    let says = String::from_utf8(new.unwrap().stdout).unwrap();
    assert_eq!(says.trim(), format!("nerve {VERSION}"));

    assert_eq!(computer.files(), 2, "the old one stays for now");
    assert!(running.try_wait().unwrap().is_none(), "it stopped");
    drop(running.stdin.take());
    assert!(running.wait().unwrap().success());
    Program::at(&computer.installed).tidy();
    assert_eq!(computer.files(), 1);
}

#[test]
fn starting_again_waits_for_the_one_before() {
    let computer = Computer::new();
    let notes = computer.dir.path().join("notes");
    let first = Command::new(&computer.installed).arg(&notes).status();
    assert!(first.unwrap().success());
    let since = Instant::now();
    loop {
        let said = std::fs::read_to_string(&notes).unwrap();
        if said == "first ends\nsecond started\n" {
            break;
        }
        assert!(since.elapsed() < Duration::from_secs(9), "{said:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn what_doesnt_start_here_is_not_installed() {
    let computer = Computer::new();
    let broken = computer.dir.path().join("broken");
    std::fs::write(&broken, "not a program").unwrap();
    let why = computer.update(&broken, VERSION).unwrap_err();
    assert!(format!("{why:#}").contains("trying out"), "{why:#}");
    assert!(computer.is_old());
    assert_eq!(computer.files(), 1, "nothing is left behind");
}

#[test]
fn a_program_of_another_version_is_not_installed() {
    let computer = Computer::new();
    let why = computer.update(Path::new(WORKS), "9.9.9").unwrap_err();
    assert!(why.to_string().contains("instead of 9.9.9"), "{why:#}");
    assert!(computer.is_old());
}

#[test]
fn a_damaged_download_is_not_installed() {
    let computer = Computer::new();
    let (release, mut packed) = computer.release(Path::new(WORKS), VERSION);
    let file: &ReleaseFile = &release.files["here"];
    packed[1000] ^= 1;
    let program = Program::at(&computer.installed);
    let why = program
        .replace(&packed, file, &release.version)
        .unwrap_err();
    assert!(why.to_string().contains("damaged"), "{why:#}");
    assert!(computer.is_old());
    assert_eq!(computer.files(), 1);
}

/// Two Nerves may run from the same file, and only one of them tidies up.
#[test]
fn what_another_one_is_putting_in_place_stays() {
    let computer = Computer::new();
    let beside = |what: &str| {
        let mut path = computer.installed.clone().into_os_string();
        path.push(what);
        PathBuf::from(path)
    };
    let (coming, given_up, old) = (beside(".new-1"), beside(".new-2"), beside(".old-3"));
    for file in [&coming, &given_up, &old] {
        std::fs::write(file, "a program").unwrap();
    }
    let yesterday = SystemTime::now() - Duration::from_secs(24 * 3600);
    let file = std::fs::File::options().write(true).open(&given_up);
    file.unwrap().set_modified(yesterday).unwrap();
    Program::at(&computer.installed).tidy();
    assert!(coming.exists());
    assert!(!given_up.exists() && !old.exists());
}
