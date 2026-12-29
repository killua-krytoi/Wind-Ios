//! Slow work on many icons, in processes of its own (SPEC 6.5, 6.7, 11).
//!
//! Why not a thread: the shell keeps 256 KB for every large icon it has loaded until the process ends (23 MB for a full desktop,
//! measured), and measuring the wallpaper takes a picture of the whole desktop. A child takes all of it along when it ends,
//! and one that hangs on Explorer can be given up.
//!
//! The child is this program with the hidden command `work`. It neither claims the mutex nor listens to the pipe.
//! It ends with the resident. Otherwise a child left behind would keep `IosFolders.exe` open, and installing or deleting the program would fail.

use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::atomic::{AtomicU32, Ordering};

use windows::Win32::Foundation::*;
use windows::Win32::Security::Authorization::{ConvertSidToStringSidW, ConvertStringSidToSidW};
use windows::Win32::Security::{GetTokenInformation, PSID, TOKEN_QUERY, TOKEN_USER, TokenUser};
use windows::Win32::System::JobObjects::*;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::{Error, HRESULT, Owned, PWSTR, Result, w};

use crate::gfx::Gfx;
use crate::place::Place;
use crate::shell::{known_folder, wide};
use crate::{folder, tiles, ui};

#[derive(Clone, Debug, PartialEq)]
pub enum Task {
    /// `work on <event>`: iOS icons on. Draws them at once and changes nothing before this event is set, see [`Ready`].
    On(String),
    /// `work off`: also finishes what was interrupted. "Changed" says whether anything had to be put back.
    Off,
    /// `work refresh [names]`: measures the wallpaper, brings tiles up to date, then the icons of these folders on the desktop;
    /// none stands for all. Too many names for a command line also become "all". Names of files or of what is gone are fine:
    /// `folder::update_all` passes over them.
    Refresh(Vec<PathBuf>),
}

/// Exit code for "done, and something has changed"; 0 is "done". Not 1, with which the task manager ends a process.
/// Failures are HRESULTs, so that the user gets to read the reason.
const CHANGED: i32 = 10;

pub(crate) fn exit_code(done: &Result<bool>) -> i32 {
    match done {
        Ok(false) => 0,
        Ok(true) => CHANGED,
        Err(error) if error.code().is_err() => error.code().0,
        Err(_) => E_FAIL.0,
    }
}

fn outcome(exit_code: u32) -> Result<bool> {
    match exit_code as i32 {
        0 => Ok(false),
        CHANGED => Ok(true),
        code if code < 0 => Err(HRESULT(code).into()),
        _ => Err(E_FAIL.into()),
    }
}

impl Task {
    /// What follows `work` on the command line.
    pub fn arguments(&self) -> Vec<String> {
        const LONGEST: usize = 30_000; // Windows takes 32,767 characters, the path of the program among them
        let mut arguments = vec![match self { Self::On(_) => "on", Self::Off => "off", Self::Refresh(_) => "refresh" }.to_owned()];
        if let Self::On(event) = self {
            arguments.push(event.clone());
        }
        if let Self::Refresh(folders) = self {
            // None if one of the names is no proper text: it could not be passed on.
            let names: Option<Vec<_>> = folders.iter().map(|f| f.file_name()?.to_str().map(str::to_owned)).collect();
            let names = names.unwrap_or_default();
            if names.iter().map(|n| n.encode_utf16().count() + 3).sum::<usize>() < LONGEST {
                arguments.extend(names);
            }
        }
        arguments
    }

    /// Plain names, which stand for something right on the desktop: anything with a path, `..` or a colon makes it None.
    pub fn parse(arguments: &[&str], place: &Place) -> Option<Self> {
        match arguments {
            ["on", event] => Some(Self::On(event.to_string())),
            ["off"] => Some(Self::Off),
            ["refresh", names @ ..] => {
                // Windows takes no notice of dots and blanks at the end, so `.. ` would lead out as well.
                let plain = |name: &&str| !name.trim_matches(['.', ' ']).is_empty() && !name.contains(['\\', '/', ':']);
                names.iter().all(plain).then(|| Self::Refresh(names.iter().map(|n| place.desktop.join(n)).collect()))
            }
            _ => None,
        }
    }

