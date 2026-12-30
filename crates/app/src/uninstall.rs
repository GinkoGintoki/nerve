//! Version 0.2.7 could install itself on Windows. Nerve no longer does that,
//! but whoever has it that way can still remove it: Windows' list of apps
//! starts `nerve.exe --uninstall`. An installed one goes on updating itself.

use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, ensure};

pub const ARGUMENT: &str = "--uninstall";
const FILE: &str = "nerve.exe";
const ENTRY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\Nerve";
/// No black window for a moment.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Remove the installed Nerve that this program is. The sign-in and settings
/// stay.
pub fn run() -> anyhow::Result<()> {
    let program = std::env::current_exe()?;
    let folder = program.parent().context("no folder")?;
    // Started by hand somewhere else, it must not delete anything there.
    ensure!(
        folder.ends_with(r"Programs\Nerve"),
        "this Nerve isn't installed: just delete the file"
    );
    let start_menu = r"Microsoft\Windows\Start Menu\Programs";
    let shortcuts: Vec<PathBuf> = [
        dirs::desktop_dir(),
        dirs::config_dir().map(|dir| dir.join(start_menu)),
    ]
    .into_iter()
    .flatten()
    .map(|dir| dir.join("Nerve.lnk"))
    .collect();
    close_others()?;
    remove(folder, &shortcuts, ENTRY)
}

/// One of Windows' own programs, wherever Windows is.
fn system(program: &str) -> anyhow::Result<Command> {
    let windows = std::env::var_os("SystemRoot").context("no Windows folder")?;
    let mut command = Command::new(Path::new(&windows).join("System32").join(program));
    command
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    Ok(command)
}

/// As if somebody had closed their windows, and by force if that doesn't help.
fn close_others() -> anyhow::Result<()> {
    let all_but_this = format!("PID ne {}", std::process::id());
    let close = |how: &[&str]| -> anyhow::Result<()> {
        let mut command = system("taskkill.exe")?;
        command.args(how).args(["/IM", FILE, "/FI", &all_but_this]);
        command.status().context("closing Nerve")?;
        Ok(())
    };
    close(&[])?;
    std::thread::sleep(Duration::from_secs(3));
    close(&["/F"])
}

fn remove(folder: &Path, shortcuts: &[PathBuf], entry: &str) -> anyhow::Result<()> {
    for shortcut in shortcuts {
        let _ = std::fs::remove_file(shortcut);
    }
    // The program first: without the entry, nobody could try again.
    delete_soon(folder)?;
    system("reg.exe")?
        .args(["delete", entry, "/f"])
        .status()
        .context("the list of apps")?;
    Ok(())
}

/// Windows doesn't let a running program delete its own file, so something else
/// has to once it has ended. Anything in the folder that isn't ours stays.
fn delete_soon(folder: &Path) -> anyhow::Result<()> {
    let (around, name) = folder
        .parent()
        .zip(folder.file_name().and_then(|name| name.to_str()))
        .context("the folder has no name")?;
    // Names of ours only, and relative: a path may have any character in it.
    // One round takes a second.
    let command = format!(
        "for /L %i in (1,1,60) do @(del /F /Q {name}\\{FILE} {name}\\{FILE}.old-* \
         {name}\\{FILE}.new-* & rmdir {name} & if not exist {name}\\{FILE}* exit \
         & %SystemRoot%\\System32\\ping.exe -n 2 127.0.0.1)"
    );
    system("cmd.exe")?
        .raw_arg(format!("/D /S /C \"{command}\""))
        .current_dir(around)
        .spawn()
        .context("removing the program")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    /// Closing the others isn't part of it: whoever runs the tests may be using
    /// Nerve.
    #[test]
    fn an_installed_one_goes_and_files_of_others_stay() {
        let dir = tempfile::tempdir().unwrap();
        // As in the folder of somebody called that.
        let user = dir.path().join("Мария & 100% 'x'");
        let folder = user.join(r"Programs\Nerve");
        std::fs::create_dir_all(&folder).unwrap();
        let file = |path: PathBuf| {
            std::fs::write(&path, "content").unwrap();
            path
        };
        let ours = [
            file(folder.join(FILE)),
            file(folder.join("nerve.exe.old-1.exe")),
        ];
        let shortcuts = [file(user.join("Nerve.lnk")), user.join("not-there.lnk")];
        let mine = file(folder.join("mine.txt"));
        let entry = format!(r"HKCU\Software\Nerve-test-{}", std::process::id());
        let reg = |what: &str, more: &[&str]| {
            let mut command = system("reg.exe").unwrap();
            command.args([what, &entry]).args(more);
            command.status().unwrap().success()
        };
        assert!(reg("add", &["/v", "DisplayName", "/d", "Nerve", "/f"]));
        assert!(reg("query", &[]));

        let gone = |path: &Path| {
            let start = Instant::now();
            while path.exists() {
                assert!(start.elapsed().as_secs() < 15, "{path:?} stays");
                std::thread::sleep(Duration::from_millis(50));
            }
        };
        remove(&folder, &shortcuts, &entry).unwrap();
        ours.iter().chain(&shortcuts).for_each(|path| gone(path));
        assert!(!reg("query", &[]));
        assert!(mine.exists());

        std::fs::remove_file(mine).unwrap();
        remove(&folder, &shortcuts, &entry).expect("once more is fine, too");
        gone(&folder);
        assert!(user.join("Programs").exists());
    }

    #[test]
    fn a_program_that_isnt_installed_removes_nothing() {
        let why = run().unwrap_err();
        assert!(why.to_string().contains("isn't installed"), "{why:#}");
    }
}
