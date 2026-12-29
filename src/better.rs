//! Better icons for shortcuts of games, whose own ones are tiny (SPEC 12).

use std::path::{Path, PathBuf};

use windows::Win32::System::Registry::HKEY_CURRENT_USER;
use windows::Win32::UI::Shell::{FOLDERID_ProgramData, URL_UNESCAPE_AS_UTF8, URL_UNESCAPE_INPLACE, UrlUnescapeW};
use windows::core::PWSTR;

use crate::gfx::Gfx;
use crate::shell::{Image, address_of, known_folder};
use crate::sign::difference;
use crate::system::registry_string;
use crate::tile::source_of;

/// Where the launchers keep their lists.
#[derive(Clone, Debug)]
pub struct Games {
    pub steam: Option<PathBuf>,
    /// The folder with one .item file for each game.
    pub epic: PathBuf,
}

impl Games {
    /// From `HKCU\Software\Valve\Steam` and `%ProgramData%\Epic\...`.
    pub fn real() -> Self {
        Self {
            steam: registry_string(HKEY_CURRENT_USER, r"Software\Valve\Steam", "SteamPath").ok().flatten().map(PathBuf::from),
            epic: Path::new(&known_folder(&FOLDERID_ProgramData).unwrap_or_default()).join(r"Epic\EpicGamesLauncher\Data\Manifests"),
        }
    }
}

/// `Find`: the best picture among the programs behind a shortcut, or `small` itself.
pub fn find(gfx: &Gfx, shortcut: &Path, small: Image) -> Image {
    if small.width > 64 {
        return small;
    }
    best_of(gfx, shortcut, small, &programs(&address_of(shortcut).unwrap_or_default(), &Games::real()))
}

fn best_of(gfx: &Gfx, shortcut: &Path, small: Image, programs: &[PathBuf]) -> Image {
    let mut best = None;
    let mut least = 58.0; // the same picture with another background stays below, the logo of an engine does not
    for program in programs {
        let Some(icon) = source_of(program).filter(|icon| icon.width > small.width) else { continue };
        let Ok(difference) = difference(gfx, &small, &icon) else { continue };
        if difference < least {
            least = difference;
            best = Some(icon);
        } else if best.is_none() && plain(program) == plain(shortcut) && !is_unity(gfx, program, &icon) {
            best = Some(icon); // the game itself, even if its icon is drawn a little differently
        }
    }
    best.unwrap_or(small)
}

/// Whether a program only has the icon of its engine, which the crash handler beside it has, too.
fn is_unity(gfx: &Gfx, program: &Path, icon: &Image) -> bool {
    let beside = program.parent().map(programs_in).unwrap_or_default();
    let engine = beside.iter().filter(|file| lower_name(file).starts_with("unitycrashhandler")).find_map(|file| source_of(file));
    engine.is_some_and(|engine| difference(gfx, &engine, icon).is_ok_and(|d| d <= 12.0))
}

/// The programs that may have a better picture, up to 24: the target itself, or those in the folder of a game.
/// `address` is what [`crate::shell::address_of`] says.
pub fn programs(address: &str, games: &Games) -> Vec<PathBuf> {
    // Engines bring programs of their own along, with their own icons.
    const NOT_THE_GAME: [&str; 11] = ["crash", "unins", "setup", "redist", "dotnet", "server", "report", "install", "updat", "benchmark", "config"];
    let target = Path::new(address);
    if is_program(target) && target.is_file() {
        return vec![target.to_owned()];
    }
    let Some(folder) = steam_folder(address, games).or_else(|| epic_folder(address, games)) else { return vec![] };
    let below = entries(&folder).into_iter().filter(|path| path.is_dir());
    let all = programs_in(&folder).into_iter().chain(below.flat_map(|folder| programs_in(&folder)));
    all.filter(|file| !NOT_THE_GAME.iter().any(|word| lower_name(file).contains(word))).take(24).collect()
}

fn steam_folder(address: &str, games: &Games) -> Option<PathBuf> {
    let rest = address.strip_prefix("steam://")?;
    let rest = rest.strip_prefix("rungameid/").or(rest.strip_prefix("run/"))?;
    let id = rest.split(|c: char| !c.is_ascii_digit()).next().filter(|id| !id.is_empty())?;
    let libraries = read(&games.steam.as_ref()?.join(r"steamapps\libraryfolders.vdf"))?;
    for library in values(&libraries, "path") {
        let apps = Path::new(&library).join("steamapps");
        if let Some(manifest) = read(&apps.join(format!("appmanifest_{id}.acf"))) {
            return Some(apps.join("common").join(values(&manifest, "installdir").first()?));
        }
    }
    None
}

