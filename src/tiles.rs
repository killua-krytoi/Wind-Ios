//! iOS icons: putting tiles on the desktop, keeping them current, taking them off again (SPEC 11).
//!
//! [`turn_on`], [`refresh`] and [`turn_off`] are for the child process of [`crate::bulk`] and for uninstalling, the `_shared` ones
//! for the one with administrator rights: they load many large icons and may take seconds. The rest is quick.
//!
//! The lock of SPEC 6.7 has to hold between processes: `system::Lock::take(LOCK)` in the three functions, from the question
//! "is it on?" to the end. `apply` and `restore` do not take it.

use std::collections::HashMap;
use std::fs;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use windows::Win32::Foundation::{ERROR_FILE_EXISTS, ERROR_INVALID_DATA, HLOCAL, RECT};
use windows::Win32::Security::Authorization::*;
use windows::Win32::Security::{ACL, DACL_SECURITY_INFORMATION, NO_INHERITANCE, PSECURITY_DESCRIPTOR, PSID};
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::System::Registry::{HKEY, HKEY_LOCAL_MACHINE};
use windows::Win32::UI::Shell::*;
use windows::core::{GUID, Owned, PWSTR, Result};

use crate::backdrop::{self, Backdrops};
use crate::gfx::{Gfx, Picture};
use crate::place::Place;
use crate::shell::{Com, Desktop, Image, Link, Pidl, address_of, known_folder, notify, read_ini, wide};
use crate::store::*;
use crate::style::Style;
use crate::system::{Lock, delete_registry_value, registry_string, set_registry_string};
use crate::tile::{Drawing, source_of};
use crate::{better, folder, ico, layout};

pub const LOCK: &str = "IosFoldersTiles";

/// Draws everything, then waits for `agreed`: until the user has said yes nothing may change, but the time can be used.
/// After that it creates the store and the file `on`, then as [`refresh`]. If `agreed` fails nothing has changed.
pub fn turn_on(place: &Place, agreed: impl FnOnce() -> Result<()>) -> Result<()> {
    let _lock = Lock::take(LOCK)?;
    _ = backdrop::measure(place, &Style::load(place), false);
    let store = Store::own(place);
    let drawn = Artist { place, store: &store, wanted: Wanted::now(place), quietly: false, drawn: Default::default() }.draw_ahead(&candidates(&store));
    agreed()?;
    fs::create_dir_all(place.icons())?;
    fs::write(place.icons().join("on"), "")?;
    apply_all(place, drawn, !place.large_icons_are_on())
}

/// New shortcuts get tiles, outdated tiles are drawn again. Nothing if iOS icons are off.
/// `only_new`: the wallpaper is measured only for icons it was never measured for.
pub fn refresh(place: &Place, only_new: bool) -> Result<()> {
    let _lock = Lock::take(LOCK)?;
    if place.icons_are_on() { refresh_locked(place, only_new) } else { Ok(()) }
}

fn refresh_locked(place: &Place, only_new: bool) -> Result<()> {
    _ = backdrop::measure(place, &Style::load(place), only_new); // without it the former measurements count
    let moved = bring_over(place);
    let done = apply_all(place, Default::default(), true);
    moved.put_in_place(place);
    done
}

/// An installer puts its shortcut on the desktop of all users, where only an administrator may change it. So that it can have a tile without
/// one, it comes to the user. Not those that got their tiles by [`turn_on_shared`], nor what the user may not take away.
fn bring_over(place: &Place) -> Moved {
    let mut moved = Moved::default();
    let shared = Store::shared(place);
    for item in on_desktop(&shared) {
        if let Item::Shortcut(path) = &item {
            _ = bring_one(place, &shared, &item, path, &mut moved); // it stays where it is
        }
    }
    moved
}

fn bring_one(place: &Place, shared: &Store, item: &Item, path: &Path, moved: &mut Moved) -> Result<()> {
    for _ in 0..10 {
        if !is_in_use(path) {
            break;
        }
        std::thread::sleep(Duration::from_millis(300)); // the installer is still at it
    }
    if shared.tile_of(&item.icon(shared)?).is_some() {
        return Ok(());
    }
    fs::OpenOptions::new().access_mode(DELETE.0).open(path)?; // may we?
    let opens = opens(path).ok();
    let is_same_one = |own: &Item| matches!(own, Item::Shortcut(own) if own.file_stem().zip(path.file_stem()).is_some_and(|(a, b)| a.eq_ignore_ascii_case(b)) && self::opens(own).ok().is_some_and(|own| Some(own) == opens));
    if on_desktop(&Store::own(place)).iter().any(is_same_one) {
        return Ok(fs::remove_file(path)?); // an update has put it there once more
    }
    let new = folder::free_name(place, path);
    fs::copy(path, &new)?; // not moved: it would keep the rights it has there
    folder::keep_look(place, &new, path);
    exchange(place, path, &new, true, moved).inspect_err(|_| _ = fs::remove_file(&new))
}

/// What a shortcut opens, and with which arguments. Fails if it cannot be told.
fn opens(path: &Path) -> Result<(String, String)> {
    let address = address_of(path)?.to_lowercase();
    let arguments = if has_extension(path, "url") { String::new() } else { Link::open(path)?.arguments()? };
    if address.is_empty() { Err(ERROR_INVALID_DATA.into()) } else { Ok((address, arguments)) }
}

fn apply_all(place: &Place, drawn: Drawn, follow: bool) -> Result<()> {
    let mut redrawn = apply_drawn(place, &Store::own(place), drawn, follow)?;
    // Those shared by all users can be redrawn, too, once `turn_on_shared` has allowed it. New ones need administrator rights.
    if place.shared.exists() {
        redrawn |= apply(place, &Store::shared(place))?;
    }
    if redrawn {
        // Explorer remembers pictures by name, and only this makes it forget them all.
        unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None) };
    }
    Ok(())
}

/// Every former icon comes back. Also finishes what was interrupted; false if nothing was left to put back.
pub fn turn_off(place: &Place) -> Result<bool> {
    let _lock = Lock::take(LOCK)?;
    let mark = place.icons().join("on");
    if mark.exists() {
        fs::remove_file(mark)?; // first: this process may be ended at any moment, and with the mark the next refresh would draw all tiles again
    }
    let store = Store::own(place);
    Ok(restore_all(place, &store, &candidates(&store), !place.large_icons_are_on()))
}

/// Whether something may still show a tile of the user's store: it was in use or could not be changed when icons were turned off.
/// What cannot be read counts, too, as its only copy may lie in the store.
pub fn are_left(place: &Place) -> bool {
    let store = Store::own(place);
    store.folder.exists() && candidates(&store).iter().any(|item| item.icon(&store).map_or(true, |icon| store.tile_of(&icon).is_some()))
}

// ---- the part that needs administrator rights

const SHELL_ICONS: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Explorer\Shell Icons";
/// The shell's numbers for the pictures it lays over icons, the arrow of a shortcut and the shield of a program that asks for
/// administrator rights, and where their former values are kept.
const OVERLAYS: [(&str, &str); 2] = [("29", "arrow.txt"), ("77", "shield.txt")];

fn empty(place: &Place) -> PathBuf {
    place.shared.join("empty.ico")
}

/// The public desktop, the arrow and the shield. `user` is the SID of who may redraw the tiles from now on:
/// the administrator who answered the prompt may be somebody else (SPEC 11.7, 18.3).
pub fn turn_on_shared(place: &Place, user: &str) -> Result<()> {
    fs::create_dir_all(&place.shared)?;
    fs::write(empty(place), ico::empty())?;
    hide_overlays(place, HKEY_LOCAL_MACHINE)?;
    let store = Store::shared(place);
    apply(place, &store)?;
    allow_redrawing(&store, user)
}

pub fn turn_off_shared(place: &Place) -> Result<()> {
    restore(place, &Store::shared(place))?;
    show_overlays(place, HKEY_LOCAL_MACHINE)
}

fn hide_overlays(place: &Place, root: HKEY) -> Result<()> {
    for (number, file) in OVERLAYS {
        let former = registry_string(root, SHELL_ICONS, number)?.unwrap_or_default();
        if tile_of(place, &former).is_none() {
            fs::write(place.shared.join(file), former)?;
        }
        set_registry_string(root, SHELL_ICONS, number, &empty(place).to_string_lossy())?;
    }
    Ok(())
}

fn show_overlays(place: &Place, root: HKEY) -> Result<()> {
    for (number, file) in OVERLAYS {
        let kept = place.shared.join(file);
        if !kept.exists() {
            continue;
        }
        let former = fs::read_to_string(&kept)?;
        match former.trim_start_matches('\u{FEFF}') {
            "" => delete_registry_value(root, SHELL_ICONS, number)?,
            former => set_registry_string(root, SHELL_ICONS, number, former)?,
        }
        fs::remove_file(kept)?;
    }
    Ok(())
}

/// Whether the shortcut arrow and the shield are gone (SPEC 11.7). False after an update that hides one more of them.
pub fn overlays_are_hidden(place: &Place) -> bool {
    overlays_are_hidden_in(place, HKEY_LOCAL_MACHINE)
}

