//! Installing, uninstalling, and what the registry holds of us (SPEC 4.1, 7).
//!
//! `root` is HKEY_CURRENT_USER; tests pass `system::TestRegistry`. Runs in a process of its own, so waiting is allowed here.

use std::cell::Cell;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{ERROR_SHARING_VIOLATION, ERROR_TIMEOUT};
use windows::Win32::System::Registry::{HKEY, HKEY_CURRENT_USER};
use windows::Win32::UI::Shell::{FOLDERID_Programs, FOLDERID_System, SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify};
use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MB_OKCANCEL};
use windows::core::Result;

use crate::commands::NAME;
use crate::desk::Desk;
use crate::folder;
use crate::place::Place;
use crate::shell::{Link, known_folder};
use crate::system::{self, Instance, delete_registry_tree, delete_registry_value, registry_string, set_registry_string};
use crate::ui::{Ui, tell};
use crate::{bulk, tiles, ui};

const TITLE: &str = "Wind-Ios";
const MENU: &str = r"Software\Classes\DesktopBackground\Shell\IosFolders";
const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const UNINSTALL: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\IosFolders";

/// Started without a command, as the setup file is: asks, installs, and shows the settings, or nobody would see that it has worked.
pub fn ask_and_install(place: &Place) -> Result<()> {
    const QUESTION: &str = "Install Wind-Ios?\n\nThe desktop menu gets the entry “New iOS folder”, and the program starts with Windows to keep folder icons up to date.";
    if tell(QUESTION, TITLE, MB_OKCANCEL) { install_and(place, "app") } else { Ok(()) }
}

pub fn install(place: &Place) -> Result<()> {
    install_and(place, "watch")
}

fn install_and(place: &Place, command: &str) -> Result<()> {
    stop_resident();
    std::fs::create_dir_all(&place.install)?;
    let exe = place.exe();
    let update = exe.exists();
    if let Err(error) = replace(&std::env::current_exe()?, &exe) {
        tell(&format!("The program could not be replaced: {}", error.message()), TITLE, MB_OK | MB_ICONERROR);
        // The former version goes on working.
        return if update { start(place, "watch") } else { Ok(()) };
    }
    let is_new = write_registry(HKEY_CURRENT_USER, place)?;
    if !update {
        set_autostart(HKEY_CURRENT_USER, place, true)?; // an update keeps what the user has chosen
    }
    let link = Link::new()?;
    link.set_target(&exe)?;
    link.set_arguments("app")?;
    link.save(start_menu_link()?)?;
    // Not at every update: Explorer forgets all pictures by it, and now and then draws every icon from a small one until it is restarted.
    if is_new {
        tell_shell();
    }
    start(place, command)
}

/// Copies the program over the installed one, which may be in use for a moment longer. Nothing if it is the installed one itself.
fn replace(program: &Path, exe: &Path) -> Result<()> {
    // Both as they are written on the disk: the same file can be named in several ways.
    if let (Ok(a), Ok(b)) = (program.canonicalize(), exe.canonicalize()) && a == b {
        return Ok(());
    }
    // Only what is in it, not as a copy: that would keep the mark of a download, and Windows would ask at every folder that is opened.
    // Beside it first: if the disk is full or this process is ended half way, the former one still works.
    let new = exe.with_extension("new");
    let mut tries = 1;
    while let Err(error) = std::fs::read(program).and_then(|bytes| std::fs::write(&new, bytes)).and_then(|_| std::fs::rename(&new, exe)) {
        if tries == 15 {
            _ = std::fs::remove_file(&new);
            return Err(error.into());
        }
        tries += 1;
        std::thread::sleep(Duration::from_millis(200));
    }
    Ok(())
}

/// Folders and what is in them stay; Explorer opens them as ordinary folders again.
pub fn uninstall(place: &Place) -> Result<()> {
    if !tell("Uninstall Wind-Ios? Your folders and everything in them stay where they are.", TITLE, MB_OKCANCEL) {
        return Ok(());
    }
    if !stop_resident() {
        return Err(ERROR_SHARING_VIOLATION.into()); // it would go on with folders and icons, and keep its files from being deleted
    }
    // The last step deletes the former icons and the former layout with the program. So whatever cannot be given back stops everything.
    if let Err(error) = give_back(place) {
        _ = start(place, "watch");
        return Err(error);
    }
    for path in folder::on_desktop(place) {
        if let Err(error) = make_ordinary(&path) {
            let name = path.file_name().unwrap_or_default().display();
            tell(&format!("The folder “{name}” could not be given back its normal look: {}\n\nIt is on the desktop, but it may be hidden.", error.message()), TITLE, MB_OK);
        }
    }
    remove_registry(HKEY_CURRENT_USER)?;
    match std::fs::remove_file(start_menu_link()?) {
        Err(error) if error.kind() != ErrorKind::NotFound => return Err(error.into()),
        _ => {}
    }
    tell_shell();
    // What could not be put back keeps its tile, and the copy of how it was. Installing again puts it back.
    delete_soon(&place.install, tiles::are_left(place))
}

