//! What the program hears and reads apart from the shell: accessibility events, changes in a folder,
//! commands from later processes, the registry.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::marker::PhantomData;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::rc::Rc;
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::*;
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Pipes::*;
use windows::Win32::System::Registry::*;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow, GetWindowThreadProcessId, WINEVENT_OUTOFCONTEXT};
use windows::core::{Error, Owned, Result};

use crate::shell::wide;

// ---- accessibility events

pub struct Event {
    pub kind: u32,
    pub window: HWND,
    pub object: i32,
    pub child: i32,
}

type Heard = Rc<dyn Fn(&Event)>;
thread_local!(static LISTENERS: RefCell<HashMap<isize, Heard>> = RefCell::default());

/// Hears accessibility events while this thread fetches messages. Nothing is loaded into other programs.
pub struct Listener(Vec<HWINEVENTHOOK>);

impl Listener {
    /// From everywhere, or only from the thread that `of` belongs to: that wakes the program far less often,
    /// but has to be done anew when Explorer has restarted. Windows of other programs that open or come to the front
    /// are heard only from everywhere.
    pub fn new(kinds: &[u32], of: Option<HWND>, heard: impl Fn(&Event) + 'static) -> Result<Self> {
        let heard: Heard = Rc::new(heard);
        let mut process = 0;
        let thread = match of {
            Some(window) => unsafe { GetWindowThreadProcessId(window, Some(&mut process)) },
            None => 0,
        };
        let mut hooks = Self(vec![]);
        for &kind in kinds {
            let hook = unsafe { SetWinEventHook(kind, kind, None, Some(on_event), process, thread, WINEVENT_OUTOFCONTEXT) };
            if hook.is_invalid() {
                return Err(Error::from_thread());
            }
            hooks.0.push(hook);
            LISTENERS.with_borrow_mut(|l| l.insert(hook.0 as isize, heard.clone()));
        }
        Ok(hooks)
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        for hook in &self.0 {
            unsafe { _ = UnhookWinEvent(*hook) };
            let gone = LISTENERS.with_borrow_mut(|l| l.remove(&(hook.0 as isize)));
            drop(gone); // outside the borrow: it may own another listener
        }
    }
}

unsafe extern "system" fn on_event(hook: HWINEVENTHOOK, kind: u32, window: HWND, object: i32, child: i32, _thread: u32, _time: u32) {
    // Not borrowed during the call: it may start or stop listening, or be interrupted by the next event.
    let heard = LISTENERS.with_borrow(|l| l.get(&(hook.0 as isize)).cloned());
    if let Some(heard) = heard {
        heard(&Event { kind, window, object, child });
    }
}

// ---- changes in a folder

/// Files and folders that appear, vanish or are renamed in a folder or below it. Stops when dropped.
pub struct Watcher {
    stop: Arc<OwnedHandle>,
    thread: Option<JoinHandle<()>>,
}

fn event() -> Result<OwnedHandle> {
    unsafe { Ok(OwnedHandle::from_raw_handle(CreateEventW(None, true, false, None)?.0)) }
}

fn raw(handle: &impl AsRawHandle) -> HANDLE {
    HANDLE(handle.as_raw_handle())
}