fn overlays_are_hidden_in(place: &Place, root: HKEY) -> bool {
    let is_empty = |number| registry_string(root, SHELL_ICONS, number).ok().flatten().is_some_and(|icon| same(Path::new(&icon), &empty(place)));
    OVERLAYS.iter().all(|(number, _)| is_empty(number))
}

/// From now on the pictures, and nothing else, can be redrawn without asking for these rights again.
fn allow_redrawing(store: &Store, user: &str) -> Result<()> {
    for item in on_desktop(store) {
        let Some(id) = item.icon(store).ok().and_then(|icon| store.tile_of(&icon)) else { continue };
        for file in ["ico", "png", "txt"].map(|e| id.with_extension(e)) {
            if file.exists() {
                allow(&file, user)?;
            }
        }
    }
    Ok(())
}

/// Gives a user the right "Modify", whatever rights there are already.
fn allow(file: &Path, user: &str) -> Result<()> {
    let modify = FILE_GENERIC_READ | FILE_GENERIC_WRITE | FILE_GENERIC_EXECUTE | DELETE;
    unsafe {
        let mut sid = PSID::default();
        ConvertStringSidToSidW(&wide(user), &mut sid)?;
        let _sid = Owned::new(HLOCAL(sid.0));
        let (name, mut descriptor, mut now, mut new) = (wide(file), PSECURITY_DESCRIPTOR::default(), std::ptr::null_mut::<ACL>(), std::ptr::null_mut::<ACL>());
        GetNamedSecurityInfoW(&name, SE_FILE_OBJECT, DACL_SECURITY_INFORMATION, None, None, Some(&mut now), None, &mut descriptor).ok()?;
        let _descriptor = Owned::new(HLOCAL(descriptor.0)); // `now` lies in it
        let trustee = TRUSTEE_W { TrusteeForm: TRUSTEE_IS_SID, ptstrName: PWSTR(sid.0 as _), ..Default::default() };
        let access = EXPLICIT_ACCESS_W { grfAccessPermissions: modify.0, grfAccessMode: GRANT_ACCESS, grfInheritance: NO_INHERITANCE, Trustee: trustee };
        SetEntriesInAclW(Some(&[access]), Some(now), &mut new).ok()?;
        let _new = Owned::new(HLOCAL(new as _));
        SetNamedSecurityInfoW(&name, SE_FILE_OBJECT, DACL_SECURITY_INFORMATION, None, None, Some(new), None).ok()
    }
}

/// Whether tiles for all users wait for administrator rights: the user said no, or a new version draws them differently.
/// Reads many shortcuts: call it with `ui::work`.
pub fn shared_is_outdated(place: &Place) -> bool {
    place.icons_are_on() && (!overlays_are_hidden(place) || shared_tiles_are_outdated(place))
}

fn shared_tiles_are_outdated(place: &Place) -> bool {
    let (store, wanted) = (Store::shared(place), Wanted::now(place));
    on_desktop(&store).iter().any(|item| {
        let Ok(icon) = item.icon(&store) else { return false };
        tile_of(place, &icon).is_none_or(|id| Note::load(&id).is_ok_and(|note| !wanted.is_met_by(&note, item, &store)))
    })
}

// ---- both parts

/// How tiles have to look now.
struct Wanted {
    style: Style,
    backdrops: Backdrops,
    /// The store of all users: we may write tiles there, but not change the shortcuts.
    shared: PathBuf,
}

/// Explorer remembers pictures by the names of their files. If one changes under the same name it has to be told to forget all pictures there
/// are, and shows blank sheets all over the desktop for a tenth of a second; there is no way to tell it of a single one. So where we can
/// name another file in the item itself, we do.
fn can_be_renamed(item: &Item) -> bool {
    matches!(item, Item::Folder(_)) || matches!(item, Item::Shortcut(path) if has_extension(path, "lnk"))
}

impl Wanted {
    fn now(place: &Place) -> Self {
        Self { style: Style::load(place), backdrops: Backdrops::load(place), shared: place.shared.clone() }
    }

    fn backdrop(&self, item: &Item) -> Option<backdrop::Backdrop> {
        self.backdrops.of(&self.style, &item.to_string())
    }

    /// Something not measured yet keeps its tile: a .lnk that has just taken the place of a .url, for example, while a new Explorer
    /// is not measured for 20 seconds. It would be drawn anew twice.
    ///
    /// Nor does the wallpaper count for what can only get a new picture under the old name (see [`can_be_renamed`]).
    fn is_met_by(&self, note: &Note, item: &Item, store: &Store) -> bool {
        let follows = !same(&store.folder, &self.shared) && can_be_renamed(item);
        note.style.as_ref() == Some(&self.style.of_tiles()) && (!follows || self.backdrop(item).is_none_or(|now| note.backdrop == Some(now)))
    }
}

/// `Apply` (SPEC 11.3). This process may be ended at any moment (`bulk`): every step leaves something the next run can finish,
/// also a .url whose .lnk is there already (SPEC 11.4). True if tiles were drawn anew under their old names, which Explorer has to be told.
pub fn apply(place: &Place, store: &Store) -> Result<bool> {
    apply_drawn(place, store, Default::default(), true)
}

/// `follow`: whether new files are moved to the places of the old ones on the screen, which takes until Explorer has noticed them, up to
/// six seconds. Not needed for large icons before Explorer is restarted: they get their places from the layout file, and that is right already.
fn apply_drawn(place: &Place, store: &Store, drawn: Drawn, follow: bool) -> Result<bool> {
    apply_to(place, store, candidates(store), drawn, follow)
}

/// The same only for what lies in one of our folders, if icons are on. The caller holds [`LOCK`]. For files that have just been moved:
/// if a child sees to them later, the finished folder changes once more before the eyes of the user.
pub fn apply_in(place: &Place, folder: &Path) -> Result<()> {
    if !place.icons_are_on() {
        return Ok(());
    }
    let store = Store::own(place);
    let is_inside = |item: &Item| matches!(item, Item::Shortcut(path) | Item::Folder(path) if path.parent().is_some_and(|parent| same(parent, folder)));
    let items = on_desktop(&store).into_iter().filter(is_inside).collect();
    apply_to(place, &store, items, Default::default(), false).map(|_| ())
}

fn apply_to(place: &Place, store: &Store, items: Vec<Item>, drawn: Drawn, follow: bool) -> Result<bool> {
    let mut moved = Moved::default();
    // Before anything else: a new tile for one of the two would take away what the other still needs.
    for item in &items {
        _ = finish_link(place, store, item, follow, &mut moved);
    }
    let wanted = Wanted::now(place);
    let style = wanted.style.of_tiles();
    let has_other_style = |item: &&Item| {
        let id = item.icon(store).ok().and_then(|icon| store.tile_of(&icon));
        id.and_then(|id| Note::load(&id).ok()).is_some_and(|note| note.style.as_ref() != Some(&style))
    };
    // New names, unless the user has chosen another style: then all of them change anyway, and once is better than one by one.
    let quietly = same(&store.folder, &place.icons()) && items.iter().filter(has_other_style).count() <= 12;
    let artist = Artist { place, store, wanted, quietly, drawn: Mutex::new(drawn) };
    let mut plans = artist.plans(&items);
    for (item, plan) in items.iter().zip(&mut plans) {
        // Its former icon is written down only over there, where nobody would look for it again. So it comes back first.
        if let Ok(Plan::Foreign(id)) = plan {
            *plan = put_back(place, &Store::shared(place), item, id, follow, &mut moved).and_then(|_| artist.plan(&Gfx::new()?, item));
        }
    }
    // Copies of a shortcut show the same tile, and its files must not be written by two threads at once.
    let former = |plan: &Result<Plan>| match plan {
        Ok(Plan::Tile(tile)) => tile.former.clone(),
        _ => None,
    };
    let groups: Vec<_> = grouped(items.iter().zip(plans).map(|work| (former(&work.1), work))).into_iter().map(|group| Mutex::new(group)).collect();
    let effects = on_threads(groups.len(), Com::start, |_, n| {
        let mut work = Work { place, store, wanted: &artist.wanted, follow, redrawn: false, left: vec![], moved: Moved::default() };
        for (item, plan) in groups[n].lock().unwrap().drain(..) {
            _ = plan.and_then(|plan| work.carry_out(item, plan)); // no rights, in use or broken: it keeps its icon
        }
        (work.redrawn, work.left, work.moved)
    });
    let (mut redrawn, mut left) = (false, vec![]);
    for (anew, former, new) in effects {
        redrawn |= anew;
        left.extend(former);
        moved.0.extend(new.0);
    }
    forget_unused(store, &left);
    moved.put_in_place(place);
    Ok(redrawn)
}

/// What has the same key comes together; what has none stays alone.
fn grouped<K: PartialEq, T>(all: impl Iterator<Item = (Option<K>, T)>) -> Vec<Vec<T>> {
    let mut groups: Vec<(Option<K>, Vec<T>)> = vec![];
    for (key, one) in all {
        match groups.iter_mut().find(|(other, _)| key.is_some() && *other == key) {
            Some((_, group)) => group.push(one),
            None => groups.push((key, vec![one])),
        }
    }
    groups.into_iter().map(|(_, group)| group).collect()
}