fn epic_folder(address: &str, games: &Games) -> Option<PathBuf> {
    const START: &str = "com.epicgames.launcher://apps/";
    address.get(..START.len()).filter(|start| start.eq_ignore_ascii_case(START))?;
    let app = unescaped(address[START.len()..].split('?').next()?);
    let app = app.rsplit(':').next()?;
    let items = entries(&games.epic).into_iter().filter(|file| lower_name(file).ends_with(".item"));
    let manifest = items.filter_map(|file| read(&file)).find(|text| values(text, "AppName").iter().any(|name| name == app))?;
    values(&manifest, "InstallLocation").first().map(PathBuf::from)
}

/// With %3A and the like turned into the characters they stand for.
fn unescaped(address: &str) -> String {
    let mut text: Vec<u16> = address.encode_utf16().chain([0]).collect();
    // SAFETY: ends with a zero, and what comes out is never longer.
    _ = unsafe { UrlUnescapeW(PWSTR(text.as_mut_ptr()), None, None, URL_UNESCAPE_INPLACE | URL_UNESCAPE_AS_UTF8) };
    String::from_utf16_lossy(text.split(|c| *c == 0).next().unwrap_or_default())
}

/// None if it cannot be read.
fn read(file: &Path) -> Option<String> {
    Some(String::from_utf8_lossy(&std::fs::read(file).ok()?).into_owned())
}

