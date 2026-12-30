//! What Windows has to do for it.
#![allow(unsafe_code)]

use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, ensure};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, WAIT_OBJECT_0, WPARAM};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoTaskMemFree, IPersistFile,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    QueryFullProcessImageNameW, WaitForSingleObject,
};
use windows::Win32::UI::Shell::{
    FOLDERID_Desktop, FOLDERID_Programs, FOLDERID_UserProgramFiles, IShellLinkW, KF_FLAG_CREATE,
    SHGetKnownFolderPath, ShellLink,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowThreadProcessId, IsHungAppWindow, IsIconic, IsWindowVisible,
    PostMessageW, SW_RESTORE, SetForegroundWindow, ShowWindow, WM_CLOSE,
};
use windows::core::{BOOL, GUID, HSTRING, Interface, PWSTR};
use windows_registry::CURRENT_USER;

/// No black window for a moment.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub struct Places {
    /// For programs of this user alone.
    pub programs: PathBuf,
    pub start_menu: Option<PathBuf>,
    /// Wherever it is: OneDrive likes to move it.
    pub desktop: Option<PathBuf>,
}

pub fn places() -> Option<Places> {
    Some(Places {
        programs: known_folder(&FOLDERID_UserProgramFiles)?,
        start_menu: known_folder(&FOLDERID_Programs),
        desktop: known_folder(&FOLDERID_Desktop),
    })
}

fn known_folder(id: &GUID) -> Option<PathBuf> {
    // SAFETY: the text it returns is ours, and freed once it's copied.
    unsafe {
        let text = SHGetKnownFolderPath(id, KF_FLAG_CREATE, None).ok()?;
        let path = text.to_string().ok().map(PathBuf::from);
        CoTaskMemFree(Some(text.as_ptr().cast()));
        path
    }
}

fn shell_link() -> windows::core::Result<IShellLinkW> {
    // SAFETY: that this thread may have done it already, in either way, is fine.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)
    }
}

pub fn make_shortcut(at: &Path, to: &Path) -> anyhow::Result<()> {
    let link = shell_link()?;
    // SAFETY: plain calls with texts that live long enough.
    unsafe {
        link.SetPath(&HSTRING::from(to))?;
        if let Some(folder) = to.parent() {
            link.SetWorkingDirectory(&HSTRING::from(folder))?;
        }
        link.cast::<IPersistFile>()?
            .Save(&HSTRING::from(at), true)?;
    }
    Ok(())
}

pub fn write_entry(
    entry: &str,
    texts: &[(&str, &str)],
    numbers: &[(&str, u32)],
) -> anyhow::Result<()> {
    let key = CURRENT_USER.create(entry)?;
    for (name, text) in texts {
        key.set_string(name, text)?;
    }
    for (name, number) in numbers {
        key.set_u32(name, *number)?;
    }
    Ok(())
}

pub fn entry_version(entry: &str) -> Option<String> {
    let key = CURRENT_USER.open(entry).ok()?;
    key.get_string("DisplayVersion").ok()
}

