//! Installs and removes a stand-in for real, but in a folder of its own and
//! under another name in the registry.
#![cfg(windows)]

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use nerve_setup::{Home, Start};
use nerve_update::{Program, VERSION, Version};
use windows_registry::CURRENT_USER;

const STAND_IN: &str = env!("CARGO_BIN_EXE_stand-in-nerve");

struct Computer {
    dir: tempfile::TempDir,
    entry: String,
    home: Home,
}

impl Computer {
    fn new(name: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        // As in the folder of somebody called that.
        let user = dir.path().join("Мария & 100% 'x'");
        for folder in ["Desktop", "Start Menu", "Downloads"] {
            std::fs::create_dir_all(user.join(folder)).unwrap();
        }
        std::fs::copy(STAND_IN, user.join("Downloads/nerve-windows-x64.exe")).unwrap();
        let entry = format!(r"Software\Nerve-test-{}-{name}", std::process::id());
        let shortcuts = vec![
            user.join("Start Menu/Nerve.lnk"),
            user.join("Desktop/Nerve.lnk"),
        ];
        let home = Home::at(user.join("Programs/Nerve"), shortcuts, entry.clone());
        Self { dir, entry, home }
    }

    fn at(&self, path: &str) -> PathBuf {
        self.dir.path().join("Мария & 100% 'x'").join(path)
    }

    fn download(&self) -> Program {
        Program::at(self.at("Downloads/nerve-windows-x64.exe"))
    }

    fn install(&self) -> anyhow::Result<()> {
        self.home.install(&self.download(), &version())
    }

    fn said(&self, name: &str) -> String {
        let key = CURRENT_USER.open(&self.entry).unwrap();
        key.get_string(name).unwrap()
    }
}

impl Drop for Computer {
    fn drop(&mut self) {
        let _ = CURRENT_USER.remove_tree(&self.entry);
    }
}

fn version() -> Version {
    VERSION.parse().unwrap()
}

/// Where a shortcut leads, as the Explorer reads it. (Not `WScript.Shell`: it
/// knows only the letters of the system's own language.)
fn target(shortcut: &Path) -> String {
    let ask = "[Console]::OutputEncoding = [Text.Encoding]::UTF8; \
               $folder = (New-Object -ComObject Shell.Application).NameSpace($env:FOLDER); \
               $folder.ParseName('Nerve.lnk').GetLink.Path";
    let said = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", ask])
        .env("FOLDER", shortcut.parent().unwrap())
        .output()
        .unwrap();
    String::from_utf8(said.stdout).unwrap().trim().to_owned()
}

fn gone_soon(path: &Path) {
    let start = Instant::now();
    while path.exists() {
        assert!(start.elapsed() < Duration::from_secs(15), "{path:?} stays");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn it_is_there_like_any_other_program_and_goes_without_a_trace() {
    let computer = Computer::new("all");
    let (home, download) = (&computer.home, computer.download());
    let offer = Start::Offer { instead_of: None };
    assert_eq!(home.start(&download, &version(), false), offer);

    // A file that was downloaded carries a note about it. The installed one
    // is no download any more, or Windows would ask about it each time.
    let mut note = download.path().as_os_str().to_owned();
    note.push(":Zone.Identifier");
    std::fs::write(&note, "[ZoneTransfer]\r\nZoneId=3\r\n").unwrap();

    computer.install().unwrap();
    let program = computer.at("Programs/Nerve/nerve.exe");
    assert_eq!(home.program().version(), Some(version()));
    let mut note = program.as_os_str().to_owned();
    note.push(":Zone.Identifier");
    assert!(std::fs::metadata(note).is_err());
    let same = |path: &str| {
        let real = |path: &Path| std::fs::canonicalize(path).ok();
        real(Path::new(path)) == real(&program)
    };
    for shortcut in ["Start Menu/Nerve.lnk", "Desktop/Nerve.lnk"] {
        let to = target(&computer.at(shortcut));
        assert!(same(&to), "{shortcut} leads to {to:?}");
    }
    assert_eq!(computer.said("DisplayVersion"), VERSION);
    assert!(same(&computer.said("DisplayIcon")));
    let remove = computer.said("UninstallString");
    let remove = remove.strip_suffix("\" --uninstall").unwrap();
    assert!(same(remove.strip_prefix('"').unwrap()));

    // From now on, the download only leads there.
    assert_eq!(
        home.start(&download, &version(), false),
        Start::OpenInstalled
    );
    assert_eq!(home.start(&home.program(), &version(), false), Start::Open);

    home.remove().unwrap();
    gone_soon(&computer.at("Programs/Nerve"));
    assert!(computer.at("Programs").exists());
    for shortcut in ["Start Menu/Nerve.lnk", "Desktop/Nerve.lnk"] {
        assert!(!computer.at(shortcut).exists(), "{shortcut} stays");
    }
    assert!(CURRENT_USER.open(&computer.entry).is_err());
    assert!(download.path().exists(), "that isn't ours to delete");
    home.remove().expect("nothing left to remove is fine, too");
}

#[test]
fn a_new_version_takes_its_place_and_leaves_the_rest_alone() {
    let computer = Computer::new("again");
    computer.install().unwrap();
    std::fs::remove_file(computer.at("Desktop/Nerve.lnk")).unwrap();
    computer.install().unwrap();
    assert_eq!(computer.home.program().version(), Some(version()));
    let back = computer.at("Desktop/Nerve.lnk").exists();
    assert!(!back, "somebody had deleted the shortcut");

    // An update over the air changes the program alone.
    let key = CURRENT_USER.open(&computer.entry).unwrap();
    assert_eq!(key.get_string("DisplayVersion").unwrap(), VERSION);
    let next: Version = "9.9.9".parse().unwrap();
    computer.home.keep_up(&next);
    assert_eq!(computer.said("DisplayVersion"), "9.9.9");
}

#[test]
fn what_doesnt_start_is_not_installed() {
    let computer = Computer::new("broken");
    std::fs::write(computer.download().path(), "not a program").unwrap();
    let why = computer.install().unwrap_err();
    assert!(format!("{why:#}").contains("trying out"), "{why:#}");
    assert!(!computer.at("Programs/Nerve/nerve.exe").exists());
    assert!(!computer.at("Desktop/Nerve.lnk").exists());
    assert!(CURRENT_USER.open(&computer.entry).is_err());
}

#[test]
fn files_of_others_in_its_folder_stay() {
    let computer = Computer::new("others");
    computer.install().unwrap();
    let mine = computer.at("Programs/Nerve/mine.txt");
    std::fs::write(&mine, "mine").unwrap();
    computer.home.remove().unwrap();
    gone_soon(&computer.at("Programs/Nerve/nerve.exe"));
    // Installed again right away: nothing may delete that.
    computer.install().unwrap();
    std::thread::sleep(Duration::from_millis(2500));
    assert_eq!(computer.home.program().version(), Some(version()));
    assert_eq!(std::fs::read_to_string(&mine).unwrap(), "mine");
}