impl Watcher {
    /// `changed` runs on a thread of its own, so it goes on during menus and dragging; it should only post a message.
    /// It gets paths relative to the folder, or none at all when there were too many to tell: then look at everything.
    pub fn new(folder: &Path, mut changed: impl FnMut(Vec<String>) + Send + 'static) -> Result<Self> {
        let folder = OpenOptions::new()
            .access_mode(FILE_LIST_DIRECTORY.0)
            .custom_flags((FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED).0)
            .open(folder)?; // shared for everything, so the folder can still be renamed or deleted
        let (stop, ready) = (Arc::new(event()?), event()?);
        let stopped = stop.clone();
        let (started, start) = mpsc::channel();
        let thread = std::thread::Builder::new().stack_size(128 * 1024).spawn(move || {
            let mut buffer = vec![0u32; 16 * 1024]; // the names have to begin at whole DWORDs
            let mut started = Some(started);
            loop {
                let mut state = OVERLAPPED { hEvent: raw(&ready), ..Default::default() };
                let begun = unsafe {
                    ReadDirectoryChangesW(raw(&folder), buffer.as_mut_ptr() as _, size_of_val(&buffer[..]) as u32, true,
                        FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_DIR_NAME, None, Some(&mut state), None)
                };
                let failed = begun.is_err();
                if let Some(started) = started.take() {
                    _ = started.send(begun);
                }
                if failed {
                    return; // the folder is gone
                }
                let mut length = 0;
                let stopping = unsafe { WaitForMultipleObjects(&[raw(&*stopped), raw(&ready)], false, INFINITE) } == WAIT_OBJECT_0;
                if stopping {
                    unsafe { _ = CancelIoEx(raw(&folder), Some(&state)) };
                }
                // Even after cancelling: until this returns Windows may write into the buffer.
                let result = unsafe { GetOverlappedResult(raw(&folder), &state, &mut length, true) };
                match result {
                    _ if stopping => return,
                    Ok(()) => changed(names(&buffer[..(length as usize).div_ceil(4)])),
                    Err(e) if e.code() == ERROR_NOTIFY_ENUM_DIR.to_hresult() => changed(vec![]),
                    Err(_) => return,
                }
            }
        })?;
        let watcher = Self { stop, thread: Some(thread) };
        start.recv().unwrap_or_else(|_| Err(E_FAIL.into()))?; // whatever happens from now on is noticed
        Ok(watcher)
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        unsafe { _ = SetEvent(raw(&*self.stop)) };
        if let Some(thread) = self.thread.take() {
            _ = thread.join();
        }
    }
}

/// Reads a chain of FILE_NOTIFY_INFORMATION: distance to the next in bytes, what happened, length of the name in bytes, the name.
fn names(mut entry: &[u32]) -> Vec<String> {
    let mut names = vec![];
    while let [next, _action, length, name @ ..] = entry {
        let units: Vec<u16> = name.iter().flat_map(|w| [*w as u16, (*w >> 16) as u16]).take(*length as usize / 2).collect();
        names.push(String::from_utf16_lossy(&units));
        if *next == 0 {
            break;
        }
        entry = entry.get(*next as usize / 4..).unwrap_or_default();
    }
    names
}

// ---- one process at a time, and what later ones have to say to it

/// The first process of this name, for as long as this lives.
pub struct Instance(#[allow(dead_code)] Owned<HANDLE>);

impl Instance {
    /// None if there is one already.
    pub fn claim(name: &str) -> Result<Option<Self>> {
        unsafe {
            let mutex = Owned::new(CreateMutexW(None, false, &wide(name))?);
            Ok(if GetLastError() == ERROR_ALREADY_EXISTS { None } else { Some(Self(mutex)) })
        }
    }

    pub fn exists(name: &str) -> bool {
        unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, &wide(name)).map(|h| Owned::new(h)) }.is_ok()
    }
}

fn pipe(name: &str) -> String {
    format!(r"\\.\pipe\{name}")
}

/// Waits for one message: UTF-8, one part a line, ended by the sender closing the pipe. Meant for a loop on a thread of its own.
pub fn receive(name: &str) -> Result<Vec<String>> {
    read_message(open_pipe(name)?)
}

fn read_message(pipe: File) -> Result<Vec<String>> {
    match unsafe { ConnectNamedPipe(raw(&pipe), None) } {
        // The sender was quicker than this call, and has perhaps even gone again; what it wrote is still there.
        Err(e) if ![ERROR_PIPE_CONNECTED.to_hresult(), ERROR_NO_DATA.to_hresult()].contains(&e.code()) => return Err(e),
        _ => {}
    }
    let mut message = vec![];
    pipe.take(1 << 17).read_to_end(&mut message)?; // no command is longer; any program of the user can write here
    Ok(String::from_utf8_lossy(&message).split('\n').map(str::to_owned).collect())
}

fn open_pipe(name: &str) -> Result<File> {
    unsafe {
        let pipe = CreateNamedPipeW(&wide(pipe(name)), PIPE_ACCESS_INBOUND, PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS, 1, 0, 4096, 0, None);
        if pipe.is_invalid() {
            return Err(Error::from_thread());
        }
        Ok(File::from_raw_handle(pipe.0))
    }
}