/// Every value of a key, both in quotes: Steam puts blanks between the two, Epic a colon as well.
fn values(text: &str, key: &str) -> Vec<String> {
    let key = format!("\"{key}\"");
    let after = text.split(&key).skip(1).map(|rest| rest.trim_start_matches(|c: char| c == ':' || c.is_whitespace()));
    after.filter_map(|rest| Some(rest.strip_prefix('"')?.split_once('"')?.0.replace(r"\\", r"\"))).filter(|value| !value.is_empty()).collect()
}

/// Files and folders; none if the folder cannot be read.
fn entries(folder: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(folder).into_iter().flatten().flatten().map(|entry| entry.path()).collect()
}

fn programs_in(folder: &Path) -> Vec<PathBuf> {
    entries(folder).into_iter().filter(|path| is_program(path) && !path.is_dir()).collect()
}

fn is_program(file: &Path) -> bool {
    file.extension().is_some_and(|e| e.eq_ignore_ascii_case("exe"))
}

fn lower_name(file: &Path) -> String {
    file.file_name().unwrap_or_default().to_string_lossy().to_lowercase()
}

/// A file name without its extension, only letters and digits, lower case: "Half-Life 2.lnk" and "halflife2.exe" are alike.
pub fn plain(file: &Path) -> String {
    let name = file.file_stem().unwrap_or_default().to_string_lossy();
    name.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::place::TestFolder;
    use crate::shell::Com;
    use crate::sign::painted;
    use std::fs;

    /// Makes empty files, and the folders they lie in.
    fn make(folder: &Path, files: &[&str]) {
        for file in files {
            write(&folder.join(file), "");
        }
    }

    fn write(file: &Path, text: &str) {
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, text).unwrap();
    }

    fn names(files: &[PathBuf]) -> Vec<String> {
        files.iter().map(|file| lower_name(file)).collect()
    }

    #[test]
    fn programs_of_games_are_found() {
        let test = TestFolder::new();
        let games = Games { steam: Some(test.join("steam")), epic: test.join("epic") };
        assert!(programs("steam://rungameid/70", &games).is_empty());

        let (first, second) = (test.join("steam"), test.join("library"));
        let library = |folder: &Path| format!("\t\"0\"\n\t{{\n\t\t\"path\"\t\t\"{}\"\n\t}}\n", folder.display().to_string().replace('\\', r"\\"));
        write(&first.join(r"steamapps\libraryfolders.vdf"), &(library(&first) + &library(&second)));
        write(&second.join(r"steamapps\appmanifest_70.acf"), "\"AppState\"\n{\n\t\"appid\"\t\"70\"\n\t\"installdir\"\t\t\"Half-Life\"\n}");
        let game = second.join(r"steamapps\common\Half-Life");
        make(&game, &["hl.exe", "UnityCrashHandler64.exe", "Setup.EXE", "readme.txt", r"bin\hl2.EXE", r"bin\vc_Redist.exe", r"bin\deep\no.exe", r"folder.exe\a.txt"]);
        for address in ["steam://rungameid/70", "steam://run/70//-novid"] {
            assert_eq!(names(&programs(address, &games)), ["hl.exe", "hl2.exe"]);
        }
        for other in ["", "steam://rungameid/", "steam://rungameid/7", "steam://store/70", "https://example.com/70"] {
            assert!(programs(other, &games).is_empty(), "{other}");
        }
        assert!(programs("steam://run/70", &Games { steam: None, ..games.clone() }).is_empty());

        let place = test.join("game");
        make(&place, &["Game.exe"]);
        write(&games.epic.join("other.item"), r#"{ "AppName": "Quail2", "InstallLocation": "C:\\none" }"#);
        write(&games.epic.join("one.item"), &format!(r#"{{ "MainGameAppName": "x", "AppName": "Quail é", "InstallLocation": "{}" }}"#, place.display().to_string().replace('\\', r"\\")));
        let address = "COM.epicgames.launcher://apps/space%3Aitem%3AQuail%20%C3%A9?action=launch&silent=true";
        assert_eq!(names(&programs(address, &games)), ["game.exe"]);
        assert!(programs("com.epicgames.launcher://apps/Quail", &games).is_empty() && programs("com.epicgames.launcher://appé", &games).is_empty());

        // The target itself counts whatever its name, and no more than 24 are looked at.
        make(&test, &["Setup.exe"]);
        let target = test.join("Setup.exe");
        assert_eq!(programs(target.to_str().unwrap(), &games), [target]);
        assert!(programs(test.join("gone.exe").to_str().unwrap(), &games).is_empty());
        (0..30).for_each(|i| make(&game, &[&format!("a{i}.exe")]));
        assert_eq!(programs("steam://run/70", &games).len(), 24);
    }

    #[test]
    fn names_are_compared_plainly() {
        assert_eq!(plain(Path::new(r"C:\x\Half-Life 2.lnk")), "halflife2");
        assert_eq!(plain(Path::new("Héros® 3_.exe")), "héros3");
    }

    #[test]
    fn the_same_picture_wins_then_the_same_name() {
        let _com = Com::start().unwrap();
        let gfx = Gfx::new().unwrap();
        let test = TestFolder::new();
        let copy = |from: &str, to: &str| {
            fs::copy(Path::new(r"C:\Windows").join(from), test.join(to)).unwrap();
            test.join(to)
        };
        let (regedit, notepad) = (copy("regedit.exe", "a.exe"), copy("notepad.exe", "My Game.exe"));
        let small = crate::shell::image(&regedit, 48, Default::default()).unwrap();
        let shortcut = Path::new("my-game.lnk");
        let best = |small: &Image, programs: &[&PathBuf]| best_of(&gfx, shortcut, small.clone(), &programs.iter().map(|p| p.to_path_buf()).collect::<Vec<_>>());
        let (sign, other) = (source_of(&regedit).unwrap(), source_of(&notepad).unwrap());
        assert!(sign.width == 256 && other.width == 256);

        // By the picture, also after one that only has the right name.
        assert!(best(&small, &[&regedit]) == sign && best(&small, &[&notepad, &regedit]) == sign && best(&small, &[&regedit, &notepad]) == sign);
        // By the name alone, unless it is the icon of Unity.
        assert!(best(&small, &[&notepad]) == other);
        copy("notepad.exe", "UnityCrashHandler64.exe");
        assert!(best(&small, &[&notepad]) == small);
        fs::remove_file(test.join("UnityCrashHandler64.exe")).unwrap();
        copy("regedit.exe", "UnityCrashHandler32.exe"); // another name, as the shell remembers icons by path
        assert!(best(&small, &[&notepad]) == other);
        // Another picture under another name, or nothing at all.
        let strange = painted(48, |x, _| if x < 24 { 0xFFFF0000 } else { 0xFFFFFF00 });
        assert!(best(&strange, &[&regedit, &test.join("none.exe")]) == strange && best(&small, &[]) == small);

        // From a shortcut to its program, and nothing for a picture that is large already.
        let file = test.join("x.lnk");
        let link = crate::shell::Link::new().unwrap();
        link.set_target(&regedit).unwrap();
        link.save(&file).unwrap();
        let nowhere = Games { steam: None, epic: test.join("epic") };
        assert_eq!(names(&programs(&address_of(&file).unwrap(), &nowhere)), ["a.exe"]);
        let large = painted(65, |_, _| 0xFF00FF00);
        assert!(find(&gfx, &file, large.clone()) == large);
    }
}