    /// In the child: `tiles::turn_on` and so on, then `folder::update_all`. True if something has changed.
    /// The folders are seen to even if the tiles have failed.
    pub fn perform(&self, place: &Place) -> Result<bool> {
        let gfx = Gfx::new()?;
        let done = match self {
            Self::On(event) => {
                let agreed = unsafe { Owned::new(OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, false, &wide(event))?) };
                tiles::turn_on(place, || if unsafe { WaitForSingleObject(*agreed, INFINITE) } == WAIT_OBJECT_0 { Ok(()) } else { Err(Error::from_thread()) }).map(|_| true)
            }
            Self::Off => tiles::turn_off(place),
            Self::Refresh(folders) => tiles::refresh(place, !folders.is_empty()).map(|_| false),
        };
        match self {
            Self::Refresh(folders) if !folders.is_empty() => folder::update_all(place, &gfx, folders),
            _ => folder::update_all(place, &gfx, &folder::on_desktop(place)),
        }
        // After the other two Explorer is restarted, and nobody has to wait until the old one has seen everything.
        if matches!(self, Self::Refresh(_)) {
            flush(&place.desktop);
        }
        done
    }

    /// In the resident: starts the child without a window and waits, on a worker thread, up to three minutes; then it is ended,
    /// which every step of SPEC 11.3 allows, and ERROR_TIMEOUT tells it from other failures.
    ///
    /// `switching` of [`crate::app::App`] belongs to switching and applying alone: a refresh in the background must not take it,
    /// or a click of the user would be refused meanwhile. Children wait for each other by [`crate::tiles::LOCK`].
    ///
    /// Call it through `App::in_child`, which keeps the layout from being written meanwhile.
    pub async fn run(self) -> Result<bool> {
        ui::work(move || outcome(self.start()?.wait(3 * 60_000)?)).await
    }

    fn start(&self) -> Result<Child> {
        let mut words = vec![program()?.to_string_lossy().into_owned(), "work".to_owned()];
        words.extend(self.arguments());
        Child::start(&command_line(&words))
    }
}

/// A child that turns icons on and draws them while the user still reads the administrator prompt. Dropped before [`Ready::go`],
/// it ends and has changed nothing.
pub struct Ready {
    child: Child,
    agreed: Owned<HANDLE>,
}

// SAFETY: handles may be used and closed by any thread.
unsafe impl Send for Ready {}

impl Ready {
    pub async fn start() -> Result<Self> {
        ui::work(|| {
            static COUNT: AtomicU32 = AtomicU32::new(0);
            let name = format!(r"Local\IosFoldersAgreed-{}-{}", std::process::id(), COUNT.fetch_add(1, Ordering::Relaxed));
            let agreed = unsafe { Owned::new(CreateEventW(None, true, false, &wide(&name))?) };
            Ok(Self { child: Task::On(name).start()?, agreed })
        })
        .await
    }

    /// The user has said yes. Waits as [`Task::run`] does, and has to be called through `App::in_child`, too.
    pub async fn go(self) -> Result<bool> {
        unsafe { SetEvent(*self.agreed)? };
        ui::work(move || outcome(self.child.wait(3 * 60_000)?)).await
    }
}

/// What the shell was told has to reach Explorer before this process ends.
fn flush(desktop: &Path) {
    unsafe { SHChangeNotify(SHCNE_UPDATEITEM, SHCNF_PATHW | SHCNF_FLUSH, Some(wide(desktop).as_ptr() as _), None) }
}

/// This program. Fails in the tests, where it would be the tests.
fn program() -> Result<PathBuf> {
    if cfg!(test) { Err(E_NOTIMPL.into()) } else { Ok(std::env::current_exe()?) }
}

// ---- processes

/// As every program takes a command line apart: a backslash stands for itself, except before a quote.
pub(crate) fn command_line<S: AsRef<str>>(words: &[S]) -> String {
    let quoted = |word: &S| {
        let (mut quoted, mut slashes) = (String::from("\""), 0);
        for c in word.as_ref().chars() {
            if c == '"' {
                quoted.extend(std::iter::repeat_n('\\', slashes + 1)); // those before it twice, and one for the quote
            }
            slashes = if c == '\\' { slashes + 1 } else { 0 };
            quoted.push(c);
        }
        quoted.extend(std::iter::repeat_n('\\', slashes));
        quoted + "\""
    };
    words.iter().map(quoted).collect::<Vec<_>>().join(" ")
}

