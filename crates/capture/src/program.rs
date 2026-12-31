//! Which program a window belongs to, and which of its processes play sound.

#![allow(unsafe_code)]

use std::collections::HashMap;

use anyhow::{Context, bail, ensure};
use wasapi::{DeviceEnumerator, Direction};
use windows::Win32::Foundation::{CloseHandle, HWND};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowExW, GetClassNameW, GetShellWindow, GetWindowThreadProcessId,
};
use windows::core::w;

/// The process that this window belongs to, to record it and all it started.
/// Fails if the people in the call would hear themselves.
pub fn of_window(id: u64) -> anyhow::Result<u32> {
    let window = HWND(id as usize as *mut _);
    let program = process_of(behind_the_frame(window)?)?;
    // Everything started from the desktop counts as started by it.
    let desktop = process_of(unsafe { GetShellWindow() }).ok();
    ensure!(desktop != Some(program), "this window plays none");
    let me = std::process::id();
    ensure!(program != me, "everyone in the call would hear themselves");
    if generations(me, program, &parents()?).is_some() {
        bail!(
            "Nerve was opened from this program, so everyone in the call would hear themselves. \
             Close Nerve, open it from its folder and share again"
        );
    }
    Ok(program)
}

fn process_of(window: HWND) -> anyhow::Result<u32> {
    let mut process = 0;
    unsafe { GetWindowThreadProcessId(window, Some(&mut process)) };
    ensure!(process != 0, "the window is gone");
    Ok(process)
}

/// Programs from Microsoft's store have their window inside one of Windows'.
fn behind_the_frame(window: HWND) -> anyhow::Result<HWND> {
    let mut class = [0; 64];
    let length = unsafe { GetClassNameW(window, &mut class) };
    if String::from_utf16_lossy(&class[..length.max(0) as usize]) != "ApplicationFrameWindow" {
        return Ok(window);
    }
    unsafe { FindWindowExW(Some(window), None, w!("Windows.UI.Core.CoreWindow"), None) }
        .context("Windows doesn't say which program this window belongs to")
}

/// Which process started which: child to parent.
fn parents() -> anyhow::Result<HashMap<u32, u32>> {
    let all = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }
        .context("listing the running programs")?;
    let mut parents = HashMap::new();
    let mut process = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut more = unsafe { Process32FirstW(all, &mut process) };
    while more.is_ok() {
        parents.insert(process.th32ProcessID, process.th32ParentProcessID);
        more = unsafe { Process32NextW(all, &mut process) };
    }
    let _ = unsafe { CloseHandle(all) };
    Ok(parents)
}

/// 1 if `program` started `process`, 2 if something did that it started, and
/// so on; none if it has nothing to do with it. Windows uses the numbers of
/// ended processes again, so this may find something too often.
fn generations(process: u32, program: u32, parents: &HashMap<u32, u32>) -> Option<usize> {
    let mut now = process;
    // The numbers may lead in a circle.
    for generation in 1..=parents.len() {
        now = *parents.get(&now)?;
        if now == program {
            return Some(generation);
        }
    }
    None
}

/// The processes to record besides `program` to hear all of it. Windows'
/// "process tree" is only a process and what it started itself. That's enough
/// for games and browsers, but whatever shows its pages with Windows' built-in
/// Edge (WhatsApp, Teams) plays its sound one generation further down.
pub fn further_down(program: u32) -> anyhow::Result<Vec<u32>> {
    Ok(apart(program, playing()?, &parents()?))
}

fn apart(program: u32, playing: Vec<u32>, parents: &HashMap<u32, u32>) -> Vec<u32> {
    let below = playing.into_iter();
    let mut below: Vec<_> = below
        .filter_map(|p| Some((generations(p, program, parents)?, p)))
        .collect();
    below.sort();
    let mut recorded = vec![program];
    for (_, process) in below {
        if !recorded.contains(&process) && !recorded.contains(&parents[&process]) {
            recorded.push(process);
        }
    }
    recorded.split_off(1)
}

/// Every process that has opened a speaker, playing or not.
fn playing() -> anyhow::Result<Vec<u32>> {
    let mut playing = Vec::new();
    for speaker in &DeviceEnumerator::new()?.get_device_collection(Direction::Render)? {
        let sessions = speaker?.get_iaudiosessionmanager()?;
        let sessions = &sessions.get_audiosessionenumerator()?;
        // One that is ending may not say any more whose it was.
        playing.extend(
            sessions
                .into_iter()
                .filter_map(|s| s.ok()?.get_process_id().ok()),
        );
    }
    Ok(playing)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn who_started_whom() {
        // 1 the desktop, 2 a browser, 3 Nerve, 4 a game; 6 and 7 in a circle.
        let parents = HashMap::from([(1, 0), (2, 1), (3, 2), (4, 1), (6, 7), (7, 6)]);
        assert_eq!(generations(3, 2, &parents), Some(1));
        assert_eq!(generations(3, 1, &parents), Some(2));
        assert_eq!(generations(3, 4, &parents), None);
        assert_eq!(generations(2, 3, &parents), None, "the other way round");
        assert_eq!(generations(6, 1, &parents), None);
    }

    #[test]
    fn nothing_is_recorded_twice() {
        // 10 the program; 20 → 30 → 40 → 50 each started the next; 31 like 30.
        let parents = [
            (10, 1),
            (20, 10),
            (30, 20),
            (31, 20),
            (40, 30),
            (50, 40),
            (99, 1),
        ];
        let parents = HashMap::from(parents);
        let apart = |playing: &[u32]| apart(10, playing.to_vec(), &parents);
        assert_eq!(apart(&[]), []);
        assert_eq!(
            apart(&[10, 20, 99, 7]),
            [],
            "comes with the program, or isn't its"
        );
        assert_eq!(apart(&[30, 30]), [30], "on two speakers");
        assert_eq!(apart(&[31, 30]), [30, 31]);
        assert_eq!(apart(&[40, 30]), [30], "40 comes with 30");
        assert_eq!(apart(&[50, 40, 30]), [30, 50]);
        assert_eq!(apart(&[40]), [40]);
    }

    #[test]
    fn this_test_was_started_by_someone() {
        let me = std::process::id();
        let parents = parents().unwrap();
        let parent = parents[&me];
        assert_eq!(generations(me, parent, &parents), Some(1));
        assert_eq!(generations(parent, me, &parents), None);
    }

    #[test]
    fn a_window_that_is_gone_has_no_program() {
        assert!(of_window(0).is_err());
    }
}
