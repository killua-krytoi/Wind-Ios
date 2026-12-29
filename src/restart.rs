//! Restarting Explorer the way installers do it (SPEC 8.8).

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::sleep;
use std::time::Duration;

use windows::Win32::Foundation::{FILETIME, HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::RestartManager::*;
use windows::Win32::System::SystemInformation::GetSystemWindowsDirectoryW;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::Shell::FOLDERID_LocalAppData;
use windows::Win32::UI::WindowsAndMessaging::{GetShellWindow, GetWindowThreadProcessId};
use windows::core::{Owned, PWSTR, Result};

use crate::shell::known_folder;

/// Takes a few seconds, up to fifteen: only with `ui::work`, and only from [`crate::app::App::restart_desktop`],
/// which closes our widgets first. Never leaves the user without a taskbar: whatever fails on the way, the last step
/// of SPEC 8.8 is always reached.
///
/// `between` is called while no Explorer runs.
pub fn restart_explorer(clear_icon_cache: bool, between: impl FnOnce()) -> Result<()> {
    AT_WORK.store(true, Ordering::SeqCst);
    let done = end_and_wait(clear_icon_cache, between);
    AT_WORK.store(false, Ordering::SeqCst);
    done
}

static AT_WORK: AtomicBool = AtomicBool::new(false);

/// Whether Explorer may be closed at the moment: if this process ended now, nobody would start it again.
pub fn is_at_work() -> bool {
    AT_WORK.load(Ordering::SeqCst)
}

fn end_and_wait(clear_icon_cache: bool, between: impl FnOnce()) -> Result<()> {
    _ = end_and_start(clear_icon_cache, between); // it went away by itself, or cannot be asked: what counts is that there is one in the end
    for _ in 0..50 {
        if has_shell() {
            return Ok(());
        }
        sleep(Duration::from_millis(100));
    }
    Command::new(explorer()).spawn()?;
    Ok(())
}

fn has_shell() -> bool {
    unsafe { !GetShellWindow().is_invalid() }
}

/// By its full path, or another program of that name could be found first.
fn explorer() -> PathBuf {
    let mut folder = [0; 260];
    let length = unsafe { GetSystemWindowsDirectoryW(Some(&mut folder)) } as usize;
    Path::new(&String::from_utf16_lossy(&folder[..length.min(260)])).join("explorer.exe")
}

/// A session of the restart manager, ended in any case.
struct Session(u32);

impl Drop for Session {
    fn drop(&mut self) {
        unsafe { _ = RmEndSession(self.0) }
    }
}

fn end_and_start(clear_icon_cache: bool, between: impl FnOnce()) -> Result<()> {
    unsafe {
        let mut id = 0;
        GetWindowThreadProcessId(GetShellWindow(), Some(&mut id));
        let process = Owned::new(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE | PROCESS_TERMINATE, false, id)?);
        let explorer = RM_UNIQUE_PROCESS { dwProcessId: id, ProcessStartTime: started(*process)? };

        let (mut session, mut key) = (0, [0; CCH_RM_SESSION_KEY as usize + 1]);
        RmStartSession(&mut session, None, PWSTR(key.as_mut_ptr())).ok()?;
        let session = Session(session);
        // Failures of these are not looked at: what they leave undone is done by waiting here and by the caller.
        _ = RmRegisterResources(session.0, None, Some(&[explorer]), None);
        _ = RmShutdown(session.0, 0, None);
        wait_or_kill(*process, 5000);
        if clear_icon_cache {
            _ = known_folder(&FOLDERID_LocalAppData).map(|folder| clear(&Path::new(&folder).join(r"Microsoft\Windows\Explorer")));
        }
        between();
        _ = RmRestart(session.0, None, None);
    }
    Ok(())
}

fn started(process: HANDLE) -> Result<FILETIME> {
    let (mut start, mut end, mut kernel, mut user) = Default::default();
    unsafe { GetProcessTimes(process, &mut start, &mut end, &mut kernel, &mut user)? };
    Ok(start)
}

/// A leftover of the old Explorer would keep answering for the desktop it no longer has.
fn wait_or_kill(process: HANDLE, milliseconds: u32) {
    unsafe {
        if WaitForSingleObject(process, milliseconds) != WAIT_OBJECT_0 {
            _ = TerminateProcess(process, 1);
            WaitForSingleObject(process, 5000);
        }
    }
}

/// Windows builds these files anew. Those another program has open stay.
fn clear(cache: &Path) {
    for entry in std::fs::read_dir(cache).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().to_lowercase();
        if name.starts_with("iconcache_") && name.ends_with(".db") {
            _ = std::fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::place::TestFolder;
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::process::CommandExt;

    #[test]
    fn only_the_icon_cache_is_deleted() {
        use std::os::windows::fs::OpenOptionsExt;
        let folder = TestFolder::new();
        for name in ["iconcache_16.db", "IconCache_idx.db", "iconcache_open.db", "thumbcache_16.db", "iconcache_16.txt"] {
            std::fs::write(folder.join(name), "").unwrap();
        }
        let _open = std::fs::OpenOptions::new().read(true).share_mode(1).open(folder.join("iconcache_open.db")).unwrap();
        clear(&folder);
        let mut left: Vec<_> = std::fs::read_dir(&*folder).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        left.sort();
        assert_eq!(left, ["iconcache_16.txt", "iconcache_open.db", "thumbcache_16.db"]);
        clear(&folder.join("none"));
    }

    /// With a process of the test, never with Explorer.
    #[test]
    fn a_process_that_does_not_end_is_killed() {
        let wait = |seconds: &str| Command::new("ping").args(["-n", seconds, "127.0.0.1"]).creation_flags(CREATE_NO_WINDOW.0).stdout(std::process::Stdio::null()).spawn().unwrap();
        let mut slow = wait("60");
        let handle = HANDLE(slow.as_raw_handle());
        let start = started(handle).unwrap();
        assert!((start.dwHighDateTime, start.dwLowDateTime) != (0, 0));
        wait_or_kill(handle, 100);
        assert_eq!(slow.try_wait().unwrap().unwrap().code(), Some(1));
        let mut quick = wait("1");
        wait_or_kill(HANDLE(quick.as_raw_handle()), 5000);
        assert_eq!(quick.try_wait().unwrap().unwrap().code(), Some(0));
    }

    #[test]
    fn explorer_is_the_one_of_windows() {
        assert!(explorer().is_absolute() && explorer().exists());
    }
}