/// Starts a program that inherits nothing; gives the process and its first thread. Not with std, which cannot leave out the
/// busy cursor that Windows shows for every new program.
///
/// It gets the system folder to work in: whichever we were started in could not be deleted as long as it runs.
pub(crate) fn start(line: &str, how: PROCESS_CREATION_FLAGS) -> Result<(Owned<HANDLE>, Owned<HANDLE>)> {
    let mut line = wide(line).to_vec();
    line.push(0);
    let look = STARTUPINFOW { cb: size_of::<STARTUPINFOW>() as u32, dwFlags: STARTF_FORCEOFFFEEDBACK, ..Default::default() };
    let mut made = PROCESS_INFORMATION::default();
    unsafe {
        CreateProcessW(None, Some(PWSTR(line.as_mut_ptr())), None, None, false, how | CREATE_NO_WINDOW, None, &wide(known_folder(&FOLDERID_System)?), &look, &mut made)?;
        Ok((Owned::new(made.hProcess), Owned::new(made.hThread)))
    }
}

/// A process that ends when this is dropped, and also when our own process ends, however it does.
struct Child {
    process: Owned<HANDLE>,
    /// Windows ends everything in it when the last handle is closed.
    _job: Owned<HANDLE>,
}

// SAFETY: handles may be used and closed by any thread.
unsafe impl Send for Child {}

impl Child {
    fn start(line: &str) -> Result<Self> {
        unsafe {
            let job = Owned::new(CreateJobObjectW(None, None)?);
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            SetInformationJobObject(*job, JobObjectExtendedLimitInformation, &limits as *const _ as _, size_of_val(&limits) as u32)?;
            let (process, thread) = start(line, CREATE_SUSPENDED)?; // it does nothing before it is in the job
            if let Err(error) = AssignProcessToJobObject(*job, *process) {
                _ = TerminateProcess(*process, 2);
                return Err(error);
            }
            ResumeThread(*thread);
            Ok(Self { process, _job: job })
        }
    }

    /// Its exit code. After this time it is ended.
    fn wait(self, milliseconds: u32) -> Result<u32> {
        unsafe {
            match WaitForSingleObject(*self.process, milliseconds) {
                WAIT_OBJECT_0 => {
                    let mut code = 0;
                    GetExitCodeProcess(*self.process, &mut code)?;
                    Ok(code)
                }
                WAIT_TIMEOUT => {
                    _ = TerminateProcess(*self.process, 2);
                    WaitForSingleObject(*self.process, 5000); // until then it may still write files
                    Err(ERROR_TIMEOUT.into())
                }
                _ => Err(Error::from_thread()),
            }
        }
    }
}

// ---- with administrator rights

/// Runs `shared-icons-on|off "<install>" <SID>` with administrator rights and waits for it, on a worker thread.
/// False if the user said no (error 1223) or it failed. Folder and SID go along because the prompt may be answered with another account.
pub async fn as_administrator(place: &Place, on: bool) -> Result<bool> {
    let install = place.install.clone();
    ui::work(move || wait_for_administrator(&install, on)).await
}

/// The same where waiting is allowed.
pub(crate) fn wait_for_administrator(install: &Path, on: bool) -> Result<bool> {
    let program = wide(program()?);
    let command = if on { "shared-icons-on" } else { "shared-icons-off" };
    let arguments = wide(command_line(&[command, &install.to_string_lossy(), &present_user()?]));
    let mut what = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
        lpVerb: w!("runas"),
        lpFile: windows::core::PCWSTR(program.as_ptr()),
        lpParameters: windows::core::PCWSTR(arguments.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe {
        match ShellExecuteExW(&mut what) {
            Err(error) if error.code() == ERROR_CANCELLED.to_hresult() => return Ok(false),
            started => started?,
        }
        let process = Owned::new(what.hProcess);
        let mut code = 1;
        // The prompt is over by now. It cannot be ended with fewer rights than it has, only given up.
        match WaitForSingleObject(*process, 5 * 60_000) {
            WAIT_OBJECT_0 => {}
            WAIT_TIMEOUT => return Err(ERROR_TIMEOUT.into()),
            _ => return Err(Error::from_thread()),
        }
        GetExitCodeProcess(*process, &mut code)?;
        Ok(code == 0)
    }
}

/// In that process. The arguments come from a process with fewer rights: `arguments[0]` only says where settings and backdrops are read,
/// `arguments[1]` must be a valid SID, and nothing is written outside `<Shared>`, the public desktop and the two values of SPEC 4.2.
/// Without arguments (called by the C# version) the present user's folder and SID count.
pub fn perform_shared(on: bool, arguments: &[&str]) -> Result<()> {
    let (place, user) = on_behalf_of(arguments)?;
    if on { tiles::turn_on_shared(&place, &user)? } else { tiles::turn_off_shared(&place)? }
    flush(&place.public_desktop);
    Ok(())
}

fn on_behalf_of(arguments: &[&str]) -> Result<(Place, String)> {
    match arguments {
        [] => Ok((Place::real()?, present_user()?)),
        [install, user] if is_on_a_disk(install) && is_account(user) => Ok((Place { install: install.into(), ..Place::real()? }, user.to_string())),
        _ => Err(E_INVALIDARG.into()),
    }
}

/// Not on another computer, which would be shown the name of the administrator, and no pipe or device.
fn is_on_a_disk(folder: &str) -> bool {
    let folder = Path::new(OsStr::new(folder));
    folder.is_absolute() && matches!(folder.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_)))
}