/// Does `count` jobs on several threads and gives the results in their order. Drawing 62 icons and writing them one after the other
/// took six seconds. `start` makes what each thread needs for itself.
fn on_threads<S, R: Send>(count: usize, start: impl Fn() -> S + Sync, job: impl Fn(&mut S, usize) -> R + Sync) -> Vec<R> {
    const MOST: usize = 8; // more are hardly faster: the shell reads icons one at a time
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get()).min(MOST).min(count);
    let next = AtomicUsize::new(0);
    let work = || {
        let (mut own, mut done) = (start(), vec![]);
        loop {
            let n = next.fetch_add(1, Ordering::Relaxed);
            if n >= count {
                return done;
            }
            done.push((n, job(&mut own, n)));
        }
    };
    let mut done: Vec<_> = std::thread::scope(|scope| {
        let threads: Vec<_> = (0..threads).map(|_| scope.spawn(work)).collect();
        threads.into_iter().flat_map(|thread| thread.join().expect("no job panics")).collect()
    });
    done.sort_by_key(|(n, _)| *n);
    done.into_iter().map(|(_, result)| result).collect()
}

/// Tiles drawn ahead of time, by the names of their items.
type Drawn = HashMap<String, Box<Tile>>;

/// Finds out what is to be done and draws the pictures, which takes nearly all of the time. Changes nothing.
struct Artist<'a> {
    place: &'a Place,
    store: &'a Store,
    wanted: Wanted,
    quietly: bool,
    drawn: Mutex<Drawn>,
}

enum Plan {
    Nothing,
    /// A shortcut of all users that now lies on the desktop of this one. It still has its tile from there.
    Foreign(PathBuf),
    /// The tile is as it should be.
    Keep(PathBuf, Note),
    Tile(Box<Tile>),
}

struct Tile {
    former: Option<PathBuf>,
    note: Note,
    backdrop: Option<backdrop::Backdrop>,
    /// The item gets another tile in place of the former one.
    rename: bool,
    picture: Vec<u8>,
    /// What it was drawn from, if that has to be written.
    png: Option<Vec<u8>>,
}

impl Artist<'_> {
    fn plans(&self, items: &[Item]) -> Vec<Result<Plan>> {
        let start = || {
            let com = Com::start();
            (Gfx::new(), com)
        };
        on_threads(items.len(), start, |(gfx, _), n| self.plan(gfx.as_ref().map_err(Clone::clone)?, &items[n]))
    }

    fn draw_ahead(&self, items: &[Item]) -> Drawn {
        let tiles = items.iter().zip(self.plans(items)).filter_map(|(item, plan)| if let Ok(Plan::Tile(tile)) = plan { Some((item.to_string(), tile)) } else { None });
        tiles.collect()
    }

    fn plan(&self, gfx: &Gfx, item: &Item) -> Result<Plan> {
        let store = self.store;
        let icon = item.icon(store)?;
        let former = store.tile_of(&icon);
        if former.is_none() && let Some(id) = tile_of(self.place, &icon) {
            return Ok(if same(&store.folder, &self.place.icons()) { Plan::Foreign(id) } else { Plan::Nothing }); // of the other store
        }
        if former.is_none() && matches!(item, Item::Folder(path) if path.join("desktop.ini").exists()) {
            return Ok(Plan::Nothing); // it could not be read when the items were listed. Taking the tile away again would delete it
        }
        let backdrop = self.wanted.backdrop(item);
        let mut note = match &former {
            Some(id) => Note::load(id)?,
            None => Note { former: icon, ..Default::default() },
        };
        if item.is_in_registry() {
            note.registry = item.to_string(); // also if the work was interrupted before it was written
        }
        if let Some(id) = former.as_ref().filter(|_| self.wanted.is_met_by(&note, item, store)) {
            return Ok(Plan::Keep(id.clone(), note));
        }

        let rename = former.is_some() && self.quietly && can_be_renamed(item);
        let ahead = self.drawn.lock().unwrap().remove(&item.to_string());
        if let Some(tile) = ahead.filter(|t| t.former == former && t.note == note && t.backdrop == backdrop && t.rename == rename) {
            return Ok(Plan::Tile(tile)); // nothing has changed since
        }

        let (source, found) = match &former {
            Some(id) => source_of_tile(self.place, gfx, item, id, &note),
            None => {
                item.check_writable()?; // without the right to change it, nothing is to be left behind
                first_source(gfx, item, &store.desktop).map(|source| (source, true))
            }
        }
        .ok_or(ERROR_INVALID_DATA)?;
        // Not written over needlessly: it may be the only one there is.
        let png = if found || rename { Some(gfx.png_of(&source)?) } else { None };
        let Some(drawing) = Drawing::new(source) else { return Ok(Plan::Nothing) };
        let picture = drawing.icon(gfx, &self.wanted.style, backdrop)?;
        Ok(Plan::Tile(Box::new(Tile { former, note, backdrop, rename, picture, png })))
    }
}

/// Changes the files of one item.
struct Work<'a> {
    place: &'a Place,
    store: &'a Store,
    wanted: &'a Wanted,
    follow: bool,
    redrawn: bool,
    /// Tiles whose item has got another one.
    left: Vec<PathBuf>,
    moved: Moved,
}

impl Work<'_> {
    fn carry_out(&mut self, item: &Item, plan: Plan) -> Result<()> {
        let store = self.store;
        let Tile { former, mut note, backdrop, rename, picture, png } = match plan {
            Plan::Nothing | Plan::Foreign(_) => return Ok(()),
            Plan::Keep(id, mut note) => return self.replace_url(item, &id, &mut note), // one that could not be replaced earlier
            Plan::Tile(tile) => *tile,
        };
        let id = match &former {
            Some(id) if !rename => id.clone(),
            _ => store.new_id()?,
        };

        // Not done until the end, not even for the style it had before. The registry is found again only by line 3, so it is kept from the start.
        note.style = (former.is_some() || item.is_in_registry()).then(String::new);
        let written = (|| {
            note.save(&id)?; // before the item changes, so the way back is never lost
            fs::write(id.with_extension("ico"), picture)?;
            if let Some(png) = png {
                fs::write(id.with_extension("png"), png)?;
            }
            if former.as_ref() == Some(&id) {
                return Ok(());
            }
            let before = match (item, &former) {
                (_, Some(former)) => Some(former.with_extension("bak")),
                (Item::Shortcut(path), None) => Some(path.clone()),
                _ => None,
            };
            if let Some(before) = before.filter(|b| b.exists()) {
                fs::copy(before, id.with_extension("bak"))?;
            }
            item.set_icon(store, &picture_of(&id))
        })();
        // Or something broken would leave four more files at every refresh. Only if it surely shows something else: if it can just not be read
        // at the moment, these files may hold the only copy of its former icon.
        if former.as_ref() != Some(&id) && item.icon(store).is_ok_and(|icon| store.tile_of(&icon).is_none_or(|shown| !same(&shown, &id))) {
            forget(&id);
        }
        written?;
        match (&former, item) {
            (Some(former), Item::Shortcut(path) | Item::Folder(path)) if rename => {
                self.left.push(former.clone());
                notify(SHCNE_UPDATEITEM, path);
            }
            (Some(_), _) => self.redrawn = true,
            _ => {}
        }
        note = Note { style: Some(self.wanted.style.of_tiles()), searched: true, backdrop, ..note };
        note.save(&id)?;
        self.replace_url(item, &id, &mut note)
    }

    /// Explorer shows every few .url with a small picture in a frame, whatever its icon file holds. A .lnk to the same address is always right.
    fn replace_url(&mut self, item: &Item, id: &Path, note: &mut Note) -> Result<()> {
        let Item::Shortcut(url) = item else { return Ok(()) };
        let link = url.with_extension("lnk");
        if !has_extension(url, "url") || link.exists() || !id.with_extension("bak").exists() {
            return Ok(());
        }
        let address = read_ini(url, "InternetShortcut", "URL");
        if address.is_empty() {
            return Ok(());
        }
        let mut make = || {
            let new = Link::new()?;
            new.set_target(&address)?;
            new.set_icon(id.with_extension("ico"), 0)?;
            new.save(&link)?;
            if Link::open(&link)?.icon()? != picture_of(id) {
                return Err(ERROR_INVALID_DATA.into());
            }
            note.url = true;
            note.save(id)
        };
        if let Err(e) = make() {
            _ = fs::remove_file(&link); // the .url is still there
            return Err(e);
        }
        exchange(self.place, url, &link, self.follow, &mut self.moved)
    }
}

/// The icon of this tile as items have it.
fn picture_of(id: &Path) -> String {
    format!("{},0", id.with_extension("ico").display())
}

fn shows(item: &Item, store: &Store, id: &Path) -> bool {
    item.icon(store).ok().and_then(|icon| store.tile_of(&icon)).is_some_and(|shown| same(&shown, id))
}

fn forget(id: &Path) {
    for extension in ["ico", "txt", "bak", "png"] {
        _ = fs::remove_file(id.with_extension(extension));
    }
}

/// A copy of a shortcut shows the same tile as the original, and may still need it if it could not be changed.
fn forget_unused(store: &Store, ids: &[PathBuf]) {
    if ids.is_empty() {
        return;
    }
    let items = on_desktop(store);
    if items.iter().any(|item| matches!(item, Item::Shortcut(path) if is_in_use(path))) {
        return; // it may show one of them
    }
    let used: Vec<_> = items.iter().filter_map(|item| store.tile_of(&item.icon(store).ok()?)).collect();
    ids.iter().filter(|id| !used.iter().any(|u| same(u, id))).for_each(|id| forget(id));
}