/// Waits up to three seconds for the first process to listen.
pub fn send(name: &str, message: &[&str]) -> Result<()> {
    let until = Instant::now() + Duration::from_secs(3);
    let mut pipe = loop {
        match OpenOptions::new().write(true).security_qos_flags(SECURITY_IDENTIFICATION.0).open(pipe(name)) {
            Ok(pipe) => break pipe,
            // Not there yet, or busy with another process.
            Err(e) if Instant::now() < until && (e.kind() == ErrorKind::NotFound || e.raw_os_error() == Some(ERROR_PIPE_BUSY.0 as i32)) => {
                std::thread::sleep(Duration::from_millis(20))
            }
            Err(e) => return Err(e.into()),
        }
    };
    unsafe { _ = AllowSetForegroundWindow(ASFW_ANY) }; // so that a click outside closes the panel the other process opens
    Ok(pipe.write_all(message.join("\n").as_bytes())?)
}

/// Keeps other processes from doing the same, with [`Lock::take`], until it is dropped. Not to be taken twice (SPEC 6.7).
pub struct Lock(Owned<HANDLE>, PhantomData<*const ()>); // Windows wants it given back by the same thread

impl Lock {
    /// Waits for its turn. Whoever died while holding it has left its work half done, which every work here can take.
    pub fn take(name: &str) -> Result<Self> {
        unsafe {
            let mutex = Owned::new(CreateMutexW(None, false, &wide(name))?);
            match WaitForSingleObject(*mutex, INFINITE) {
                WAIT_OBJECT_0 | WAIT_ABANDONED => Ok(Self(mutex, PhantomData)),
                _ => Err(Error::from_thread()),
            }
        }
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        unsafe { _ = ReleaseMutex(*self.0) };
    }
}

// ---- registry

/// A string with its %variables% filled in. None if there is none, or something else than a string.
pub fn registry_string(root: HKEY, key: &str, name: &str) -> Result<Option<String>> {
    let mut buffer = vec![0u16; 260];
    loop {
        let mut size = size_of_val(&buffer[..]) as u32;
        let code = unsafe { RegGetValueW(root, &wide(key), &wide(name), RRF_RT_REG_SZ, None, Some(buffer.as_mut_ptr() as _), Some(&mut size)) };
        if code == ERROR_MORE_DATA {
            buffer.resize(buffer.len() * 2, 0); // the size it asks for is too small if there are %variables%
            continue;
        }
        return Ok(found(code)?.then(|| String::from_utf16_lossy(buffer.split(|c| *c == 0).next().unwrap_or_default())));
    }
}

pub fn registry_number(root: HKEY, key: &str, name: &str) -> Result<Option<u32>> {
    let (mut value, mut size) = (0u32, 4);
    let code = unsafe { RegGetValueW(root, &wide(key), &wide(name), RRF_RT_REG_DWORD, None, Some(&mut value as *mut _ as _), Some(&mut size)) };
    Ok(found(code)?.then_some(value))
}

/// Makes the key if there is none. An empty name is the "(default)" value.
pub fn set_registry_string(root: HKEY, key: &str, name: &str, value: &str) -> Result<()> {
    let value = wide(value);
    unsafe { RegSetKeyValueW(root, &wide(key), &wide(name), REG_SZ.0, Some(value.as_ptr() as _), (value.len() as u32 + 1) * 2).ok() }
}

/// Fine if there is none.
pub fn delete_registry_value(root: HKEY, key: &str, name: &str) -> Result<()> {
    found(unsafe { RegDeleteKeyValueW(root, &wide(key), &wide(name)) }).map(drop)
}

/// The key with everything below it. Fine if there is none.
pub fn delete_registry_tree(root: HKEY, key: &str) -> Result<()> {
    found(unsafe { RegDeleteTreeW(root, &wide(key)) }).map(drop)
}

fn found(code: WIN32_ERROR) -> Result<bool> {
    match code {
        ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND | ERROR_UNSUPPORTED_TYPE => Ok(false),
        _ => code.ok().map(|_| true),
    }
}

/// A registry in a file of its own, for tests: nothing of the user's is touched.
#[cfg(test)]
pub struct TestRegistry {
    pub root: Owned<HKEY>,
    _folder: crate::place::TestFolder,
}

