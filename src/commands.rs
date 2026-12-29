//! The commands of SPEC 5, and the way of a process that only passes one on.

use windows::Win32::Foundation::{E_INVALIDARG, POINT};
use windows::Win32::System::LibraryLoader::{LOAD_LIBRARY_SEARCH_SYSTEM32, SetDefaultDllDirectories};
use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
use windows::core::Result;

use crate::app::App;
use crate::bulk::{self, Task};
use crate::place::Place;
use crate::shell::Com;
use crate::system::{self, Instance};
use crate::{install, ui};

/// Of the mutex and the pipe. The C# version has the same.
pub const NAME: &str = "IosFolders";

/// The whole program; gives its exit code.
pub fn run(arguments: &[String]) -> i32 {
    let words: Vec<&str> = arguments.iter().map(String::as_str).collect();
    let done = match words[..] {
        [] => with_shell(install::ask_and_install),
        ["install", ..] => with_shell(install::install),
        ["uninstall", ..] => with_shell(install::uninstall),
        ["shared-icons-on", ref rest @ ..] => return shared(true, rest),
        ["shared-icons-off", ref rest @ ..] => return shared(false, rest),
        ["work", ref rest @ ..] => std::process::exit(work(rest)), // all 32 bits of it, which `main` would cut short
        [command, ref rest @ ..] => pass_on(command, rest.first().copied().unwrap_or_default()),
    };
    match done {
        Ok(()) => 0,
        Err(error) => {
            ui::report(&error);
            2
        }
    }
}

fn with_shell(job: impl FnOnce(&Place) -> Result<()>) -> Result<()> {
    let _com = Com::start()?;
    job(&Place::real()?)
}

/// The parent looks only at the exit code. Its folder is open to every program of the user, so nothing is loaded from there.
fn shared(on: bool, arguments: &[&str]) -> i32 {
    let done = unsafe { SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32) }.and_then(|_| {
        let _com = Com::start()?;
        bulk::perform_shared(on, arguments)
    });
    if done.is_ok() { 0 } else { 2 }
}

fn work(arguments: &[&str]) -> i32 {
    let perform = || {
        let _com = Com::start()?;
        let place = Place::real()?;
        Task::parse(arguments, &place).ok_or(E_INVALIDARG)?.perform(&place)
    };
    bulk::exit_code(&perform())
}

/// Every opened folder starts this: no COM, no Direct2D, nothing slow before the message is away (check 50).
fn pass_on(command: &str, argument: &str) -> Result<()> {
    // Used when the folder is opened from a window of Explorer; on the desktop the panel grows out of the icon.
    let mut cursor = POINT::default();
    unsafe { _ = GetCursorPos(&mut cursor) };
    let message = [command, argument, &cursor.x.to_string(), &cursor.y.to_string()];
    match Instance::claim(NAME)? {
        Some(instance) => App::run(instance, message.map(str::to_owned).to_vec()),
        None => {
            _ = system::send(NAME, &message); // whoever was there has just gone, or hangs: nothing to tell the user
            Ok(())
        }
    }
}