// ---- a .url and the .lnk in its place

/// Whether this .url is the one behind the tile of the .lnk beside it: the process ended while one of the two took the place of the other.
/// Either the .url still has the tile, or `restore` has just put it back.
fn is_twin(url: &Path, store: &Store, id: &Path, note: &Note) -> bool {
    if shows(&Item::Shortcut(url.to_owned()), store, id) {
        return true;
    }
    let (Ok(now), Ok(before)) = (fs::read(url), fs::read(id.with_extension("bak"))) else { return false };
    now == before || note.url && now.iter().all(|b| *b == 0) // empty: it was ended in the middle of the copy
}

/// If `item` is a .lnk that was made for a .url which is still there: the rest of the work.
fn finish_link(place: &Place, store: &Store, item: &Item, follow: bool, moved: &mut Moved) -> Result<()> {
    let Item::Shortcut(link) = item else { return Ok(()) };
    let url = link.with_extension("url");
    if !has_extension(link, "lnk") || !url.exists() {
        return Ok(());
    }
    let Some(id) = store.tile_of(&item.icon(store)?) else { return Ok(()) };
    let mut note = Note::load(&id)?;
    if !id.with_extension("bak").exists() || !is_twin(&url, store, &id, &note) {
        return Ok(());
    }
    if !note.url {
        note.url = true;
        note.style.get_or_insert_default(); // with one line only it would not be kept
        note.save(&id)?;
    }
    // If `restore` was interrupted, the .url is the new one, and lies anywhere.
    let settled = shows(&Item::Shortcut(url.clone()), store, &id);
    exchange(place, &url, link, settled && follow, moved)
}

/// The new file takes over the place of the old one, in the remembered layouts and, if `follow`, on the screen. Then the old one goes.
fn exchange(place: &Place, old: &Path, new: &Path, follow: bool, moved: &mut Moved) -> Result<()> {
    let mut at = None;
    let is_in = |desktop: &Path| old.parent().is_some_and(|folder| same(folder, desktop));
    let is_shared = is_in(&place.public_desktop);
    if is_shared || is_in(&place.desktop) {
        if follow && is_live(place) {
            at = Desktop::open().and_then(|desktop| if is_shared { desktop.shared_icon(old) } else { desktop.icon(old) }).ok();
        }
        layout::exchange(place, &Pidl::of(old)?, &Pidl::of(new)?)?;
    }
    fs::remove_file(old)?;
    moved.0.extend(at.map(|at| (new.to_owned(), at)));
    Ok(())
}

/// New files and the places on the screen that they belong in.
#[derive(Default)]
struct Moved(Vec<(PathBuf, RECT)>);