/// The SID of a person: groups such as "everyone" must not get the right to redraw the shared icons.
fn is_account(sid: &str) -> bool {
    let mut found = PSID::default();
    let valid = unsafe { ConvertStringSidToSidW(&wide(sid), &mut found).map(|_| Owned::new(HLOCAL(found.0))) }.is_ok();
    valid && (sid.starts_with("S-1-5-21-") || sid.starts_with("S-1-12-1-")) // of this computer or a domain, or of Entra ID
}

/// The SID of whoever runs this process.
fn present_user() -> Result<String> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)?;
        let token = Owned::new(token);
        let mut buffer = [0u64; 16]; // a SID has 68 bytes at most
        let mut size = 0;
        GetTokenInformation(*token, TokenUser, Some(buffer.as_mut_ptr() as _), size_of_val(&buffer) as u32, &mut size)?;
        let user = &*(buffer.as_ptr() as *const TOKEN_USER);
        let mut text = PWSTR::null();
        ConvertSidToStringSidW(user.User.Sid, &mut text)?;
        let _free = Owned::new(HLOCAL(text.0 as _));
        Ok(String::from_utf16_lossy(text.as_wide()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::place::TestFolder;
    use crate::shell::{Com};

    /// As Windows takes a command line apart.
    fn words(line: &str) -> Vec<String> {
        unsafe {
            let mut count = 0;
            let words = CommandLineToArgvW(&wide(line), &mut count);
            let _free = Owned::new(HLOCAL(words as _));
            std::slice::from_raw_parts(words, count as usize).iter().map(|w| w.to_string().unwrap()).collect()
        }
    }

    #[test]
    fn tasks_come_back_from_the_command_line() {
        let folder = TestFolder::new();
        let place = folder.place();
        let on = |names: &[&str]| Task::Refresh(names.iter().map(|n| place.desktop.join(n)).collect());
        for task in [Task::On(r"Local\a-1".into()), Task::Off, on(&[]), on(&["Folder", "Folder 2", "a.b.lnk", "..a", "…", "it's & 100%"])] {
            let mut line = vec!["program".to_owned()];
            line.extend(task.arguments());
            let back = words(&command_line(&line));
            assert_eq!(back, line);
            let back: Vec<_> = back[1..].iter().map(String::as_str).collect();
            assert_eq!(Task::parse(&back, &place), Some(task));
        }
        for wrong in ["..", ".", "", " ", ".. ", r"..\x", r"a\b", "a/b", "C:", "C:x", "a:stream", r"\\server\x", r"C:\"] {
            assert_eq!(Task::parse(&["refresh", "good", wrong], &place), None, "{wrong}");
        }
        for wrong in [&[][..], &["On"], &["on"], &["on", "x", "y"], &["off", "x"], &["quit"]] {
            assert_eq!(Task::parse(wrong, &place), None);
        }
        assert_eq!(on(&vec!["a long name, again and again"; 2000]).arguments(), ["refresh"]);
        use std::os::windows::ffi::OsStringExt;
        let odd = std::ffi::OsString::from_wide(&[0xD800]);
        assert_eq!(Task::Refresh(vec![place.desktop.join(odd)]).arguments(), ["refresh"]);
    }

    #[test]
    fn quotes_and_backslashes_survive() {
        let odd = ["program", r"C:\with blank\", r#"say "yes""#, r#"\\"\"#, "", r"a\\b", "\t", r#"\""#];
        assert_eq!(words(&command_line(&odd)), odd);
    }

    #[test]
    fn exit_codes_tell_what_happened() {
        for done in [Ok(false), Ok(true), Err(E_ACCESSDENIED.into())] {
            assert_eq!(outcome(exit_code(&done) as u32), done);
        }
        assert!(outcome(exit_code(&Err(Error::empty())) as u32).is_err());
        for ended in [1, 2, 0xC0000005] {
            assert!(outcome(ended).is_err()); // by the task manager, by us, by a crash
        }
    }

    #[test]
    fn a_child_gives_its_exit_code_or_is_ended() {
        let _com = Com::start().unwrap();
        assert_eq!(Child::start("cmd.exe /c exit 10").unwrap().wait(20_000), Ok(10));
        assert!(Child::start("no-such-program.exe").is_err());

        let slow = Child::start("ping.exe -n 60 127.0.0.1").unwrap();
        let mut same = HANDLE::default();
        unsafe { DuplicateHandle(GetCurrentProcess(), *slow.process, GetCurrentProcess(), &mut same, 0, false, DUPLICATE_SAME_ACCESS).unwrap() };
        let same = unsafe { Owned::new(same) };
        assert_eq!(slow.wait(50), Err(ERROR_TIMEOUT.into()));
        assert_eq!(unsafe { WaitForSingleObject(*same, 0) }, WAIT_OBJECT_0);
    }

    /// Not a test: what the next one starts and ends.
    #[test]
    #[ignore = "a part of the next one"]
    fn parent() {
        let Some(file) = std::env::var_os("WIND_IOS_TEST_CHILD") else { return };
        let child = Child::start("ping.exe -n 60 127.0.0.1").unwrap();
        std::fs::write(file, unsafe { GetProcessId(*child.process) }.to_string()).unwrap();
        std::thread::sleep(std::time::Duration::from_secs(50));
    }

    /// Otherwise it would keep the program from being replaced (SPEC 6.8, check 54).
    #[test]
    fn a_child_ends_when_the_process_that_started_it_does() {
        let folder = TestFolder::new();
        let file = folder.join("child");
        let mut parent = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "bulk::tests::parent", "--ignored"])
            .env("WIND_IOS_TEST_CHILD", &file)
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let id = (0..200).find_map(|_| {
            std::thread::sleep(std::time::Duration::from_millis(50));
            std::fs::read_to_string(&file).ok()?.parse::<u32>().ok()
        });
        let child = id.map(|id| unsafe { Owned::new(OpenProcess(PROCESS_SYNCHRONIZE, false, id).unwrap()) });
        parent.kill().unwrap(); // the hard way, so nothing of it can tidy up
        parent.wait().unwrap();
        assert_eq!(unsafe { WaitForSingleObject(*child.expect("a child"), 5000) }, WAIT_OBJECT_0);
    }

    #[test]
    fn a_test_never_starts_itself() {
        assert!(program().is_err() && wait_for_administrator(Path::new(r"C:\"), true).is_err());
    }

    /// With iOS icons off and no folder of ours, so that nothing but the way through is tried: no registry, no drawing.
    #[test]
    fn refreshing_passes_over_what_is_gone_or_a_file() {
        let _com = Com::start().unwrap();
        let folder = TestFolder::new();
        let place = folder.place();
        std::fs::write(place.desktop.join("file.txt"), "").unwrap();
        for names in [&[][..], &["file.txt", "gone"]] {
            let mut arguments = vec!["refresh"];
            arguments.extend(names);
            assert_eq!(Task::parse(&arguments, &place).unwrap().perform(&place), Ok(false));
        }
        assert_eq!(std::fs::read_dir(&place.desktop).unwrap().count(), 1);
    }

    /// Only the checks: with proper arguments this would go on to the real public desktop.
    #[test]
    fn the_part_with_administrator_rights_trusts_nobody() {
        let _com = Com::start().unwrap();
        let me = present_user().unwrap();
        let (place, user) = on_behalf_of(&[r"C:\some where", &me]).unwrap();
        assert_eq!((place.install, user), (r"C:\some where".into(), me.clone()));
        assert_eq!(place.shared, Place::real().unwrap().shared);
        for wrong in ["", "me", "S-1", "S-1-5-21-x", "BA", "WD", "S-1-1-0", "S-1-5-32-545", "S-1-5-21-1-2-3-4 "] {
            assert_eq!(perform_shared(true, &[r"C:\some where", wrong]), Err(E_INVALIDARG.into()), "{wrong}");
        }
        for wrong in ["", "x", r"\x", "C:x", r"\\server\share\x", r"\\.\pipe\x", r"\\?\C:\x"] {
            assert_eq!(perform_shared(false, &[wrong, &me]), Err(E_INVALIDARG.into()), "{wrong}");
        }
        assert!(perform_shared(true, &[r"C:\x"]).is_err() && perform_shared(true, &[r"C:\x", &me, "x"]).is_err());
    }
}