/// A running program cannot delete itself, so cmd does it a moment after we are gone.
/// `icons`, the only folder in it, may stay.
fn delete_soon(folder: &Path, keep_icons: bool) -> Result<()> {
    // With its whole path: git for Windows brings a `timeout` of its own, which would fail at once.
    let system = known_folder(&FOLDERID_System)?;
    let folder = folder.display();
    let delete = if keep_icons { format!(r#"del /f /q "{folder}\*""#) } else { format!(r#"rmdir /s /q "{folder}""#) };
    let line = format!(r#""{system}\cmd.exe" /c {system}\timeout.exe /t 2 /nobreak >nul & {delete}"#);
    bulk::start(&line, Default::default()).map(drop)
}

/// The former layout, and the former icons. Also those that were still being put back when something came in between.
fn give_back(place: &Place) -> Result<()> {
    if place.large_icons_are_on() {
        let _ui = Ui::start()?;
        let done = Rc::new(Cell::new(Err(ERROR_TIMEOUT.into())));
        let (tell, desk) = (done.clone(), Desk::new(Arc::new(place.clone())));
        ui::finish(60_000, async move { tell.set(desk.turn_off().await) });
        done.replace(Ok(()))?;
    }
    // Not being able to ask counts as "no": it must not keep the program from being uninstalled for ever.
    if place.icons_are_on() && !bulk::wait_for_administrator(&place.install, false).unwrap_or(false) {
        tell("Without administrator rights the shared shortcuts and the arrows stay changed. To restore them, install Wind-Ios again and turn off “iOS icons”.", TITLE, MB_OK);
    }
    if place.icons().exists() { tiles::turn_off(place).map(drop) } else { Ok(()) }
}

/// Without the program nothing would show a hidden folder or explain a nameless one.
fn make_ordinary(path: &Path) -> Result<()> {
    folder::set_widget(path, false)?;
    folder::set_shows_name(path, true)
}

/// Ends the running program, of this or the C# version. False if it is still there after twenty seconds: it may be restarting Explorer,
/// which it finishes first.
/// Its child processes end with it (`bulk`), but a moment later: the exe may still be in use for the first tries to copy it.
pub fn stop_resident() -> bool {
    stop(NAME)
}

fn stop(name: &str) -> bool {
    let (start, mut told) = (Instant::now(), false);
    while Instance::exists(name) {
        if start.elapsed() > Duration::from_secs(20) {
            return false;
        }
        // One that does not listen is on its way out, or has only just begun and will listen soon.
        told = told || system::send(name, &["quit"]).is_ok();
        std::thread::sleep(Duration::from_millis(100));
    }
    true
}

/// All of SPEC 4.1 but autostart. Whether anything was not there yet.
pub fn write_registry(root: HKEY, place: &Place) -> Result<bool> {
    let mut is_new = false;
    let exe = place.exe().to_string_lossy().into_owned();
    let class = format!(r"Software\Classes\{}", folder::CLASS);
    let run = |what: &str| format!("\"{exe}\" {what}");
    for (key, name, value) in [
        (class.clone(), "CanUseForDirectory", String::new()),
        (format!(r"{class}\shell"), "", "panel".into()),
        (format!(r"{class}\shell\panel"), "", "Open iOS folder".into()),
        (format!(r"{class}\shell\panel\command"), "", run(r#"open "%1""#)),
        (format!(r"{class}\shell\settings"), "", "iOS folder settings".into()),
        (format!(r"{class}\shell\settings\command"), "", run(r#"settings "%1""#)),
        (MENU.into(), "MUIVerb", "New iOS folder".into()),
        (MENU.into(), "Icon", exe.clone()),
        (format!(r"{MENU}\command"), "", run("new")),
        (format!(r"{MENU}Tiles\command"), "", run("icons")),
        (format!(r"{MENU}Large\command"), "", run("large")),
        (format!("{MENU}App"), "MUIVerb", "Wind-Ios settings".into()),
        (format!("{MENU}App"), "Icon", exe.clone()),
        (format!(r"{MENU}App\command"), "", run("app")),
        (UNINSTALL.into(), "DisplayName", TITLE.into()),
        (UNINSTALL.into(), "DisplayIcon", exe.clone()),
        (UNINSTALL.into(), "UninstallString", run("uninstall")),
    ] {
        is_new |= registry_string(root, &key, name)?.as_ref() != Some(&value);
        set_registry_string(root, &key, name, &value)?;
    }
    label_menu(root, place)?;
    Ok(is_new)
}

/// Also autostart. What is not there is fine.
pub fn remove_registry(root: HKEY) -> Result<()> {
    delete_registry_tree(root, &format!(r"Software\Classes\{}", folder::CLASS))?;
    for entry in ["", "Large", "Tiles", "App"] {
        delete_registry_tree(root, &format!("{MENU}{entry}"))?;
    }
    delete_registry_tree(root, UNINSTALL)?;
    delete_registry_value(root, RUN, NAME)
}

/// The check marks in the menu of the desktop. They are part of the text: entries of this kind cannot show one by themselves.
pub fn label_menu(root: HKEY, place: &Place) -> Result<()> {
    let label = |on, text: &str| format!("{}{text}", if on { "✓ " } else { "" });
    set_registry_string(root, &format!("{MENU}Tiles"), "MUIVerb", &label(place.icons_are_on(), "iOS icons"))?;
    set_registry_string(root, &format!("{MENU}Large"), "MUIVerb", &label(place.large_icons_are_on(), "Large icons without names"))
}

pub fn autostart(root: HKEY) -> bool {
    registry_string(root, RUN, NAME).is_ok_and(|value| value.is_some())
}

pub fn set_autostart(root: HKEY, place: &Place, on: bool) -> Result<()> {
    if on { set_registry_string(root, RUN, NAME, &format!("\"{}\" watch", place.exe().display())) } else { delete_registry_value(root, RUN, NAME) }
}

/// The button in the settings: starts the installed program with `uninstall`.
pub fn start_uninstall(place: &Place) -> Result<()> {
    start(place, "uninstall")
}

fn start(place: &Place, command: &str) -> Result<()> {
    bulk::start(&bulk::command_line(&[&place.exe().to_string_lossy(), command]), Default::default()).map(drop)
}

fn start_menu_link() -> Result<PathBuf> {
    Ok(Path::new(&known_folder(&FOLDERID_Programs)?).join("Wind-Ios.lnk"))
}

/// Classes have come or gone.
fn tell_shell() {
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::place::TestFolder;
    use crate::system::TestRegistry;
    use windows::Win32::System::Registry::*;

    /// Every key and value below a key, as `key|name|value`.
    fn everything(root: HKEY, below: &str) -> Vec<String> {
        let mut found = vec![];
        let mut key = HKEY::default();
        unsafe {
            if RegOpenKeyExW(root, &crate::shell::wide(below), None, KEY_READ, &mut key).is_err() {
                return found;
            }
            let key = windows::core::Owned::new(key);
            for i in 0.. {
                let (mut name, mut length) = ([0; 256], 256);
                if RegEnumValueW(*key, i, Some(windows::core::PWSTR(name.as_mut_ptr())), &mut length, None, None, None, None).is_err() {
                    break;
                }
                let name = String::from_utf16_lossy(&name[..length as usize]);
                found.push(format!("{below}|{name}|{}", registry_string(root, below, &name).unwrap().unwrap()));
            }
            for i in 0.. {
                let (mut name, mut length) = ([0; 256], 256);
                if RegEnumKeyExW(*key, i, Some(windows::core::PWSTR(name.as_mut_ptr())), &mut length, None, None, None, None).is_err() {
                    break;
                }
                found.extend(everything(root, &format!(r"{below}\{}", String::from_utf16_lossy(&name[..length as usize]))));
            }
        }
        found
    }

    /// Value by value as in SPEC 4.1, and check 49 as far as the registry goes.
    #[test]
    fn the_registry_holds_what_it_should_and_nothing_afterwards() {
        let (registry, folder) = (TestRegistry::new(), TestFolder::new());
        let root = *registry.root;
        let place = Place { install: r"C:\Some one\IosFolders".into(), ..folder.place() };
        set_registry_string(root, RUN, "Other", "stays").unwrap();
        assert!(write_registry(root, &place).unwrap() && !write_registry(root, &place).unwrap());
        set_autostart(root, &place, true).unwrap();
        assert!(autostart(root));

        let exe = r"C:\Some one\IosFolders\IosFolders.exe";
        let mut expected = vec![
            r"Software\Classes\IosFolder|CanUseForDirectory|".to_owned(),
            r"Software\Classes\IosFolder\shell||panel".into(),
            r"Software\Classes\IosFolder\shell\panel||Open iOS folder".into(),
            format!(r#"Software\Classes\IosFolder\shell\panel\command||"{exe}" open "%1""#),
            r"Software\Classes\IosFolder\shell\settings||iOS folder settings".into(),
            format!(r#"Software\Classes\IosFolder\shell\settings\command||"{exe}" settings "%1""#),
            r"Software\Classes\DesktopBackground\Shell\IosFolders|MUIVerb|New iOS folder".into(),
            format!(r"Software\Classes\DesktopBackground\Shell\IosFolders|Icon|{exe}"),
            format!(r#"Software\Classes\DesktopBackground\Shell\IosFolders\command||"{exe}" new"#),
            r"Software\Classes\DesktopBackground\Shell\IosFoldersTiles|MUIVerb|iOS icons".into(),
            format!(r#"Software\Classes\DesktopBackground\Shell\IosFoldersTiles\command||"{exe}" icons"#),
            r"Software\Classes\DesktopBackground\Shell\IosFoldersLarge|MUIVerb|Large icons without names".into(),
            format!(r#"Software\Classes\DesktopBackground\Shell\IosFoldersLarge\command||"{exe}" large"#),
            r"Software\Classes\DesktopBackground\Shell\IosFoldersApp|MUIVerb|Wind-Ios settings".into(),
            format!(r"Software\Classes\DesktopBackground\Shell\IosFoldersApp|Icon|{exe}"),
            format!(r#"Software\Classes\DesktopBackground\Shell\IosFoldersApp\command||"{exe}" app"#),
            r"Software\Microsoft\Windows\CurrentVersion\Run|Other|stays".into(),
            format!(r#"Software\Microsoft\Windows\CurrentVersion\Run|IosFolders|"{exe}" watch"#),
            r"Software\Microsoft\Windows\CurrentVersion\Uninstall\IosFolders|DisplayName|Wind-Ios".into(),
            format!(r"Software\Microsoft\Windows\CurrentVersion\Uninstall\IosFolders|DisplayIcon|{exe}"),
            format!(r#"Software\Microsoft\Windows\CurrentVersion\Uninstall\IosFolders|UninstallString|"{exe}" uninstall"#),
        ];
        let mut found = everything(root, "Software");
        (expected.sort(), found.sort());
        assert_eq!(found, expected);

        set_autostart(root, &place, false).unwrap();
        assert!(!autostart(root));
        set_autostart(root, &place, true).unwrap();
        for _ in 0..2 {
            remove_registry(root).unwrap(); // the second time there is nothing
            assert_eq!(everything(root, "Software"), [r"Software\Microsoft\Windows\CurrentVersion\Run|Other|stays"]);
        }
    }

    #[test]
    fn check_marks_say_what_is_on() {
        let (registry, folder) = (TestRegistry::new(), TestFolder::new());
        let (root, place) = (*registry.root, folder.place());
        let labels = || {
            label_menu(root, &place).unwrap();
            ["Tiles", "Large"].map(|e| registry_string(root, &format!("{MENU}{e}"), "MUIVerb").unwrap().unwrap())
        };
        assert_eq!(labels(), ["iOS icons", "Large icons without names"]);
        std::fs::create_dir(place.icons()).unwrap();
        std::fs::write(place.icons().join("on"), "").unwrap();
        assert_eq!(labels(), ["✓ iOS icons", "Large icons without names"]);
        std::fs::write(place.former_layout(), "48 75 100").unwrap();
        assert_eq!(labels(), ["✓ iOS icons", "✓ Large icons without names"]);
    }

    #[test]
    fn the_running_program_is_asked_to_quit() {
        let name = format!("wi-stop-test-{}", std::process::id());
        assert!(stop(&name)); // there is none
        let (tell, ready) = std::sync::mpsc::channel();
        let running = std::thread::spawn({
            let name = name.clone();
            move || {
                let instance = Instance::claim(&name).unwrap();
                tell.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(3500)); // it has only just begun: the first try to send gives up before that
                let message = system::receive(&name).unwrap();
                drop(instance);
                message
            }
        });
        ready.recv().unwrap();
        assert!(stop(&name));
        assert_eq!(running.join().unwrap(), ["quit"]);
    }

    #[test]
    fn the_program_is_replaced_even_if_it_is_in_use_for_a_moment() {
        use std::os::windows::fs::OpenOptionsExt;
        let folder = TestFolder::new();
        let (new, exe) = (folder.join("new.exe"), folder.join("Installed.exe"));
        std::fs::write(&new, "new").unwrap();
        std::fs::write(folder.join("new.exe:Zone.Identifier"), "[ZoneTransfer]").unwrap(); // from the internet
        std::fs::write(&exe, "old").unwrap();
        let used = std::fs::OpenOptions::new().read(true).share_mode(1).open(&exe).unwrap();
        let other = std::thread::spawn(move || { std::thread::sleep(Duration::from_millis(500)); drop(used) });
        replace(&new, &exe).unwrap();
        other.join().unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"new");
        assert!(std::fs::read(folder.join("Installed.exe:Zone.Identifier")).is_err() && std::fs::read(folder.join("new.exe:Zone.Identifier")).is_ok());

        // The installed one started by another spelling of its path must not be copied over itself.
        let _used = std::fs::OpenOptions::new().read(true).share_mode(1).open(&exe).unwrap();
        replace(&folder.join("INSTALLED.EXE"), &exe).unwrap();
        assert!(!replace(&folder.join("none.exe"), &exe).unwrap_err().message().is_empty());
        drop(_used);

        // It cannot be written whole: the former one stays.
        std::fs::create_dir(folder.join("Installed.new")).unwrap();
        assert!(replace(&new, &exe).is_err() && std::fs::read(&exe).unwrap() == b"new");
    }

    #[test]
    fn a_folder_is_deleted_a_moment_later() {
        let test = TestFolder::new();
        let folder = test.join("Some & one (1)");
        std::fs::create_dir_all(folder.join("icons")).unwrap();
        std::fs::write(folder.join("icons").join("on"), "").unwrap();
        delete_soon(&folder, false).unwrap();
        std::thread::sleep(Duration::from_millis(500));
        assert!(folder.exists());
        assert!((0..100).any(|_| { std::thread::sleep(Duration::from_millis(100)); !folder.exists() }));
        assert!(test.exists());
    }

    /// Uninstalling, as far as it goes without the registry: one shortcut cannot be changed at the moment.
    #[test]
    fn what_cannot_be_put_back_keeps_its_tile() {
        let _com = crate::shell::Com::start().unwrap();
        let test = TestFolder::new();
        let place = test.place();
        assert!(!tiles::are_left(&place)); // they were never on
        let links = ["a.lnk", "b.lnk"].map(|name| place.desktop.join(name));
        for link in &links {
            let new = Link::new().unwrap();
            new.set_target(r"C:\Windows\notepad.exe").unwrap();
            new.save(link).unwrap();
        }
        tiles::turn_on(&place, || Ok(())).unwrap();
        let lock = |on| {
            let mut rights = std::fs::metadata(&links[0]).unwrap().permissions();
            rights.set_readonly(on);
            std::fs::set_permissions(&links[0], rights).unwrap();
        };
        let icon = |link: &PathBuf| Link::open(link).unwrap().icon().unwrap();
        lock(true);
        give_back(&place).unwrap(); // the tests cannot ask for administrator rights either
        assert!(icon(&links[1]).is_empty() && !icon(&links[0]).is_empty() && !place.icons_are_on() && tiles::are_left(&place));

        // Somebody has it for himself: it cannot even be read.
        lock(false);
        let held = { use std::os::windows::fs::OpenOptionsExt; std::fs::OpenOptions::new().read(true).share_mode(0).open(&links[0]).unwrap() };
        give_back(&place).unwrap();
        assert!(tiles::are_left(&place));
        drop(held);

        std::fs::write(place.exe(), "").unwrap();
        delete_soon(&place.install, true).unwrap();
        assert!((0..100).any(|_| { std::thread::sleep(Duration::from_millis(100)); !place.exe().exists() }));
        assert!(tiles::turn_off(&place).unwrap() && icon(&links[0]).is_empty() && !tiles::are_left(&place));
    }

    #[test]
    fn a_folder_becomes_ordinary_again() {
        use std::os::windows::fs::MetadataExt;
        let _com = crate::shell::Com::start().unwrap();
        let test = TestFolder::new();
        let place = test.place();
        let path = place.desktop.join("Folder");
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("desktop.ini"), "[.ShellClassInfo]\r\nDirectoryClass=IosFolder\r\nIconResource=.icon-1.ico,0\r\n").unwrap();
        folder::set_widget(&path, true).unwrap();
        folder::set_shows_name(&path, false).unwrap();
        make_ordinary(&path).unwrap();
        assert!(!folder::is_widget(&path) && folder::shows_name(&place, &path));
        assert_eq!(std::fs::metadata(&path).unwrap().file_attributes() & 6, 0);
    }
}