impl Moved {
    /// Explorer needs a moment to notice new files and puts them wherever there is room.
    fn put_in_place(mut self, place: &Place) {
        if !is_live(place) {
            return;
        }
        for _ in 0..60 {
            if self.0.is_empty() {
                return;
            }
            if let Ok(desktop) = Desktop::open() {
                self.0.retain(|(path, at)| !desktop.put(path, *at).unwrap_or(false));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

// ---- back again

/// `Restore` (SPEC 11.6). True if anything had a tile.
pub fn restore(place: &Place, store: &Store) -> Result<bool> {
    Ok(restore_all(place, store, &candidates(store), true))
}

/// `follow` as for [`apply_drawn`].
fn restore_all(place: &Place, store: &Store, items: &[Item], follow: bool) -> bool {
    // A .lnk and a .url of the same name may be the two halves of an interrupted exchange, so they are seen to by one thread.
    let name = |item: &Item| if let Item::Shortcut(path) = item { Some(path.with_extension("").to_string_lossy().to_lowercase()) } else { None };
    let groups = grouped(items.iter().map(|item| (name(item), item)));
    let effects = on_threads(groups.len(), Com::start, |_, n| {
        let (mut done, mut moved) = (vec![], Moved::default());
        for item in &groups[n] {
            let Some(id) = item.icon(store).ok().and_then(|icon| store.tile_of(&icon)) else { continue };
            if put_back(place, store, item, &id, follow, &mut moved).is_ok() {
                done.push(id);
            }
        }
        (done, moved.0)
    });
    let (done, moved): (Vec<_>, Vec<_>) = effects.into_iter().unzip();
    let done = done.concat();
    // The others, of a shortcut moved elsewhere for example, stay.
    forget_unused(store, &done);
    Moved(moved.concat()).put_in_place(place);
    !done.is_empty()
}

fn put_back(place: &Place, store: &Store, item: &Item, id: &Path, follow: bool, moved: &mut Moved) -> Result<()> {
    let note = Note::load(id)?;
    let Item::Shortcut(path) = item else { return item.set_icon(store, &note.former) };
    let (url, link, copy) = (path.with_extension("url"), path.with_extension("lnk"), id.with_extension("bak"));
    let has_tile = shows(&Item::Shortcut(url.clone()), store, id);
    let is_twin = is_twin(&url, store, id, &note);
    if !is_twin && !note.url || has_tile && !copy.exists() {
        return item.set_icon(store, &note.former);
    }
    if url.exists() && !is_twin {
        return Err(ERROR_FILE_EXISTS.into()); // not ours
    }
    if is_twin {
        write_over(&url, &fs::read(copy)?)?; // `copy` would leave it empty for a moment
    } else {
        fs::copy(copy, &url)?;
    }
    // Without a .lnk of this tile there was only the .url, and that is as it was.
    if link.exists() && store.tile_of(&Item::Shortcut(link.clone()).icon(store)?).is_some_and(|shown| same(&shown, id)) {
        exchange(place, &link, &url, !has_tile && follow, moved)?;
    }
    Ok(())
}

// ---- sources

fn first_source(gfx: &Gfx, item: &Item, desktop: &Path) -> Option<Image> {
    match item {
        Item::Type(name) => source_of(&types_on(desktop).into_iter().find(|t| t.0.eq_ignore_ascii_case(name))?.1),
        Item::Bin { full } => bin_icon(gfx, *full).ok(),
        Item::Folder(path) => source_of(path),
        Item::Shortcut(path) => Some(better::find(gfx, path, source_of(path)?)),
    }
}

/// What an existing tile was drawn from, and whether it had to be searched for: it is not there in tiles of the first version,
/// and all are searched for once more when that is done in a better way.
fn source_of_tile(place: &Place, gfx: &Gfx, item: &Item, id: &Path, note: &Note) -> Option<(Image, bool)> {
    let stored = || gfx.load(&id.with_extension("png"), |_| 0).ok().map(|source| (source, false));
    match item {
        Item::Shortcut(path) if !note.searched => search_again(place, gfx, path, id, note).map(|source| (source, true)),
        Item::Shortcut(path) => stored().or_else(|| search_again(place, gfx, path, id, note).map(|source| (source, true))),
        _ => stored(),
    }
}

/// From what is known about the time before the tile.
fn search_again(place: &Place, gfx: &Gfx, path: &Path, id: &Path, note: &Note) -> Option<Image> {
    let file = expand(split(&note.former).0);
    let is_foreign = has_extension(Path::new(&file), "ico") && tile_of(place, &file).is_none();
    let largest = if is_foreign { ico::load(gfx, Path::new(&file), usize::MAX).ok() } else { None };
    let source = largest.or_else(|| {
        // The shell is asked about the untouched copy.
        let extension = if note.url { "url".into() } else { path.extension()?.to_owned() };
        let copy = std::env::temp_dir().join(format!("{:?}", GUID::new().ok()?)).with_extension(extension);
        let source = fs::copy(id.with_extension("bak"), &copy).ok().and_then(|_| source_of(&copy));
        _ = fs::remove_file(copy);
        source
    })?;
    Some(better::find(gfx, path, source))
}

/// The file with the tile of an item, if it has one.
pub fn file_of(place: &Place, path: &Path) -> Option<PathBuf> {
    tile_at(place, path).map(|(_, id)| id.with_extension("ico"))
}

/// The tile an item has, if it has one.
fn tile_at(place: &Place, path: &Path) -> Option<(Item, PathBuf)> {
    let item = Item::at(path);
    let id = tile_of(place, &item.icon(&Store::own(place)).ok()?)?;
    Some((item, id))
}

/// The tile of an item in a panel or on a folder icon (SPEC 11.8), premultiplied like everything that is drawn;
/// None if icons are off or there is nothing to see.
pub fn image(place: &Place, gfx: &Gfx, path: &Path, pixels: usize) -> Option<Picture> {
    if !place.icons_are_on() {
        return None;
    }
    if let Some((_, id)) = tile_at(place, path) {
        // From the file itself: the shell remembers the former icon of a .url for as long as this process runs.
        return ico::load(gfx, &id.with_extension("ico"), pixels.min(256)).ok().map(|image| image.premultiplied());
    }
    let wanted = Wanted::now(place);
    let backdrop = wanted.backdrops.of(&wanted.style, &path.to_string_lossy());
    Drawing::new(source_of(path)?)?.tile(gfx, pixels, &wanted.style, backdrop).ok()
}

/// What the tile of an item is drawn from, whether it has one or not. For the opening animation and the preview.
pub fn source_for(place: &Place, gfx: &Gfx, path: &Path) -> Option<Image> {
    match tile_at(place, path) {
        Some((item, id)) => source_of_tile(place, gfx, &item, &id, &Note { searched: true, ..Note::load(&id).ok()? }).map(|source| source.0),
        None => source_of(path),
    }
}

const WELL_KNOWN: [&str; 11] =
    ["Steam", "Blender", "Discord", "Spotify", "Google Chrome", "Visual Studio Code", "Firefox", "WhatsApp", "Epic Games Launcher", "Obsidian", "Microsoft Edge"];

/// Up to five well-known programs for the preview in the settings (SPEC 11.8), then parts of Windows. Never whatever else lies on the desktop.
/// Slow: call it with `ui::work`.
pub fn samples(place: &Place, gfx: &Gfx) -> Vec<Image> {
    let mut shortcuts = vec![];
    for store in [Store::own(place), Store::shared(place)] {
        shortcuts.extend(on_desktop(&store).into_iter().filter_map(|item| if let Item::Shortcut(path) = item { Some(path) } else { None }));
    }
    for menu in [&FOLDERID_Programs, &FOLDERID_CommonPrograms] {
        known_folder(menu).iter().for_each(|menu| links_below(Path::new(menu), &mut shortcuts));
    }
    let windows = PathBuf::from(known_folder(&FOLDERID_Windows).unwrap_or_default());
    let parts = ["explorer.exe", "notepad.exe", "regedit.exe", r"System32\cmd.exe", r"System32\Taskmgr.exe"].map(|part| windows.join(part));
    well_known(&shortcuts).into_iter().chain(parts).filter_map(|path| source_for(place, gfx, &path)).take(5).collect()
}

/// For each program the shortest match: "Steam" rather than "Steam Support Center".
fn well_known(shortcuts: &[PathBuf]) -> Vec<PathBuf> {
    let name = |path: &Path| path.file_stem().unwrap_or_default().to_string_lossy().to_lowercase();
    let find = |known: &str| shortcuts.iter().filter(|path| name(path).starts_with(&known.to_lowercase())).min_by_key(|path| name(path).chars().count());
    WELL_KNOWN.iter().filter_map(|known| find(known).cloned()).collect()
}

fn links_below(folder: &Path, found: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        let path = entry.path();
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            links_below(&path, found);
        } else if has_extension(&path, "lnk") {
            found.push(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::folder;
    use crate::style::Look;
    use crate::place::TestFolder;
    use crate::shell::{Com, address_of, write_ini};
    use crate::system::TestRegistry;
    use std::os::windows::fs::OpenOptionsExt;
    use std::time::SystemTime;

    const URL: &[u8] = b"[InternetShortcut]\r\nURL=https://example.com/\r\n";
    const REGEDIT: &str = r"C:\Windows\regedit.exe,0";

    struct Test {
        gfx: Gfx,
        place: Place,
        /// Not the program's own: nothing is done quietly in it.
        store: Store,
        _folder: TestFolder,
        _com: Com,
    }

    impl Test {
        fn new() -> Self {
            let com = Com::start().unwrap();
            let folder = TestFolder::new();
            let place = folder.place();
            let store = Store { folder: folder.join("Store"), desktop: place.desktop.clone(), registry: None };
            for folder in [&store.folder, &place.icons()] {
                fs::create_dir(folder).unwrap();
            }
            Self { gfx: Gfx::new().unwrap(), place, store, _folder: folder, _com: com }
        }

        fn own(&self) -> Store {
            Store::own(&self.place)
        }

        fn file(&self, name: &str) -> PathBuf {
            self.place.desktop.join(name)
        }

        /// To notepad, with arguments and the icon of regedit.
        fn link(&self, name: &str) -> PathBuf {
            let link = Link::new().unwrap();
            link.set_target(r"C:\Windows\notepad.exe").unwrap();
            link.set_arguments("/p x").unwrap();
            link.set_icon(r"C:\Windows\regedit.exe", 0).unwrap();
            link.save(self.file(name)).unwrap();
            self.file(name)
        }

        fn apply(&self, store: &Store) -> bool {
            apply(&self.place, store).unwrap()
        }

        fn restore(&self, store: &Store) -> bool {
            restore(&self.place, store).unwrap()
        }

        fn look(&self, look: &str) {
            write_ini(&self.place.settings(), "Style", "Look", Some(look)).unwrap();
        }
    }

    fn names(folder: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(folder).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        names
    }

    fn icon(path: &Path) -> String {
        Item::at(path).icon(&Store { folder: PathBuf::new(), desktop: PathBuf::new(), registry: None }).unwrap()
    }

    fn id_of(path: &Path, store: &Store) -> PathBuf {
        store.tile_of(&icon(path)).unwrap()
    }

    fn lock(file: &Path, on: bool) {
        let mut rights = fs::metadata(file).unwrap().permissions();
        rights.set_readonly(on);
        fs::set_permissions(file, rights).unwrap();
    }

    /// Everything in a folder and below it, with its time.
    fn snapshot(folder: &Path) -> Vec<(PathBuf, SystemTime, Vec<u8>)> {
        let mut found = vec![];
        for entry in fs::read_dir(folder).unwrap().flatten() {
            if entry.path().is_dir() {
                found.extend(snapshot(&entry.path()));
            } else {
                found.push((entry.path(), entry.metadata().unwrap().modified().unwrap(), fs::read(entry.path()).unwrap()));
            }
        }
        found.sort();
        found
    }

    /// An installer writes to the desktop of all users. Not what has its tile there already, and not twice after an update.
    #[test]
    fn what_an_installer_brings_comes_to_the_user() {
        let test = Test::new();
        fs::write(test.place.icons().join("on"), "").unwrap();
        let public = |name: &str| test.place.public_desktop.join(name);
        let install = |name: &str| { fs::rename(test.link("made.lnk"), public(name)).unwrap(); public(name) };
        install("Old.lnk");
        turn_on_tiles_of_all(&test);
        let tiled = icon(&public("Old.lnk"));
        install("New.lnk");
        fs::write(public("Site.url"), URL).unwrap();
        fs::write(public("Read me.txt"), "x").unwrap();
        refresh(&test.place, true).unwrap();
        assert_eq!((names(&test.place.desktop), names(&test.place.public_desktop)), (vec!["New.lnk".into(), "Site.lnk".into()], vec!["Old.lnk".into(), "Read me.txt".into()]));
        assert!(id_of(&test.file("New.lnk"), &test.own()).with_extension("ico").exists() && icon(&public("Old.lnk")) == tiled);
        assert_eq!(Link::open(test.file("New.lnk")).unwrap().arguments().unwrap(), "/p x");
        // An update writes it again, also if it lies in a folder of ours by now; another program of that name is another one.
        let before = names(&test.place.desktop);
        install("New.lnk");
        fs::write(public("Site.url"), URL).unwrap();
        refresh(&test.place, true).unwrap();
        assert_eq!((names(&test.place.desktop), names(&test.place.public_desktop).len()), (before, 2));
        let other = Link::open(install("New.lnk")).unwrap();
        other.set_arguments("/other").unwrap();
        other.save(public("New.lnk")).unwrap();
        refresh(&test.place, true).unwrap();
        assert_eq!(names(&test.place.desktop), ["New (2).lnk", "New.lnk", "Site.lnk"]);
        // Off: nothing is touched.
        fs::remove_file(test.place.icons().join("on")).unwrap();
        install("Third.lnk");
        refresh(&test.place, true).unwrap();
        assert!(public("Third.lnk").exists());
    }

    fn turn_on_tiles_of_all(test: &Test) {
        let store = Store::shared(&test.place);
        fs::create_dir_all(&store.folder).unwrap();
        test.apply(&store);
    }

    /// Checks 25 to 28.
    #[test]
    fn shortcuts_get_tiles_and_lose_them_again() {
        let test = Test::new();
        let a = test.link("a.lnk");
        fs::write(test.file("b.url"), URL).unwrap();
        fs::write(test.store.folder.join("no-arrow.ico"), "left over").unwrap();

        assert!(!test.apply(&test.store));
        let id = id_of(&a, &test.store);
        assert_eq!(icon(&a), format!(r"{}\{},0", test.store.folder.display(), id.with_extension("ico").file_name().unwrap().display()));
        assert_eq!(names(&test.place.desktop), ["a.lnk", "b.lnk"]);
        assert_eq!(address_of(&test.file("b.lnk")).unwrap(), "https://example.com/");
        let note = Note::load(&id).unwrap();
        assert!(note.former == REGEDIT && note.style == Some(Style::default().of_tiles()) && note.searched && !note.url);
        assert!(Note::load(&id_of(&test.file("b.lnk"), &test.store)).unwrap().url);
        test.gfx.load(&id.with_extension("ico"), |sizes| { assert_eq!(sizes, ico::SIZES.map(|s| (s as u32, s as u32))); 0 }).unwrap();

        let before = snapshot(&test.store.folder);
        assert!(!test.apply(&test.store) && snapshot(&test.store.folder) == before);

        let c = test.file("c.lnk");
        fs::rename(&a, &c).unwrap();
        assert!(test.restore(&test.store));
        let link = Link::open(&c).unwrap();
        assert_eq!((icon(&c).as_str(), link.arguments().unwrap().as_str()), (REGEDIT, "/p x"));
        assert_eq!(address_of(&c).unwrap().to_lowercase(), r"c:\windows\notepad.exe");
        assert_eq!(names(&test.place.desktop), ["b.url", "c.lnk"]);
        assert_eq!(fs::read(test.file("b.url")).unwrap(), URL);
        assert_eq!(names(&test.store.folder), ["no-arrow.ico"]);
        assert!(!test.restore(&test.store));
    }

    #[test]
    fn a_long_address_survives() {
        let test = Test::new();
        let address = format!("https://example.com/{}", "a".repeat(1980));
        fs::write(test.file("b.url"), format!("[InternetShortcut]\r\nURL={address}\r\n")).unwrap();
        test.apply(&test.store);
        assert_eq!(names(&test.place.desktop), ["b.lnk"]);
        assert_eq!(address_of(&test.file("b.lnk")).unwrap(), address);
    }

    /// The process was ended while a .url was replaced or put back (SPEC 11.4).
    #[test]
    fn interrupted_replacing_is_finished_in_both_directions() {
        #[derive(Clone, Copy, Debug)]
        enum Url { WithTile, PutBack, Empty }
        let cases = [(Url::WithTile, false), (Url::WithTile, true), (Url::PutBack, true), (Url::Empty, true)];
        for (state, noted) in cases {
            for (backwards, look) in [(false, "Dark"), (true, "Dark"), (false, "Light")] {
                let test = Test::new();
                let (url, link) = (test.file("b.url"), test.file("b.lnk"));
                let interrupt = || {
                    fs::write(&url, URL).unwrap();
                    test.apply(&test.own());
                    let id = id_of(&link, &test.own());
                    let picture = id.with_extension("ico");
                    match state {
                        Url::WithTile => fs::write(&url, url_with_icon(URL, Some((&picture, 0))).unwrap()).unwrap(),
                        Url::PutBack => fs::write(&url, URL).unwrap(),
                        Url::Empty => fs::write(&url, "").unwrap(),
                    }
                    Note { url: noted, ..Note::load(&id).unwrap() }.save(&id).unwrap();
                    assert!(url.exists() && link.exists());
                    test.look(look);
                };

                interrupt();
                let mut items = candidates(&test.own());
                assert_eq!(items.len(), 2);
                if backwards {
                    items.reverse();
                }
                assert!(restore_all(&test.place, &test.own(), &items, true), "{state:?} {noted} {backwards}");
                assert_eq!((names(&test.place.desktop), fs::read(&url).unwrap()), (vec!["b.url".to_owned()], URL.to_vec()), "{state:?} {noted} {backwards}");
                assert!(names(&test.place.icons()).is_empty());

                fs::remove_file(&url).unwrap();
                test.look("Dark");
                interrupt();
                test.apply(&test.own());
                assert_eq!(names(&test.place.desktop), ["b.lnk"], "{state:?} {noted} {look}");
                let id = id_of(&link, &test.own());
                assert_eq!((address_of(&link).unwrap().as_str(), names(&test.place.icons()).len()), ("https://example.com/", 4));
                assert!(Note::load(&id).unwrap().url);
                assert!(test.restore(&test.own()) && fs::read(&url).unwrap() == URL && names(&test.place.desktop) == ["b.url"]);
            }
        }
    }

    #[test]
    fn files_of_the_user_are_not_overwritten() {
        let test = Test::new();
        fs::write(test.file("b.url"), URL).unwrap();
        test.apply(&test.store);
        let other = b"[InternetShortcut]\r\nURL=https://example.org/\r\n";
        fs::write(test.file("b.url"), other).unwrap();
        assert!(!test.restore(&test.store));
        assert_eq!((names(&test.place.desktop), fs::read(test.file("b.url")).unwrap()), (vec!["b.lnk".to_owned(), "b.url".to_owned()], other.to_vec()));
        // The new one gets a tile of its own, but the .lnk in the way is not its.
        test.apply(&test.store);
        assert_eq!(names(&test.place.desktop), ["b.lnk", "b.url"]);
        assert_eq!(address_of(&test.file("b.lnk")).unwrap(), "https://example.com/");
        fs::remove_file(test.file("b.lnk")).unwrap();
        test.apply(&test.store); // tried again
        assert_eq!((names(&test.place.desktop), address_of(&test.file("b.lnk")).unwrap()), (vec!["b.lnk".to_owned()], "https://example.org/".to_owned()));
        // A .url that still has its tile, without a .lnk.
        let id = id_of(&test.file("b.lnk"), &test.store);
        fs::remove_file(test.file("b.lnk")).unwrap();
        fs::write(test.file("b.url"), url_with_icon(other, Some((&id.with_extension("ico"), 0))).unwrap()).unwrap();
        assert!(test.restore(&test.store) && fs::read(test.file("b.url")).unwrap() == other);
    }

    #[test]
    fn an_interrupted_tile_is_finished() {
        let test = Test::new();
        let a = test.link("a.lnk");
        test.apply(&test.store);
        let id = id_of(&a, &test.store);
        for note in [REGEDIT, "C:\\Windows\\regedit.exe,0\n5 Dark False  \n\n\n"] {
            fs::write(id.with_extension("txt"), note).unwrap();
            assert!(test.apply(&test.store));
            let note = Note::load(&id).unwrap();
            assert_eq!((note.former.as_str(), note.style, note.searched), (REGEDIT, Some(Style::default().of_tiles()), true));
        }
        // What it was drawn from is lost: the untouched copy still knows.
        fs::write(id.with_extension("png"), "damaged").unwrap();
        test.look("Light");
        assert!(test.apply(&test.store));
        assert!(source_for(&test.place, &test.gfx, &a).is_some() && test.gfx.load(&id.with_extension("png"), |_| 0).is_ok());
        assert!(test.restore(&test.store) && icon(&a) == REGEDIT);
    }

    #[test]
    fn what_cannot_be_changed_leaves_nothing_behind() {
        let test = Test::new();
        fs::write(test.file("broken.url"), "URL=https://example.com/").unwrap();
        let locked = test.link("locked.lnk");
        lock(&locked, true);
        test.apply(&test.store);
        assert!(names(&test.store.folder).is_empty() && icon(&locked) == REGEDIT);
        lock(&locked, false);

        // A copy of it that cannot be changed now still needs the tile that the other one leaves.
        test.apply(&test.own());
        let (copy, former) = (test.file("copy.lnk"), id_of(&locked, &test.own()));
        fs::copy(&locked, &copy).unwrap();
        lock(&copy, true);
        test.look("Light");
        test.apply(&test.own());
        assert!(id_of(&locked, &test.own()) != former && id_of(&copy, &test.own()) == former && Note::load(&former).unwrap().former == REGEDIT);
        fs::copy(&copy, test.file("third.lnk")).unwrap();
        lock(&test.file("third.lnk"), false);
        assert!(test.restore(&test.own()) && icon(&test.file("third.lnk")) == REGEDIT); // the locked one keeps the tile of both
        assert!(id_of(&copy, &test.own()) == former && Note::load(&former).unwrap().former == REGEDIT);
        lock(&copy, false);
        // Nor is it known what one shows that somebody has for himself.
        fs::copy(&copy, test.file("third.lnk")).unwrap();
        let held = fs::OpenOptions::new().read(true).share_mode(0).open(&copy).unwrap();
        assert!(test.restore(&test.own()) && icon(&test.file("third.lnk")) == REGEDIT);
        drop(held);
        assert!(test.restore(&test.own()) && icon(&copy) == REGEDIT && names(&test.place.icons()).is_empty());
    }

    /// Up to 12 outdated tiles get new names, which spares the desktop the blinking.
    /// Told to forget its pictures Explorer shows blank sheets everywhere, so the wallpaper must never be a reason for that.
    #[test]
    fn the_wallpaper_makes_nothing_else_blink() {
        let test = Test::new();
        test.look("Clear");
        let (own, shared) = (test.own(), Store::shared(&test.place));
        fs::create_dir(&test.place.shared).unwrap();
        let links: Vec<_> = (0..20).map(|n| test.link(&format!("{n}.lnk"))).collect();
        let public = test.place.public_desktop.join("p.lnk");
        fs::copy(&links[0], &public).unwrap();
        fs::create_dir(test.file("Plain")).unwrap();
        let measured = |corners: &str| {
            let paths = links.iter().chain([&public]).cloned().chain([test.file("Plain")]);
            fs::write(test.place.install.join("backdrops.txt"), paths.map(|path| format!("{}|{corners}\r\n", path.display())).collect::<String>()).unwrap();
        };
        measured("0 0 0 0");
        for store in [&own, &shared] {
            test.apply(store);
        }
        let icons = || links.iter().chain([&public]).map(|link| icon(link)).chain([Item::Folder(test.file("Plain")).icon(&own).unwrap()]).collect::<Vec<_>>();
        let before = icons();
        assert!(before.iter().all(|icon| tile_of(&test.place, icon).is_some()));
        measured("8 8 8 8");
        assert!(!test.apply(&own) && !test.apply(&shared)); // Explorer is told of nothing
        let after = icons();
        for (n, (before, after)) in before.iter().zip(&after).enumerate() {
            assert_eq!(before == after, n == 20, "{n}"); // all but that of all users have a picture of another name
        }
        assert!(!test.apply(&own) && icons() == after);
        // They all come back.
        test.restore(&own);
        assert!(links.iter().all(|link| icon(link) == REGEDIT) && !test.file("Plain").join("desktop.ini").exists());
        test.look("Dark");
        assert!(test.apply(&shared)); // another style is worth it
    }

    /// Its icon must neither be lost there nor stay when icons are turned off.
    #[test]
    fn a_plain_folder_in_an_ios_folder_keeps_its_tile() {
        let test = Test::new();
        let own = test.own();
        let ours = folder::create(&test.place, &Gfx::new().unwrap()).unwrap();
        let (outside, inside) = (test.file("Plain"), ours.join("Plain"));
        fs::create_dir(&outside).unwrap();
        test.apply(&own);
        fs::rename(&outside, &inside).unwrap();
        test.apply(&own);
        let tile = Item::Folder(inside.clone()).icon(&own).unwrap();
        assert!(tile_of(&test.place, &tile).is_some_and(|id| id.with_extension("ico").exists()));
        test.restore(&own);
        assert!(!inside.join("desktop.ini").exists() && folder::is_ours(&ours));
    }

    #[test]
    fn a_few_are_redrawn_quietly() {
        let test = Test::new();
        let own = test.own();
        let links: Vec<_> = (0..13).map(|i| test.link(&format!("{i}.lnk"))).collect();
        test.apply(&own);
        let ids = || links.iter().filter(|l| l.exists()).map(|l| id_of(l, &own)).collect::<Vec<_>>();
        let first = ids();
        test.look("Light");
        assert!(test.apply(&own) && ids() == first); // 13: the same names

        fs::remove_file(&links[12]).unwrap();
        forget(&first[12]);
        fs::copy(&links[0], &links[1]).unwrap(); // two with the same tile
        forget(&first[1]);
        test.look("Dark");
        assert!(!test.apply(&own));
        let second = ids();
        assert!(second.iter().all(|id| !first.contains(id)) && second[0] != second[1]);
        assert_eq!(names(&own.folder).len(), 12 * 4); // the former ones are gone
        assert!(test.restore(&own) && links[..12].iter().all(|l| icon(l) == REGEDIT) && names(&own.folder).is_empty());
    }

    #[test]
    fn what_is_not_measured_keeps_its_tile() {
        let test = Test::new();
        test.look("Clear");
        let a = test.link("a.lnk");
        test.apply(&test.store);
        let id = id_of(&a, &test.store);
        let note = Note { backdrop: Some(backdrop::Backdrop([8, 8, 6, 7])), ..Note::load(&id).unwrap() };
        note.save(&id).unwrap();
        assert!(!test.apply(&test.store) && Note::load(&id).unwrap() == note);
    }

    /// Holds with and without measurements.
    #[test]
    fn tiles_follow_the_wallpaper() {
        let test = Test::new();
        test.look("Clear");
        let a = test.link("a.lnk");
        for corners in ["1 1 0 2", "8 8 6 7"] {
            fs::write(test.place.install.join("backdrops.txt"), format!("{}|{corners}\r\n", a.display())).unwrap();
            test.apply(&test.store);
            let measured = Backdrops::load(&test.place).of(&Style::load(&test.place), &a.to_string_lossy());
            assert_eq!(Note::load(&id_of(&a, &test.store)).unwrap().backdrop, measured);
        }
    }

    /// Check 47: files as the C# version has written them.
    #[test]
    fn tiles_of_the_former_version_are_left_alone() {
        for (look, style) in [("Dark", "6 Dark False  "), ("Clear", "6 Clear False False 0.50 ")] {
            let test = Test::new();
            let registry = TestRegistry::new();
            let store = Store { registry: Some(*registry.root), ..test.own() };
            test.look(look);
            fs::write(store.folder.join("on"), "").unwrap();
            let links = [test.link("a.lnk"), test.link("b.lnk")];
            fs::write(test.file("c.ini"), "").unwrap();
            fs::create_dir(test.file("d")).unwrap();
            let kind = crate::shell::type_of(&test.file("c.ini"));
            let items = [Item::Shortcut(links[0].clone()), Item::Shortcut(links[1].clone()), Item::Folder(test.file("d")), Item::Type(kind.clone()), Item::Bin { full: false }, Item::Bin { full: true }];
            let backdrops = Backdrops::load(&test.place);
            for (i, item) in items.iter().enumerate() {
                let id = store.folder.join(format!("0123456789a{i}"));
                let (kind, url) = (if item.is_in_registry() { item.to_string() } else { String::new() }, if i == 1 { "url" } else { "" });
                let backdrop = backdrops.of(&Style::load(&test.place), &item.to_string()).map(|b| b.to_string()).unwrap_or_default();
                fs::write(id.with_extension("txt"), format!("C:\\Windows\\regedit.exe,0\n{style}\n{kind}\n{url}\n2\n{backdrop}")).unwrap();
                ["ico", "png", "bak"].iter().for_each(|e| fs::write(id.with_extension(e), "x").unwrap());
                item.set_icon(&store, &picture_of(&id)).unwrap();
            }
            let before = snapshot(&test._folder);
            assert!(!test.apply(&store));
            assert!(snapshot(&test._folder) == before, "{look}");
            assert_eq!(candidates(&store).len(), items.len());
        }
    }

    #[test]
    fn folders_types_and_the_recycle_bin() {
        let test = Test::new();
        let registry = TestRegistry::new();
        let root = *registry.root;
        let store = Store { registry: Some(root), ..test.store.clone() };
        let folder = test.file("Folder");
        fs::create_dir(&folder).unwrap();
        fs::write(test.file("a.ini"), "").unwrap();
        let kind = Item::Type(crate::shell::type_of(&test.file("a.ini")));
        let bin = |full| Item::Bin { full };
        bin(true).set_icon(&store, r"C:\full.ico,3").unwrap(); // the bin is full now, and has an icon by hand
        set_registry_string(root, r"Software\Microsoft\Windows\CurrentVersion\Explorer\CLSID\{645FF040-5081-101B-9F08-00AA002F954E}\DefaultIcon", "", r"C:\full.ico,3").unwrap();
        let now = || registry_string(root, r"Software\Microsoft\Windows\CurrentVersion\Explorer\CLSID\{645FF040-5081-101B-9F08-00AA002F954E}\DefaultIcon", "").unwrap();

        test.apply(&store);
        for item in [Item::Folder(folder.clone()), kind.clone(), bin(false), bin(true)] {
            let icon = item.icon(&store).unwrap();
            let note = Note::load(&store.tile_of(&icon).unwrap_or_else(|| panic!("{item}: {icon}"))).unwrap();
            assert_eq!(note.registry, if item.is_in_registry() { item.to_string() } else { String::new() });
        }
        assert_eq!(now(), Some(bin(true).icon(&store).unwrap()));
        test.look("Light");
        assert!(test.apply(&store));
        // Interrupted by the C# version, which wrote one line first.
        let id = store.tile_of(&kind.icon(&store).unwrap()).unwrap();
        fs::write(id.with_extension("txt"), "").unwrap();
        assert!(test.apply(&store) && Note::load(&id).unwrap().registry == kind.to_string());

        fs::remove_file(test.file("a.ini")).unwrap(); // the last of its type
        assert!(test.restore(&store));
        assert_eq!([kind.icon(&store).unwrap(), bin(false).icon(&store).unwrap(), bin(true).icon(&store).unwrap()], ["", "", r"C:\full.ico,3"]);
        assert_eq!(now().as_deref(), Some(r"C:\full.ico,3"));
        assert!(names(&folder).is_empty() && !fs::metadata(&folder).unwrap().permissions().readonly());
        assert!(names(&store.folder).is_empty());
    }

    /// Without the registry and the live desktop, as the place is none of the user's.
    #[test]
    fn on_and_off() {
        let test = Test::new();
        let a = test.link("a.lnk");
        assert!(image(&test.place, &test.gfx, &a, 64).is_none() && !shared_is_outdated(&test.place));
        refresh(&test.place, false).unwrap();
        assert!(names(&test.place.icons()).is_empty());
        let plain = source_for(&test.place, &test.gfx, &a).unwrap();

        // One of all users that has a tile already, and the same one brought over to the user's desktop.
        fs::create_dir(&test.place.shared).unwrap();
        assert!(turn_on(&test.place, || Err(ERROR_INVALID_DATA.into())).is_err() && !test.place.icons_are_on() && icon(&a) == REGEDIT); // the user said no
        turn_on(&test.place, || Ok(())).unwrap();
        assert!(test.place.icons_are_on() && test.own().tile_of(&icon(&a)).is_some());
        assert!(image(&test.place, &test.gfx, &a, 64).unwrap().width == 64 && image(&test.place, &test.gfx, &a, 1000).unwrap().width == 256);
        assert!(image(&test.place, &test.gfx, Path::new(r"C:\Windows\notepad.exe"), 64).unwrap().width == 64);
        let source = source_for(&test.place, &test.gfx, &a).unwrap();
        assert!(source.width == plain.width && source.pixels == plain.pixels);

        let shared = Store::shared(&test.place);
        assert!(!shared_tiles_are_outdated(&test.place));
        let b = test.place.public_desktop.join("b.lnk");
        fs::copy(test.link("b.lnk"), &b).unwrap();
        assert!(shared_tiles_are_outdated(&test.place));
        test.apply(&shared);
        assert!(!shared_tiles_are_outdated(&test.place) && shared.tile_of(&icon(&b)).is_some());
        fs::copy(&b, test.file("b.lnk")).unwrap();
        let before = icon(&b);
        test.apply(&test.own());
        // It gets a tile of the user's own, as only those are taken off his desktop again.
        assert!(test.own().tile_of(&icon(&test.file("b.lnk"))).is_some() && icon(&b) == before);

        // The mark goes first: as long as it cannot, nothing else is touched.
        let tile = icon(&a);
        let mark = fs::OpenOptions::new().read(true).share_mode(1).open(test.place.icons().join("on")).unwrap();
        assert!(turn_off(&test.place).is_err() && test.place.icons_are_on() && icon(&a) == tile);
        drop(mark);
        assert!(turn_off(&test.place).unwrap());
        assert!(!test.place.icons_are_on() && icon(&a) == REGEDIT && icon(&test.file("b.lnk")) == REGEDIT && icon(&b) == before);
        assert!(!turn_off(&test.place).unwrap() && names(&test.place.icons()).is_empty());
    }

    /// Its desktop.ini was in use when the items were listed, so nobody knew whether it has a tile.
    #[test]
    fn a_folder_with_settings_of_its_own_is_left_alone() {
        let test = Test::new();
        let ini = test.file("Folder").join("desktop.ini");
        fs::create_dir(test.file("Folder")).unwrap();
        fs::write(&ini, "[LocalizedFileNames]\r\na=b\r\n").unwrap();
        let held = fs::OpenOptions::new().read(true).share_mode(0).open(&ini).unwrap();
        let items = on_desktop(&test.store);
        assert_eq!(items, [Item::Folder(test.file("Folder"))]);
        assert!(!test.apply(&test.store));
        drop(held);
        let artist = Artist { place: &test.place, store: &test.store, wanted: Wanted::now(&test.place), quietly: false, drawn: Default::default() };
        assert!(matches!(artist.plan(&test.gfx, &items[0]).unwrap(), Plan::Nothing));
        assert!(!restore_all(&test.place, &test.store, &items, true) && names(&test.store.folder).is_empty());
        assert_eq!(fs::read(&ini).unwrap(), b"[LocalizedFileNames]\r\na=b\r\n");
    }

    /// The tiles are drawn while the user reads the administrator prompt, and the desktop may change until the answer.
    #[test]
    fn what_changes_before_the_user_agrees_is_drawn_anew() {
        let test = Test::new();
        let (a, b) = (test.link("a.lnk"), test.link("b.lnk"));
        let late = test.file("late.lnk");
        turn_on(&test.place, || {
            assert!(names(&test.place.icons()).is_empty() && icon(&a) == REGEDIT); // nothing has happened yet
            let link = Link::open(&a)?;
            link.set_icon(r"C:\Windows\notepad.exe", 0)?;
            link.save(&a)?;
            fs::remove_file(&b)?;
            fs::copy(&a, &late)?;
            Ok(())
        })
        .unwrap();
        let own = test.own();
        assert!([&a, &late].iter().all(|link| own.tile_of(&icon(link)).is_some()) && !b.exists());
        assert!(turn_off(&test.place).unwrap());
        assert!([&a, &late].iter().all(|link| icon(link).eq_ignore_ascii_case(r"C:\Windows\notepad.exe,0")), "{} {}", icon(&a), icon(&late));
        assert!(names(&test.place.icons()).is_empty());
    }

    /// Many at once, half of them copies that show the same tile, redrawn in place several times.
    #[test]
    fn many_items_on_several_threads() {
        let test = Test::new();
        for n in 0..20 {
            test.link(&format!("{n}.lnk"));
            fs::write(test.file(&format!("web {n}.url")), URL).unwrap();
        }
        test.apply(&test.own());
        for n in 0..20 {
            fs::copy(test.file(&format!("{n}.lnk")), test.file(&format!("{n} copy.lnk"))).unwrap();
        }
        for look in [Look::Dark, Look::Light, Look::Tinted] {
            Style { look, ..Style::load(&test.place) }.save(&test.place).unwrap();
            test.apply(&test.own());
            let wanted = Wanted::now(&test.place);
            for item in on_desktop(&test.own()) {
                let id = test.own().tile_of(&item.icon(&test.own()).unwrap()).unwrap();
                assert!(wanted.is_met_by(&Note::load(&id).unwrap(), &item, &test.store) && ico::load(&test.gfx, &id.with_extension("ico"), 256).unwrap().width == 256, "{item}");
            }
        }
        assert!(test.restore(&test.own()) && names(&test.place.icons()).is_empty());
        for n in 0..20 {
            assert!([format!("{n}.lnk"), format!("{n} copy.lnk")].iter().all(|name| icon(&test.file(name)) == REGEDIT));
            assert!(fs::read(test.file(&format!("web {n}.url"))).unwrap() == URL && !test.file(&format!("web {n}.lnk")).exists());
        }
    }

    #[test]
    fn jobs_on_threads_keep_their_order() {
        assert_eq!(on_threads(100, || (), |_, n| n * 2), (0..100).map(|n| n * 2).collect::<Vec<_>>());
        assert!(on_threads(0, || (), |_, n| n).is_empty());
        assert_eq!(grouped([(Some(1), 'a'), (None, 'b'), (Some(1), 'c'), (None, 'd')].into_iter()), [vec!['a', 'c'], vec!['b'], vec!['d']]);
    }

    #[test]
    fn shortcuts_inside_our_folders_count() {
        let test = Test::new();
        let folder = folder::create(&test.place, &test.gfx).unwrap();
        let inside = folder.join("a.lnk");
        fs::rename(test.link("a.lnk"), &inside).unwrap();
        fs::write(folder.join("b.url"), URL).unwrap();
        test.apply(&test.own());
        assert!(test.own().tile_of(&icon(&inside)).is_some() && folder.join("b.lnk").exists() && !folder.join("b.url").exists());
        assert!(test.restore(&test.own()) && icon(&inside) == REGEDIT && fs::read(folder.join("b.url")).unwrap() == URL);
    }

    #[test]
    fn arrow_and_shield_go_and_come_back() {
        let test = Test::new();
        let registry = TestRegistry::new();
        let root = *registry.root;
        fs::create_dir(&test.place.shared).unwrap();
        set_registry_string(root, SHELL_ICONS, "29", r"C:\arrow.ico,1").unwrap();
        assert!(!overlays_are_hidden_in(&test.place, root));
        for _ in 0..2 {
            hide_overlays(&test.place, root).unwrap(); // the second time must not take our own for the former one
            assert!(overlays_are_hidden_in(&test.place, root));
        }
        assert_eq!(names(&test.place.shared), ["arrow.txt", "shield.txt"]);
        for _ in 0..2 {
            show_overlays(&test.place, root).unwrap();
            assert_eq!(registry_string(root, SHELL_ICONS, "29").unwrap().as_deref(), Some(r"C:\arrow.ico,1"));
            assert_eq!(registry_string(root, SHELL_ICONS, "77").unwrap(), None);
        }
        assert!(names(&test.place.shared).is_empty());
    }

    #[test]
    fn a_user_gets_the_right_to_redraw() {
        let test = Test::new();
        let a = test.link("a.lnk");
        test.apply(&test.store);
        let id = id_of(&a, &test.store);
        assert!(allow_redrawing(&test.store, "nonsense").is_err());
        for _ in 0..2 {
            allow_redrawing(&test.store, "S-1-5-32-546").unwrap(); // guests
        }
        let rights = |file: &Path| unsafe {
            let (mut descriptor, mut text) = (PSECURITY_DESCRIPTOR::default(), PWSTR::null());
            GetNamedSecurityInfoW(&wide(file), SE_FILE_OBJECT, DACL_SECURITY_INFORMATION, None, None, None, None, &mut descriptor).ok().unwrap();
            let _descriptor = Owned::new(HLOCAL(descriptor.0));
            ConvertSecurityDescriptorToStringSecurityDescriptorW(descriptor, SDDL_REVISION_1, DACL_SECURITY_INFORMATION, &mut text, None).unwrap();
            let _text = Owned::new(HLOCAL(text.0 as _));
            text.to_string().unwrap()
        };
        for extension in ["ico", "png", "txt"] {
            let rights = rights(&id.with_extension(extension));
            assert!(rights.matches("(A;;0x1301bf;;;BG)").count() == 1 && rights.contains(";ID;"), "{rights}"); // the former ones stay
        }
        assert!(!rights(&id.with_extension("bak")).contains(";BG)") && !rights(&a).contains(";BG)"));
    }

    #[test]
    fn known_programs_first() {
        let paths = ["Steam Support Center.lnk", "steam.lnk", "My Steam.url", "Blender 4.lnk", "Firefox.lnk"].map(PathBuf::from);
        assert_eq!(well_known(&paths), ["steam.lnk", "Blender 4.lnk", "Firefox.lnk"].map(PathBuf::from));
        let test = Test::new();
        let samples = samples(&test.place, &test.gfx);
        assert!(samples.len() == 5 && samples.iter().all(|s| s.width >= 48));
    }
}