#[cfg(test)]
impl TestRegistry {
    pub fn new() -> Self {
        let folder = crate::place::TestFolder::new();
        let mut root = HKEY::default();
        unsafe { RegLoadAppKeyW(&wide(folder.join("registry")), &mut root, KEY_ALL_ACCESS.0, REG_PROCESS_APPKEY, None).ok().unwrap() };
        Self { root: unsafe { Owned::new(root) }, _folder: folder }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_is_written_and_cleaned() {
        let registry = TestRegistry::new();
        let root = *registry.root;
        set_registry_string(root, r"Software\A\B", "", "✓ yes").unwrap();
        set_registry_string(root, r"Software\A", "nàme", "").unwrap();
        assert_eq!(registry_string(root, r"Software\A\B", "").unwrap().as_deref(), Some("✓ yes"));
        assert_eq!(registry_string(root, r"Software\A", "nàme").unwrap().as_deref(), Some(""));
        for _ in 0..2 {
            delete_registry_value(root, r"Software\A", "nàme").unwrap();
            assert_eq!(registry_string(root, r"Software\A", "nàme").unwrap(), None);
        }
        for _ in 0..2 {
            delete_registry_tree(root, r"Software\A").unwrap();
            assert_eq!(registry_string(root, r"Software\A\B", "").unwrap(), None);
        }
    }

    #[test]
    fn one_at_a_time() {
        let name = format!("wi-lock-test-{}", std::process::id());
        let lock = Lock::take(&name).unwrap();
        let (tell, told) = mpsc::channel();
        let other = std::thread::spawn(move || { let _lock = Lock::take(&name).unwrap(); tell.send(()).unwrap() });
        assert!(told.recv_timeout(Duration::from_millis(100)).is_err());
        drop(lock);
        told.recv_timeout(Duration::from_secs(5)).unwrap();
        other.join().unwrap();
    }

    #[test]
    fn a_watcher_tells_names_and_stops() {
        let folder = std::env::temp_dir().join(format!("wi-watch-test-{}", std::process::id()));
        std::fs::create_dir(&folder).unwrap();
        let (tell, told) = mpsc::channel();
        let watcher = Watcher::new(&folder, move |names| names.into_iter().for_each(|n| _ = tell.send(n))).unwrap();
        let next = || told.recv_timeout(Duration::from_secs(5)).unwrap();
        std::fs::create_dir(folder.join("Folder")).unwrap();
        assert_eq!(next(), "Folder");
        std::fs::write(folder.join("Folder").join("odd"), "").unwrap();
        assert_eq!(next(), r"Folder\odd");
        std::fs::rename(folder.join("Folder"), folder.join("Other")).unwrap();
        assert_eq!((next(), next()), ("Folder".into(), "Other".into()));
        drop(watcher);
        assert!(told.recv().is_err()); // the thread is gone, and the sender with it
        std::fs::remove_dir_all(&folder).unwrap();
        assert!(Watcher::new(&folder, |_| ()).is_err());
    }

    #[test]
    fn only_one_instance_and_its_messages() {
        let name = format!("wi-pipe-test-{}", std::process::id());
        let first = Instance::claim(&name).unwrap();
        assert!(first.is_some() && Instance::claim(&name).unwrap().is_none() && Instance::exists(&name));
        drop(first);
        assert!(!Instance::exists(&name));
        let sender = { let name = name.clone(); std::thread::spawn(move || send(&name, &["open", r"C:\Folder", "-1", ""])) };
        std::thread::sleep(Duration::from_millis(100)); // it has to wait for the pipe
        assert_eq!(receive(&name).unwrap(), ["open", r"C:\Folder", "-1", ""]);
        sender.join().unwrap().unwrap();

        let pipe = open_pipe(&name).unwrap();
        send(&name, &["quit"]).unwrap(); // has come and gone before anybody waits for it
        assert_eq!(read_message(pipe).unwrap(), ["quit"]);
    }

    #[test]
    fn registry_values() {
        let windows = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";
        assert!(registry_string(HKEY_LOCAL_MACHINE, windows, "SystemRoot").unwrap().is_some_and(|v| v.contains(r":\")));
        assert_eq!(registry_string(HKEY_LOCAL_MACHINE, windows, "no such value").unwrap(), None);
        assert_eq!(registry_string(HKEY_LOCAL_MACHINE, r"SOFTWARE\no such key", "").unwrap(), None);
        assert_eq!(registry_number(HKEY_LOCAL_MACHINE, windows, "SystemRoot").unwrap(), None); // a string
        assert_eq!(registry_number(HKEY_LOCAL_MACHINE, windows, "CurrentMajorVersionNumber").unwrap(), Some(10));
    }
}