/// All that is below an entry goes with it. With a wrong name, that could be
/// everything there is.
fn may_go(entry: &str) -> bool {
    let name = entry
        .strip_prefix(r"Software\")
        .and_then(|rest| rest.rsplit('\\').next());
    name.is_some_and(|name| name.starts_with("Nerve"))
}

pub fn remove_entry(entry: &str) -> anyhow::Result<()> {
    ensure!(may_go(entry), "{entry:?} isn't an entry of Nerve's");
    if CURRENT_USER.open(entry).is_ok() {
        CURRENT_USER.remove_tree(entry)?;
    }
    Ok(())
}

/// A process, for as long as this lives.
struct Process(HANDLE);

impl Process {
    fn of(id: u32) -> Option<Self> {
        let access = PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE;
        // SAFETY: closed when dropped.
        unsafe { OpenProcess(access, false, id) }.ok().map(Self)
    }

    /// The file it was started from, under the name that it has now.
    fn file(&self) -> Option<PathBuf> {
        let mut path = [0u16; 1024];
        let mut length = path.len() as u32;
        let text = PWSTR(path.as_mut_ptr());
        // SAFETY: `length` says how much room there is, then how much is used.
        unsafe { QueryFullProcessImageNameW(self.0, PROCESS_NAME_WIN32, text, &mut length) }
            .ok()?;
        String::from_utf16(&path[..length as usize])
            .ok()
            .map(PathBuf::from)
    }

    fn ends_within(&self, time: Duration) -> bool {
        // SAFETY: the handle is valid.
        unsafe { WaitForSingleObject(self.0, time.as_millis() as u32) == WAIT_OBJECT_0 }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        // SAFETY: nobody else has it.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// The windows of other processes whose program is in `folder`. That's by the
/// folder alone, for an update renames the file of a running program.
fn windows_of(folder: &Path) -> Vec<(HWND, Process)> {
    unsafe extern "system" fn note(window: HWND, list: LPARAM) -> BOOL {
        // SAFETY: it's the list below, and nobody else uses it meanwhile.
        unsafe { (*(list.0 as *mut Vec<HWND>)).push(window) };
        true.into()
    }
    let Ok(folder) = std::fs::canonicalize(folder) else {
        return Vec::new();
    };
    let mut all: Vec<HWND> = Vec::new();
    // SAFETY: `note` is only called before this returns.
    let _ = unsafe { EnumWindows(Some(note), LPARAM(&raw mut all as isize)) };
    let from_there = |window: HWND| {
        let mut id = 0;
        // SAFETY: a window that is gone by now has no process.
        unsafe {
            if !IsWindowVisible(window).as_bool() {
                return None;
            }
            GetWindowThreadProcessId(window, Some(&mut id));
        }
        if id == 0 || id == std::process::id() {
            return None;
        }
        let process = Process::of(id)?;
        let its_folder = std::fs::canonicalize(process.file()?.parent()?).ok()?;
        (its_folder == folder).then_some((window, process))
    };
    all.into_iter().filter_map(from_there).collect()
}

/// As if somebody had closed their windows. Whether they are gone.
pub fn close_others(folder: &Path, within: Duration) -> bool {
    let until = Instant::now() + within;
    let open = windows_of(folder);
    for (window, _) in &open {
        // SAFETY: a message without content.
        let _ = unsafe { PostMessageW(Some(*window), WM_CLOSE, WPARAM(0), LPARAM(0)) };
    }
    open.iter()
        .all(|(_, process)| process.ends_within(until.saturating_duration_since(Instant::now())))
}

pub fn show_other(folder: &Path) -> bool {
    windows_of(folder).iter().any(|(window, _)| {
        // SAFETY: plain calls; the window may be gone by now.
        unsafe {
            // One that doesn't answer is of no use to anyone.
            if IsHungAppWindow(*window).as_bool() {
                return false;
            }
            if IsIconic(*window).as_bool() {
                let _ = ShowWindow(*window, SW_RESTORE);
            }
            // Windows may only let it blink in the taskbar instead. It's still
            // the one to use.
            let _ = SetForegroundWindow(*window);
        }
        true
    })
}

/// Windows doesn't let a running program delete its own file, so something else
/// has to once it has ended. Anything in the folder that isn't ours stays.
pub fn delete_soon(folder: &Path, file: &str) -> anyhow::Result<()> {
    if !folder.exists() {
        return Ok(());
    }
    let (around, name) = folder
        .parent()
        .zip(folder.file_name().and_then(|n| n.to_str()))
        .context("the folder has no name")?;
    let system = PathBuf::from(std::env::var_os("SystemRoot").context("no Windows folder")?)
        .join("System32");
    let ping = system.join("ping.exe");
    // Names of ours only, and relative: a path may have any character in it.
    // One round takes a second. It must not go on once the files are gone:
    // somebody may install Nerve again right away.
    let command = format!(
        "for /L %i in (1,1,60) do @(del /F /Q {name}\\{file} {name}\\{file}.old-* \
         {name}\\{file}.new-* & rmdir {name} & if not exist {name}\\{file}* exit \
         & \"{}\" -n 2 127.0.0.1)",
        ping.display()
    );
    Command::new(system.join("cmd.exe"))
        .raw_arg(format!("/D /S /C \"{command}\""))
        .current_dir(around)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only asks: a mistake in a test that removes them would be a bad one.
    #[test]
    fn nothing_else_goes_from_the_registry() {
        let list = r"Software\Microsoft\Windows\CurrentVersion\Uninstall";
        assert!(may_go(&format!(r"{list}\Nerve")));
        for entry in [
            "",
            "Nerve",
            "Software",
            r"Software\",
            r"Software\Nerve\",
            list,
        ] {
            assert!(!may_go(entry), "{entry:?}");
        }
    }
}
