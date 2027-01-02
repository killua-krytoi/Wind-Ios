# Wind-Ios (IosFolders): behaviour

The first Wind-Ios was a program in C# and WPF, which is not part of this repository. This text describes what it did, as far as the version in Rust has to keep it, and from section 24 on what has been decided since. Where two sections disagree the later one counts. Comments in the code name sections of it.

Marks used in the text:

- **WHY** a hard-won fact, usually about Explorer. Do not "simplify" it away.
- **[WPF]** comes from WPF or net48, was written nowhere in the source, and must be reproduced on purpose.
- **[DROP]** existed only because of WPF or net48; do not port. Collected in section 19.
- **[DEFECT]** known fault of the C# version; do not port the fault. Collected in section 18.
- **[UNVERIFIED]** general knowledge or a proposal, not tested here.

Ranges: `a..b` in pseudo code and for pixels excludes b, as in Rust (`0..limit`, `max(0, ...) .. min(width, ...)`, Erase's `1..width-1`). Ranges of values include both ends (`0..8`, `0..255`, `0..360`, the squircle's `i = 0..179`).

Contents: 1 Overview and fixed decisions · 2 .NET semantics to reproduce · 3 Files, encodings, units · 4 Registry · 5 Commands, single instance, pipe · 6 Resident process: start, timers, threads, errors · 7 Install and uninstall · 8 Talking to Explorer · 9 Style and `OfTiles` · 10 Drawing tiles and folder icons · 11 iOS icons: applying and restoring · 12 Better icons and picture comparison · 13 Backdrop and glass · 14 Large icons and arrangement · 15 Panel and widget · 16 Opening animation · 17 Settings window · 18 Known defects · 19 What goes · 20 Acceptance criteria · 21 Reference numbers · 22 All texts

---

## 1. Overview and fixed decisions

A resident program for Windows 11 that makes the desktop look and behave like iOS:

1. **iOS folders**: ordinary desktop folders whose `desktop.ini` names our class and a generated icon with up to 3x3 mini icons. They open as a glass panel growing out of the icon.
2. **Widgets**: such a folder shown permanently open on the desktop, under all windows.
3. **iOS icons**: shortcuts, plain folders, file types and the recycle bin get rounded tiles (looks: Light, Dark, Clear = Liquid Glass, Tinted). Former icons are kept and can be restored.
4. **Opening animation**: the icon grows into a card which turns into the window of the program.
5. **Large icons** without labels, with a layout remembered for each screen size and a grid of our own.
6. **Settings window** with a preview.

Fixed: drop-in replacement. Same exe name `IosFolders.exe`, install folder `%LOCALAPPDATA%\Programs\IosFolders`, shared folder `%ProgramData%\IosFolders`, file formats, registry verbs, commands, mutex name, pipe name. The texts are in English since 2.0. Visible name: `Wind-Ios`. Internal id everywhere: `IosFolders`; directory class: `IosFolder` (no s).

Target: one small exe, under 20 MB private memory idle, 0 CPU idle, immediate start (the only figure for the C# version: 131 MB private, a diagnostic build with the settings window open, 10 s after an Explorer restart; true idle was not measured). Software drawing with Direct2D on WIC bitmaps plus DirectWrite, shown with `UpdateLayeredWindow`, no Direct3D device.

The first process stays resident; every later start hands over its command and exits. **Opening a folder from Explorer starts the exe each time**, so the client path (parse arguments, cursor, mutex, pipe) must not initialise COM, Direct2D or anything else slow.

Manifest requirements:

- `requestedExecutionLevel asInvoker`. The C# exe had exactly this.
- DPI: **system aware** (that is what WPF on net48 did **[WPF]**; its embedded manifest said nothing). All screen pixels below are therefore system-DPI pixels, `scale` = system DPI / 96. Several monitors and scales over 100 % were hardly tested. Per-monitor awareness would be a new feature with new coordinate rules; do not switch it on casually.
- Do **not** set `activeCodePage` to UTF-8. The INI functions and the `.url` rewriting depend on the real ANSI code page.
- Common Controls 6, for tooltips and message boxes that look like today's.
- Icon resource: `app.ico`, used for the exe, the settings window, the Start menu link, the menu entries and the uninstall entry.

---

## 2. .NET semantics to reproduce

| Topic | Rule |
|---|---|
| `Math.Round(x)` | half to even: `f64::round_ties_even`. Used for grid cells, insets, gaps, backdrop steps, HSL bytes. |
| Casts `(int)`, `(byte)` | truncate toward zero. Values are in range by construction. |
| Number text `"0"`, `"0.00"` | invariant decimal point. The values are rounded before (Hue to 0, Strength and Density to 2 places), so ties do not matter. |
| Booleans in text | `True` / `False` in `OfTiles`; `1` / `0` in INI files. |
| Enumeration order | `OrderBy` is stable. Dictionaries here are read in **insertion order**. A Rust `HashMap` iterated in `Outcome` or `Differences` would scramble cell assignment. Use a `Vec` plus an index map. |
| Names sorting | items of a folder are sorted by file name with the **current culture, ignoring case** (linguistic): `CompareStringEx(LOCALE_NAME_USER_DEFAULT, NORM_IGNORECASE, ...)`, by its sort keys (`LCMapStringEx`), as it contradicts itself with some Japanese names and Rust's `sort` ends the program then. Not ordinal and not `StrCmpLogicalW`: `item10` comes before `item2`. Checked order: `_x`, `a b`, `ab`, `a-b`, `apple`, `ete`, `été`, `Etude`, `item10`, `item2`, `Zoo`. |
| Case of paths | ignore case: widget table, wallpaper notes, chosen desktop items, `icon.StartsWith(store)`, all extension tests. Ordinal: the path index of `Arrangement`, the type table of `TypesOn`. Making the latter two ignore case is harmless. |
| `ReadAllLines` | accepts `\r\n`, `\n`, `\r`; removes a BOM; a missing line counts as empty or absent, see each format. |
| `IsFileFailure` | IO error, access denied, any COM error, bad argument. Per item: skip it, it keeps its icon. |
| `IsShellFailure` | any COM error, missing interface, bad argument, null pointer: "Explorer is restarting, or another shell runs". Callers treat it as "not there yet"; Explorer will announce itself. |
| Unhandled error on the UI thread | shown once in a message box with the error text, title `Wind-Ios`, error icon; the process goes on. While that box is open further errors are dropped (**WHY** whatever fails again while the message is open has nothing new to say). |
| Errors of fire-and-forget work | those of the menu command `icons` and of `FinishTurningOff` disappear silently. Those from the settings window, the watcher and the wallpaper timer reach the message box. In the rewrite the slow part runs in a child process: if that is ended because Explorer hangs, the watcher and the wallpaper timer say nothing (they try again), only switching and applying do. |
| Elevated child | exits 0 on success and must exit **non-zero** on any failure; the parent looks only at that. |

In Rust: no panics across window procedures or COM callbacks. Handle all of the above through `Result`.

---

## 3. Files, encodings, units

`<Install>` = `%LOCALAPPDATA%\Programs\IosFolders`, `<Shared>` = `%ProgramData%\IosFolders\icons`.

| File | Encoding, line ends | Content |
|---|---|---|
| `<Install>\IosFolders.exe` | | the program |
| `<Install>\settings.ini` | whatever `*PrivateProfileStringW` makes of it | section 3.1 |
| `<Install>\icons\on` | empty file | iOS icons are on while it exists |
| `<Install>\icons\<id>.ico .png .txt .bak` | notes: UTF-8 without BOM, `\n`, no final newline | the user's tiles, section 3.3 |
| `<Install>\backdrops.txt` | UTF-8 without BOM, `\r\n` | section 3.5 |
| `<Install>\desktop-layout.txt` | ASCII, `\r\n` | former layout; large icons are on while it exists; section 3.4 |
| `<Install>\desktop-layout-large-<W>x<H>.txt` | same | the large layout for that size of the virtual screen in pixels |
| `<Install>\desktop-layout-large.txt` | same | from old versions which knew one size; renamed to the current size at `Restore` if that has none |
| `<Shared>\<id>.*` | as above | tiles of the public desktop |
| `<Shared>\empty.ico` | | the invisible overlay |
| `<Shared>\arrow.txt`, `<Shared>\shield.txt` | UTF-8 | former registry values 29 and 77; an empty file means "there was none" |
| `<folder>\desktop.ini` | created as UTF-16 LE with BOM, `\r\n`, attributes Hidden+System | section 3.2 |
| `<folder>\.icon-<12 hex>.ico` | Hidden+System | the folder's icon |
| `%APPDATA%\...\Start Menu\Programs\Wind-Ios.lnk` | | target: installed exe, arguments `app` |

`<id>` = 12 lower-case hex digits (the first 12 of a random GUID without dashes).

A store may hold leftovers without a counterpart (an `.ico` without `.txt`, files of older versions such as `no-arrow.ico`). Tolerate and ignore them.

### 3.1 settings.ini

Read and write it only with `GetPrivateProfileStringW` / `WritePrivateProfileStringW`. Installed files may be UTF-16 with BOM or ANSI: the API reads both, writes in the encoding the file has, and creates a new file as ANSI. A null value removes the key; a missing key reads as empty.

```ini
[Style]
Look=Clear
Bright=0
Colored=0
Hue=210
Strength=0.70
Density=0.50
[Desktop]
OpenAnimation=0
[Windows]
Notepad=1262 484 1135 949
[Player]
On=1
X=1879
Y=272
Columns=3
```

- `Look`: `Light`, `Dark`, `Clear`, `Tinted`; anything unknown means `Dark`. (.NET also accepted the numbers 0..3 in that order.)
- `Bright`, `Colored`: on only if exactly `1`. `Hue` 0..360, `Strength` 0..1, `Density` 0..1, clamped; default when unreadable 210, 0.7, 0.5.
- `OpenAnimation`: `0` = off; the key is removed when on.
- `[Windows]`: key = file name without extension of what was opened, `=` replaced by `-`; value = `X Y W H` of the program's window in **screen pixels** (visible frame).

- `[Player]`: section 30. `On`: only if exactly `1`, removed when off. `X`, `Y`: as `Position` of a folder. `Columns`: 3 to 5, otherwise 4. `Colors`: `0` = off; the key is removed when on.

The file is also read by the elevated child.

### 3.2 desktop.ini of an iOS folder

```ini
[.ShellClassInfo]
DirectoryClass=IosFolder
IconResource=.icon-0123456789ab.ico,0
LocalizedResourceName=<U+00A0>
[IosFolder]
Widget=1
ShowName=0
Position=-120.5,40
```

- A folder is ours if `desktop.ini` exists and its decoded text contains `DirectoryClass=IosFolder\r\n` (with that line end).
- `Widget=1`, otherwise the key is absent.
- `ShowName`: `1` or `0` once chosen; absent = goes with the other labels: shown unless large icons are on.
- `LocalizedResourceName` = one no-break space U+00A0 while the name was switched off. Explorer shows it instead of the name; the folder itself is not renamed. Absent otherwise.
- `Position` = top left corner of the widget **window** (not of the glass, which starts 24 further in), in units of 1/96 inch (pixels / `scale`), invariant decimals, comma. Unreadable = never moved.
- Settings live here **WHY** so that they survive renaming and moving the folder.

Plain folders that get a tile receive a `desktop.ini` with only `IconResource=<Install>\icons\<id>.ico,0`.

Read and written with the INI functions. File present and Unicode, therefore U+00A0 survives.

### 3.3 Tile notes `<id>.txt`

```text
C:\Windows\regedit.exe,0
6 Clear False False 0.50 
type:txtfilelegacy
url
2
8 8 6 7
```

| Line | Meaning |
|---|---|
| 1 | former icon as `file,index`; empty if the item had none of its own |
| 2 | `OfTiles` of the style it was drawn in (section 9), **including trailing blanks** |
| 3 | `type:<ProgID>`, `bin:empty` or `bin:full` for tiles that live in the registry, otherwise empty |
| 4 | `url` if the shortcut was a `.url` before, otherwise empty |
| 5 | version of the source search, now `2` |
| 6 | backdrop: four numbers 0..8 (top left, top right, bottom left, bottom right), or empty |

The example shows every field filled; real notes never have both line 3 and line 4. A file with **only line 1** is a tile whose work was interrupted: it counts as not done. Older versions wrote fewer lines and a line 2 starting with `5 `: these count as outdated and are redrawn; a line 5 other than `2` means "search the source again".

`<id>.bak` untouched copy of the shortcut (absent for folders and registry items), `<id>.png` what the tile was drawn from (absent in tiles of the first version), `<id>.ico` the picture with 9 sizes.

### 3.4 Layout files

```text
48 75 100 1
14 102 FAAfeEDwX2SBUBsQnwgAqgAvlU4AAA==
```

First line: icon size (16 to 256), horizontal step, vertical step (both 16 to 2000; anything else counts as damaged), and 1 if Explorer aligned icons to its grid (missing = 1, Windows has it on by default). Then one item a line: x, y and the base64 of the item's shell id **relative to the desktop**, a complete ITEMIDLIST with its terminating zero; Explorer matches it by file name. Coordinates are those of `IFolderView::GetItemPosition`, client coordinates of the desktop view; they may be negative. (The id above is that of the recycle bin.) Shell ids contain file names: never print these files in logs.

### 3.5 backdrops.txt

```text
C:\Users\Public\Desktop\Example.lnk|1 1 0 2
::{645FF040-5081-101B-9F08-00AA002F954E}|0 0 1 0
```

Path of a desktop item and its four corners, 0 = black .. 8 = white. Lines that do not split into exactly two parts at `|` are ignored.

### 3.6 Pipe message

UTF-8 without BOM, four fields joined by `\n`: command, argument or empty, cursor x, cursor y (screen pixels, decimal).

### 3.7 ICO files

Sizes in this order: `16, 24, 32, 48, 64, 72, 96, 128, 256`, all as PNG with 32 bits (also the small ones). Header `0,1,count` as 16-bit; each entry: width byte, height byte (256 is stored as 0), 16-bit 0, 16-bit 1, 16-bit 32, 32-bit length, 32-bit offset; pictures follow in order.

`empty.ico` has the same sizes as 32-bit DIBs: `BITMAPINFOHEADER` (40, size, size*2, 1 plane, 32 bits, 0, `size*size*4 + maskRow*size`, 0,0,0,0) with `maskRow = (size+31)/32*4`, all pixels `0x01000000`, all mask bytes `0xFF` (1 is transparent). File length 432254 bytes. **WHY** small icons go by the mask, which says "transparent" everywhere; large ones go by the alpha, and all zeros would count as "no alpha" and wipe out what is below, so alpha is 1 of 255.

---

## 4. Registry

### 4.1 Written at install (all in HKCU, all REG_SZ)

`EXE` = full path of the installed exe. "(default)" = unnamed value.

| Key | Value |
|---|---|
| `Software\Classes\IosFolder` | `CanUseForDirectory` = "" |
| `Software\Classes\IosFolder\shell` | (default) = `panel` |
| `Software\Classes\IosFolder\shell\panel` | (default) = `Open iOS folder` |
| `Software\Classes\IosFolder\shell\panel\command` | (default) = `"EXE" open "%1"` |
| `Software\Classes\IosFolder\shell\settings` | (default) = `iOS folder settings` |
| `Software\Classes\IosFolder\shell\settings\command` | (default) = `"EXE" settings "%1"` |
| `Software\Classes\DesktopBackground\Shell\IosFolders` | `MUIVerb` = `New iOS folder`, `Icon` = EXE |
| `...\Shell\IosFolders\command` | (default) = `"EXE" new` |
| `...\Shell\IosFoldersTiles` | `MUIVerb` = `iOS icons`, with `✓ ` in front while on |
| `...\Shell\IosFoldersTiles\command` | (default) = `"EXE" icons` |
| `...\Shell\IosFoldersLarge` | `MUIVerb` = `Large icons without names`, with `✓ ` in front while on |
| `...\Shell\IosFoldersLarge\command` | (default) = `"EXE" large` |
| `...\Shell\IosFoldersApp` | `MUIVerb` = `Wind-Ios settings`, `Icon` = EXE |
| `...\Shell\IosFoldersApp\command` | (default) = `"EXE" app` |
| `Software\Microsoft\Windows\CurrentVersion\Run` | `IosFolders` = `"EXE" watch` (autostart, optional) |
| `Software\Microsoft\Windows\CurrentVersion\Uninstall\IosFolders` | `DisplayName` = `Wind-Ios`, `DisplayIcon` = EXE, `UninstallString` = `"EXE" uninstall` |

The check mark is part of the text **WHY** menu entries of this kind cannot show one by themselves. `LabelMenu` rewrites both texts after every switch.

`DirectoryClass=IosFolder` in `desktop.ini` together with `CanUseForDirectory` is what makes a double click run our `panel` verb.

### 4.2 Written by "iOS icons"

- `HKCU\Software\Classes\<ProgID>\DefaultIcon` (default) = `<id>.ico,0`. On restore: the former value, or the key `DefaultIcon` is deleted if there was none.
- `HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\CLSID\{645FF040-5081-101B-9F08-00AA002F954E}\DefaultIcon`: values `empty` and `full`, plus (default), which is the state the bin is in now; Explorer switches it when that changes. So: if (default) equals the value about to be changed, change (default) as well. Empty icon = delete the value.
- `HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Explorer\Shell Icons` (elevated): `29` = shortcut arrow, `77` = administrator shield, both = `<Shared>\empty.ico`. The permission question itself stays.

### 4.3 Only read

- `HKCR\<ProgID>\DefaultIcon`, `HKCR\CLSID\{645FF040-5081-101B-9F08-00AA002F954E}\DefaultIcon` (`empty`, `full`).
- `HKCU\Software\Valve\Steam` `SteamPath`.
- `HKCU\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize` `AppsUseLightTheme` (missing = 1), once per settings window.

---

## 5. Commands, single instance, pipe

| Command | Effect |
|---|---|
| (none) | asks `Install Wind-Ios?...` (OK/Cancel, title `Wind-Ios`), OK installs and opens the settings |
| `install` | installs without asking |
| `uninstall` | asks, then uninstalls |
| `shared-icons-on`, `shared-icons-off` | the elevated part, run by the program itself with verb `runas`; neither mutex nor pipe |
| `new` | creates an iOS folder on the desktop and starts renaming it |
| `open <folder>` | opens the panel |
| `settings <folder>` | opens the panel and its menu |
| `large` | switches large icons |
| `icons` | switches iOS icons |
| `app` | opens the settings window |
| `watch` | only makes sure the resident runs |
| `quit` | internal: ends the resident |

Anything else is ignored. `open` and `settings` need all four fields and an existing directory.

The first five commands run in their own process. All others: read the cursor position, build the message (3.6), create the mutex `IosFolders` (no prefix, so per session; not owned, its existence is the test; kept until exit). Created first: become the resident and handle the message there. Otherwise: send it.

The cursor is sent along **WHY** it is used when the folder is opened from an Explorer window; on the desktop the panel grows out of the icon.

Sending: connect to `\\.\pipe\IosFolders` for up to 3000 ms, call `AllowSetForegroundWindow(-1)` (**WHY** so the resident can take the focus and a click outside closes the panel), write, close. A timeout or IO error is silent.

Serving: one background thread, one instance at a time, inbound: create, wait, read to the end, split at `\n`, hand to the UI thread, repeat. An IO error means the client went away: wait for the next one. **[UNVERIFIED]** reject remote clients with `PIPE_REJECT_REMOTE_CLIENTS`; the C# version did not.

`StopResident`: for up to 20 s (C#: 5; the program may be restarting Explorer, see 6.8) while the mutex can be opened: close it, send `quit` until that has worked once (one that has only just begun does not listen yet), sleep 100 ms. This works between the C# and the Rust version in both directions as long as names and format stay.

---

## 6. Resident process

### 6.1 Order at start

1. Set up error reporting (section 2) and the UI thread: STA, `OleInitialize`.
2. Start the pipe thread.
3. Start the one minute timer.
4. `Panel.FollowDesktop`: refresh timer (1.5 s, not running) and the hidden listener window.
5. `LargeIcons.Restore` (section 14).
6. If iOS icons are on: `HideDesktopHighlight` (section 8.6).
7. `Launch.FollowDesktop`: the accessibility events.
8. `WatchDesktop`: all desktop folders are pending, the 400 ms timer runs. **Widgets first appear when it fires**, after `IosIcons.Refresh`.
9. Handle the message this process was started with.
10. `FinishTurningOff`.

### 6.2 Timers and waits

| What | Time |
|---|---|
| minute timer | 1 min: `LargeIcons.Remember`; or, if the last `LargeIcons.Restore` failed (after a change of the screen, replaced files or a new Explorer), that once more and nothing remembered until it works; every 5th tick also `AdaptSoon` (**WHY** a slide show or a moving wallpaper announces nothing) |
| desktop watcher debounce | 400 ms after the last change |
| `AdaptSoon` | 6 s after the last call |
| widget refresh | 1.5 s after the last event (**WHY** long enough for the wallpaper to finish fading and for Explorer to redraw its icons) |
| waiting for a new Explorer's desktop | up to 40 more rounds of 1.5 s |
| new folder: start renaming | 40 tries every 50 ms |
| replaced shortcuts: put in place | 60 rounds every 100 ms |
| pipe connect | 3000 ms |
| install: copy the exe | 15 tries every 200 ms |
| stop the resident | 200 x 100 ms |
| Explorer exit | 5000 ms, then kill and up to 5000 ms more |
| Explorer back | 50 x 100 ms |

For 0 CPU idle: no timer except the minute timer may run while nothing happens.

### 6.3 Desktop watcher

Keeps the mini icons current when items are dropped on a folder, taken out or deleted, and gives new shortcuts their tiles.

`ReadDirectoryChangesW` on the user's desktop, recursive, buffer 65536 bytes, file and directory **names** only (created, deleted, renamed; for a rename the new name). A relative name with more than two parts is ignored. The desktop entry (first part) becomes pending and the 400 ms timer restarts. If the buffer overflows, or more than 1000 names are pending, all desktop folders become pending.

Timer: if `switching`, or a refresh is still at work, or there were too many (30 at once, then 5 a minute), leave the timer running and look again later (**WHY** each is a process, and the desktop may change faster than they end); otherwise stop it, take the pending names, run `IosIcons.Refresh` in the background, then, if that has replaced files (11.4), `LargeIcons.Restore`, then `UpdateFolders(pending)`. Every other `Refresh` in the running program (6.4, 6.5) is followed by the same `Restore`.

`UpdateFolders(folders)`: for each that is ours: `FolderIcon.Update`; `KeepNameHidden`; (warm up the panel if it is no widget, **[DROP]** unless measuring shows the first opening is slow). IO and access errors skip the folder: deleted or busy, the next change retries. Then `Panel.SyncWidgets`, same errors ignored.

### 6.4 AdaptSoon: glass follows the wallpaper

Only if iOS icons are on and the look is Clear. (Re)starts the 6 s timer. When it fires: with a mouse button down or a refresh at work, look again in 6 s. Otherwise stop; if `switching` or not `LargeIcons.Settled`, do nothing; else `IosIcons.Refresh` in the background and `UpdateFolders` for all desktop folders. Called by: every 5th minute, the end of a mouse capture of the desktop list (icons may have been moved), `TaskbarCreated`, `WM_SETTINGCHANGE`, `WM_DISPLAYCHANGE`.

### 6.5 Switching iOS icons (`icons`)

A flag `switching` guards all of this: a second click while the first still works is ignored (returns false).

1. `on` = not currently on.
2. `LargeIcons.Remember`. **WHY** now and not later: Explorer chooses places of its own for the files that are about to be replaced, and those were once remembered as the user's (19 icons).
3. Close all widgets and make none until the end (24.3).
4. Run `shared-icons-on` or `shared-icons-off` elevated and wait on a worker thread. Five minutes after the prompt it is given up, which is an error. Not granted (error 1223) or a non-zero exit code: stop, nothing was changed, the widgets come back, return false.
5. In the background: `IosIcons.TurnOn` or `TurnOff`. Nothing is remembered meanwhile.
6. `LabelMenu`.
7. `RestartDesktop`. The widgets come back with the new desktop (8.9).
8. `UpdateFolders` for all desktop folders. Return true.

If a step fails the widgets come back all the same, and the error is shown.

`RestartDesktop`: `Panel.KeepLayout` (reads the present layout, so that small icons go back to their places afterwards; large ones have their file); `RestartExplorer(clear icon cache)` on a worker thread. It does **not** call `Remember`. **WHY** Explorer loads the pictures it lays over icons only when it starts. And its icon cache remembers for each place in it that a small picture was there, which would leave some tiles small and framed.

`FinishTurningOff` (at start, if off and not switching): `TurnOff` in the background; if anything had to be put back: `RestartDesktop`, `UpdateFolders`. **WHY** the computer may have been switched off, or something have failed, while the icons were being put back.

`ApplyStyle(style)` (settings window), false if the icons shared by all users kept the former style:

1. If `switching` return false.
2. `tiles` = icons on and `OfTiles` differs. Save the style.
3. If `tiles`: `Refresh` in the background (measures the wallpaper first if the new look is glass).
4. If `SharedIsOutdated`: `LargeIcons.Remember` and close the widgets as above; remember whether the overlays were not hidden yet; run `shared-icons-on` elevated; notify `SHCNE_ASSOCCHANGED` (the redrawn shared ones, too); if the overlays were not hidden and the right was given, `RestartDesktop`; otherwise the widgets come back at once.
5. `UpdateFolders` for all.

Large icons are switched under the same flag. The C# version did not do that; here switching waits in between, and a second click would turn them off while they are still being turned on.

### 6.6 New folder (`new`)

`Folder`, then `Folder 2`, `Folder 3`... on the desktop, the first that exists neither as folder nor as file. Create, `FolderIcon.Update`, then try to start renaming (40 x 50 ms). **WHY** Explorer notices the new folder a moment later. If it never does, the folder just keeps its default name.

### 6.7 Threads

One UI thread (STA) with all windows, hooks and timers. One pipe thread. Background work (drawing dozens of icons takes seconds) on a fresh **STA** thread with COM initialised, because the shell wants it. One polling thread during a drag (section 14.4). One lock covers `Refresh`, `TurnOff`, `Apply` and `Restore`, taken from the question "is it on?" to the end, **WHY** or a refresh would undo what `TurnOff` does meanwhile; the settings window works in the background while the desktop is being watched. The lock is re-entered (`Refresh` calls `Apply`): `std::sync::Mutex` is not reentrant, so split inner functions. Style and backdrop tables are read by background threads while the UI thread may replace them: replace whole immutable values.

**Hard rule: the UI thread must never block for long.** Widgets are owned by Explorer's desktop window, which ties our input queue to Explorer's desktop thread, and Explorer sends messages to owned windows. When our UI thread hung, Explorer's desktop froze too (seen in the wait chain). Restarting Explorer, waiting for a child, drawing many icons and searching game folders belong on worker threads. The C# version did ask Explorer on the UI thread (`PrintWindow` of `Progman`, reading the layout in `Remember`, `Check` and `KeepLayout`, the samples of the settings window); keep such calls short, or move them off it.

### 6.8 End

On `quit` and when Windows ends the session: `LargeIcons.Remember`, then leave. (WPF did this on `WM_QUERYENDSESSION` by itself **[WPF]**; the rewrite needs it in the listener window: remember on `WM_QUERYENDSESSION`, while Explorer still answers, leave on `WM_ENDSESSION`.) Release drop targets, unhook events, close widgets.

While Explorer is being restarted by us `quit` waits until it is back, **WHY** nobody else would start it again. Remembering may take two seconds at most, then the program leaves without: Windows waits about five seconds, and `StopResident` twenty for both. If the program has not ended ten seconds after `quit`, restarting Explorer not counted, it ends itself from another thread: the one with the windows may hang together with Explorer. A child process at work ends with the resident, or it would keep the exe open which the installer is about to replace.

---

## 7. Install and uninstall

### 7.1 Install

1. `StopResident`.
2. Create `<Install>`. `update` = the exe is already there.
3. Unless running from the installed path itself (compare ignoring case), copy this exe beside it (`IosFolders.new`) and rename that over it, **WHY** a full disk must not leave half a program. On an IO error (it is still in use) up to 15 tries, 200 ms apart. Then the message `The program could not be replaced: <reason>` (title `Wind-Ios`, error icon); if it was an update, start the installed exe with `watch` (**WHY** the former version goes on working); stop. Only the contents are copied: the mark of a download would stay on the installed program, and Windows would ask whenever a folder is opened.
4. Write the registry of 4.1. Autostart only on a first install (**WHY** an update keeps what the user has chosen).
5. Create the Start menu link `Wind-Ios.lnk` with argument `app`.
6. `SHChangeNotify(SHCNE_ASSOCCHANGED)`.
7. Start the installed exe with `watch`.

No administrator rights. An update leaves settings, tiles and layouts alone. The new program's first folder update redraws every folder icon once (new build constant, section 10.6). Tiles are not redrawn as long as `OfTiles` stays as it is.

### 7.2 Uninstall

1. Ask `Uninstall Wind-Ios? Your folders and everything in them stay where they are.` (OK/Cancel).
2. `StopResident`. If the program is still there, stop with an error: it would go on with folders and icons.
3. `LargeIcons.TurnOff`.
4. If iOS icons are on: `shared-icons-off` elevated; if refused, tell `Without administrator rights the shared shortcuts and the arrows stay changed. ...` (section 22); then `IosIcons.TurnOff` in any case. Not being able to ask counts as refused.
5. For each of our folders on the desktop: `SetWidget(false)` and `SetShowsName(true)`. **WHY** without the program nothing would show a hidden folder or explain a nameless one. On failure the message `The folder “...” could not be given back its normal look` and go on.
6. Delete the trees `IosFolder`, `DesktopBackground\Shell\IosFolders`, `...Large`, `...Tiles`, `...App`, the uninstall key, the Start menu link, the autostart value. Missing ones are fine.
7. `SHCNE_ASSOCCHANGED`.
8. Start hidden `cmd.exe /c timeout /t 2 /nobreak >nul & rmdir /s /q "<Install>"`. **WHY** a running exe cannot delete itself, so cmd does it a moment after we exit. If something still shows one of our tiles (in use, read-only), only the files are deleted and `icons` stays: it holds the picture and the only copy of how the item was, and the next installation puts it back.

Folders and everything in them stay; Explorer opens them as ordinary folders again. `<Shared>` stays on disk. Explorer is not restarted here, so arrows come back at its next start.

"Uninstall…" in the settings window starts the installed exe with `uninstall`.

---

## 8. Talking to Explorer

All calls can fail at any moment because Explorer is restarting: treat every failure as "not there now".

### 8.1 The live desktop view

`CoCreate(ShellWindows {9BA05972-F6A8-11CF-A442-00A0C90A8F39})` as `IShellWindows` -> `FindWindowSW(location = VT_I4 0, root = VT_EMPTY, SWC_DESKTOP = 8, &hwnd, SWFO_NEEDDISPATCH = 1)` -> `IServiceProvider::QueryService(SID_STopLevelBrowser {4C96BE40-915C-11CF-99D3-00AA004AE837}, IShellBrowser)` -> `QueryActiveShellView` -> `IShellView`, and from it `IFolderView2`. Fetched anew for every operation; never keep it over an Explorer restart.

`IShellView::GetWindow` = `SHELLDLL_DefView`; its child `SysListView32` is the icon list. `Progman` (`FindWindow("Progman")`) is the desktop window: owner of widgets and what `PrintWindow` is asked for.

"The desktop is in front" = class of `GetForegroundWindow` is `Progman` or `WorkerW`.
"The desktop lies open at a point" = root ancestor (`GA_ROOT` = 2) of `WindowFromPoint` is `Progman`.
"A window is the desktop's icon list" = class `SysListView32` and root ancestor `Progman`.
"The desktop is ready" = the view of this section can be obtained.

### 8.2 Reading

Layout: `GetViewModeAndIconSize`, `GetSpacing`, `ItemCount(SVGIO_ALLVIEW = 2)`, for each `Item(i)` + `GetItemPosition`; keep the child id bytes (`ILGetSize`). Free every id.

Path of an id: `SHGetPathFromIDList`; if that fails, `SHGetNameFromIDList(SIGDN_DESKTOPABSOLUTEPARSING = 0x80028000)`, **WHY** things like the recycle bin have an id in place of a path (`::{645FF040-5081-101B-9F08-00AA002F954E}`). Empty if neither works. The id of a desktop item is complete in itself, because the desktop is the root of the shell.

Icon rectangle of a desktop item in screen pixels: `ILCreateFromPath`, `GetItemPosition(ILFindLastID)`, `ClientToScreen` of the view window, then **y + 5**, size = icon size. **WHY** the position is that of the cell; Windows 11 draws the picture 5 px lower (measured at 100 % scale). Failure = not on the desktop; the caller falls back to the cursor.

`DesktopOrigin`: what to add to layout places to find the pictures in a capture of the desktop: client origin of the view on the screen minus the corner of `Progman`'s window rectangle, y + 5.

Chosen items: `LVM_GETNEXTITEM` (0x100C) with `LVNI_SELECTED` (2) from -1 on, `Item(i)`, path of each. Not `IFolderView2::GetSelectedItem`: tried on a view of our own, it gives the first chosen item whatever index it is to begin with. Item by number, or the focused one for -1 (`GetFocusedItem`): number, path, icon rectangle; nothing if it has no file path.

Whether Explorer aligns icons to its grid: `FWF_SNAPTOGRID` = 4 of the current folder flags. Whether names are hidden: `LVM_GETEXTENDEDLISTVIEWSTYLE` (0x1037) of the list `& 0x20000` (`LVS_EX_HIDELABELS`), **not** the folder flag `FWF_HIDEFILENAMES`, which happens to have the same number and is never set by us (8.3).

### 8.3 Size, labels, grid

`SetDesktopIcons(size, labels, stepX, stepY, snap = false)`, in this order:

1. `GetViewModeAndIconSize` for the mode.
2. `SetCurrentFolderFlags(mask 0x20000 | 4, snap ? 4 : 0)`: `FWF_HIDEFILENAMES` (0x20000) is always cleared, it may still be saved from an older version. **WHY** never set it: whenever Explorer builds the menu of the empty desktop it switches this flag off, and the spacing goes back to its default with it; names then appeared under all icons. It leaves the style of the list alone.
3. `SetViewModeAndIconSize(mode, size)`. This also resets the grid to what Explorer finds right for the size, therefore the rest comes after it.
4. `LVM_SETEXTENDEDLISTVIEWSTYLE` (0x1036) to the list, wParam = mask 0x20000 (`LVS_EX_HIDELABELS`), lParam = `labels ? 0 : 0x20000`.
5. `LVM_SETICONSPACING` (0x1035) to the list, lParam = `stepY << 16 | stepX`, last.

Explorer does not save the style of the list: after it starts anew names are visible until this has run again.

**WHY** the grid is off with large icons: on a grid that is not its own Explorer throws the lower rows about.

### 8.4 Moving items

`IFolderView::SelectAndPositionItems` with `SVSI_POSITIONITEM` (0x80).

- Whole layouts: one item at a time, **WHY** an item deleted since then fails alone.
- A drop: all dragged items in one call, flags `SVSI_SELECT | SVSI_POSITIONITEM` (1 | 0x80), **WHY** without "select" they would no longer be chosen. Fast enough for every frame.

`PlaceOnDesktop(path, rectangle)`: false while Explorer does not show the item yet; true if it is at that place, otherwise move it (y - 5, see above) and check again.

### 8.5 Renaming a new item

Only if the item has an icon rectangle, **WHY** `SelectItem` reports success even for an item that is not there. `IShellView::SelectItem` with `SVSI_EDIT` 3 | `SVSI_DESELECTOTHERS` 4 | `SVSI_ENSUREVISIBLE` 8 | `SVSI_FOCUSED` 0x10, like Explorer's own "New folder".

### 8.6 Blue highlight

Only while iOS icons are on.

- `SetWindowTheme(list, "WindIos", "WindIos")`. **WHY** the blue box around the icon under the cursor is part of the Windows theme, so the list gets one that does not exist. There is no way back until Explorer starts again.
- Tint: unless a name is being typed (`LVM_GETEDITCONTROL` 0x1018 returns a window), **post** `WM_KILLFOCUS` (8) to the list; done now and on every focus event of the list. **WHY** a chosen icon is tinted blue only while the list believes it has the focus. Told otherwise, it still gets every key.

### 8.7 Accessibility events instead of a mouse hook

`SetWinEventHook(e, e, NULL, callback, 0, 0, 0 = out of context)`, one hook for each event, calls back on the UI thread without anything being loaded into other programs. Kept for the life of the process:

| Event | Reaction |
|---|---|
| `EVENT_SYSTEM_FOREGROUND` 3 | the window may be that of the program being opened (section 16) |
| the rest only if the window is the desktop's icon list: | |
| `EVENT_OBJECT_FOCUS` 0x8005 | iOS icons on: remove the tint |
| `EVENT_SYSTEM_CAPTURESTART` 8 | drag button down: remember the cursor (`Arrangement.Press`) |
| `EVENT_SYSTEM_CAPTUREEND` 9 | `AdaptSoon`; drag button still down: a drag begins (`Arrangement.Drag`); animation enabled and no mouse button down: ask for the focused item and keep it as `pressed` |
| `EVENT_OBJECT_INVOKED` 0x8013 | animation enabled: the item with index `idChild - 1` was opened; use `pressed` if it has that index, otherwise ask now; if it has a path and is not one of our folders, start the animation |

**WHY** the item is asked for after the first click of two: when the second one opens the program, Explorer is too busy to answer. With the button still down a drag has begun, which is no time for questions.

`EVENT_OBJECT_SHOW` 0x8002 (idObject 0, idChild 0) is listened to only while an animation waits, **WHY** there are many of these.

Mouse state: `GetAsyncKeyState`. "Mouse is down" = button 1 or 2 (something may be on its way from one place to another). "Drag button" = the left one, or the right one if buttons are swapped (**WHY** the other one opens a menu, which must find the icons as they were chosen).

### 8.8 Restarting Explorer

The way installers do it: Explorer saves its state, closes and comes back. Takes a few seconds. On a worker thread.

1. Process of `GetShellWindow()`; with its start time a `RM_UNIQUE_PROCESS`.
2. `RmStartSession`, `RmRegisterResources` (that process), `RmShutdown(0)`.
3. Wait 5000 ms for it to end, otherwise kill it and wait again up to 5000 ms. **WHY** a leftover of the old Explorer would keep answering for the desktop it no longer has. (Seen: normally gone within 1 s, once after 12 s.)
4. If asked: delete `%LOCALAPPDATA%\Microsoft\Windows\Explorer\iconcache_*.db`; Windows builds these files anew, those another program has open stay.
5. `RmRestart(0)`, `RmEndSession` (always).
6. Wait up to 50 x 100 ms for `GetShellWindow`; if there is none, start `explorer.exe` (the one in the Windows folder, by its full path). Never leave the user without a taskbar.

If there is no shell window at first, or its process is gone by the time it is opened, or it cannot be opened or asked: it went away by itself, go on with step 6. Failures of `RmRegisterResources`, `RmShutdown` and `RmRestart` are not looked at either; steps 3 and 6 deal with whatever they left.

### 8.9 The listener window

A hidden **top level** popup window named `IosFolders` (`WS_POPUP`), not a message-only window, which would not hear broadcasts.

| Message | Reaction |
|---|---|
| `TaskbarCreated` (registered) | `desktopReplaced`; refresh in 1.5 s; `AdaptSoon` |
| `WM_DISPLAYCHANGE` 0x7E | `resized`; `LargeIcons.Unsettle`; refresh in 1.5 s; `AdaptSoon` |
| `WM_SETTINGCHANGE` 0x1A | refresh in 1.5 s; `AdaptSoon` |

Refresh:

- If `desktopReplaced`: if the desktop is not ready, try again in 1.5 s, up to 40 more times (**WHY** a starting Explorer announces its taskbar before its desktop can be talked to). Then wait until there are icons and their number has not changed for 0.5 s, 5 s at most, 15 if it does not answer (**WHY** a starting Explorer fills its desktop after it can be talked to, and an item that is not there yet cannot be placed). Then: if a layout was kept and large icons are off, place its items; forget it; `LargeIcons.Restore`; if iOS icons are on, `HideDesktopHighlight`; close all widgets, clear the table, `SyncWidgets`. **WHY** the old desktop window owned the widgets, and they outlive it: they stay on the screen as orphans, without the place in the order of windows that their owner gave them.
- Otherwise: if `resized`, `LargeIcons.Restore`. For each widget: back to its saved position (back from a smaller screen, too), keep it on the screen, refresh its backdrop.

While icons are being switched (6.5) or Explorer is being restarted by us, no refresh makes widgets, whatever message has come: the old Explorer may go on answering for a while (once 12 s), and a widget made then would belong to a dying desktop.

An owner in another process normally does not take our windows along, but that is Windows' business: `WM_DESTROY`/`WM_NCDESTROY` may arrive uninvited, and every stored window handle must be able to become invalid.

### 8.10 Icons of files

`IShellItemImageFactory::GetImage(size, 0)`: icon or thumbnail as Explorer shows it, without the shortcut arrow. The bitmap has 32 bits with **straight alpha** (checked: colour channels exceed alpha in half-transparent pixels), size exactly as asked. All analysis in section 10 works on straight BGRA. Failure = none.

Thumbnail test: the same with 48 px and `SIIGBF_THUMBNAILONLY` (8).

"file,index" from the registry: split at the last comma, expand environment variables, `PrivateExtractIcons` with the wanted size.

Type of an extension: `AssocQueryString(ASSOCSTR_PROGID = 20)`; empty extension or failure = empty.

### 8.11 Shortcuts

- Icon: `IShellLink::GetIconLocation` -> `file,index`; empty if it shows the icon of its target. Loading with mode 0 to read, 2 to write; `SetIconLocation`, `IPersistFile::Save(path, true)`.
- What a shortcut opens: `.url`: the `URL` of `[InternetShortcut]`. `.lnk`: first `MsiGetShortcutTarget` + `MsiGetComponentPath` (state 3 = installed locally), **WHY** shortcuts of Windows Installer name a component instead of a file. Otherwise the parsing name (0x80028000) of its id list, which may be an address such as `steam://rungameid/1`.
- A `.lnk` to an address: `SHParseDisplayName(address)`, `SetIDList`, `SetIconLocation(icon, 0)`, save.

### 8.12 Folder icon and notifications

`SetFolderIcon(folder, icon)`: `SHGetSetFolderCustomSettings` with `FCSM_ICONFILE` (0x10) and `FCS_FORCEWRITE` (2). **WHY** through the shell: it also drops its cached copy of `desktop.ini`. Read the folder's attributes before and set them again after, **WHY** the call clears "system", which would reveal the folder of a widget. Then `SHCNE_UPDATEITEM` (0x2000) with `SHCNF_PATHW` (5).

`SHCNE_UPDATEDIR` (0x1000) for the parent when an item has to leave or come back. `SHCNE_ASSOCCHANGED` (0x08000000) makes Explorer forget all remembered pictures, and the whole desktop blinks; use it only where this document says so.

### 8.13 Dragging, dropping, deleting

- Out: `SHCreateItemFromParsingName` -> `BindToHandler(BHID_DataObject {b8c0bd9f-ed24-455c-83e6-d5390c4fe8c4})` -> `SHDoDragDrop(hwnd, data, NULL, copy|move|link = 7)`. The way Explorer does, ghost image included. Blocks until the drop (a modal loop; our messages go on).
- In: the shell's own drop target of the folder, `BindToHandler(BHID_SFUIObject {3981e225-f559-11d3-8e3a-00c04f6837d5}, IDropTarget)`, registered for the widget window. **WHY** the same moves, prompts and undo as dropping on its icon.
- Delete: `SHFileOperation(FO_DELETE = 3)`, owner = the window of the panel, path with a double zero, flags `FOF_SILENT` 4 | `FOF_NOCONFIRMATION` 0x10 | `FOF_ALLOWUNDO` 0x40 | `FOF_WANTNUKEWARNING` 0x4000. Into the recycle bin without a question; Explorer asks by itself if something is too large for the bin and shows its own errors.

---

## 9. Style and `OfTiles`

Fields and defaults: `Look` = Dark, `Bright` = false (light variant of Clear and Tinted), `Colored` = false (Clear only: signs keep their colours), `Hue` = 210, `Strength` = 0.7 (0 grey, 1 full colour), `Density` = 0.5 (glass: 0 ultra clear, 1 almost solid).

`OfTiles` is what a tile depends on; it is stored in line 2 of the notes and compared as text:

```text
"6 " Look " " A " " B " " C
A = Bright for Clear and Tinted, otherwise False
B = "{Colored} {OfGlass}" for Clear, otherwise empty
C = "{Hue:0} {Strength:0.00}" for Tinted, otherwise empty
OfGlass = "{Density:0.00}"
```

With the defaults, quotes added: `"6 Light False  "`, `"6 Dark False  "`, `"6 Clear False False 0.50 "`, `"6 Tinted False  210 0.70"`. **Mind the trailing and double blanks**: a mismatch marks all tiles outdated, redraws everything and makes the settings window ask for administrator rights. The leading `6` is the version of the drawing; raise it only if tiles are meant to look different.

---

## 10. Drawing tiles and folder icons

Pixel sizes, no DPI. Colours are 8-bit sRGB; gradients interpolate in sRGB. Drawing target premultiplied BGRA. Scaling: WPF `HighQuality`, which is the Fant filter **[WPF]**; WIC offers the same as `WICBitmapInterpolationModeFant`. Another filter must still pass the comparison limits of section 12, where the margin is small (10.5 of 12). The thumbnails of `Difference` are the exception: what the C# build made there is plain bilinear, `WICBitmapInterpolationModeLinear`.

### 10.1 Source of a tile

Ask for 256 px. If less than 5 % of all pixels are "outside the middle" and visible, take the 48 px one instead (if there is one). **WHY** without a large picture the shell centres a small one in a thin frame; the 48 px one then has more to offer.

`OutsideMiddle`: `a = width*7/32`, `b = width - a` (integers; `a`, `b` are also used for y); count pixels with (x < a or y < a or x >= b or y >= b) and alpha > 40; divide by width*height.

### 10.2 Analysis of a picture (straight BGRA)

`Luminance = 0.299 R + 0.587 G + 0.114 B` (0..255). `Distance(a,b) = (|dR|+|dG|+|dB|)/3`. "Solid" = alpha > 128. Outside the picture alpha is 0. The analysis is the same for every style, and the slow part: keep it while one source is drawn in several sizes.

1. `Bounds` = box around all pixels with alpha > 24; nothing, if there is no such pixel or no solid one in it: then **no tile is made**.
2. `side = max(w, h)`; rim depth `d = max(1, side/32)`. Rim = solid pixels in the box with a pixel of alpha <= 128 at distance d to the left, right, above or below; if none, the pixel at the box corner.
3. `Edge` = median of the rim for each channel separately (sorted, element `count/2`).
4. `EvenRim` = mean distance of the rim to `Edge` < 22.
5. `Cover` = solid pixels in the box / side².
6. `sign` = solid pixels with distance to `Edge` > 40. `Differs` = their share of the solid ones. `signBrightness` = their mean luminance, 255 if none.
7. If `Cover > 0.9` and not (`EvenRim` and `0.05 < Differs < 0.6`): it is a picture, not a sign: `Bounds = WithoutMount()`.
8. From the solid pixels in the (new) bounds, sorted by luminance: `Brightness` = mean, `low` = element `n/20`, `high` = element `n-1-n/20`.

`WithoutMount`: **WHY** many game icons are a picture in a white or metal frame, often behind the head of the hero, so one side that shows it is enough.

```text
side = min(w, h); limit = side*16/100; deepest = 0
for each of the 4 sides:
  run = 0; end = 0
  for depth in 0..limit:
    over i in side/4 .. side*3/4 (exclusive): the pixel at this depth from that side, at i along it, box coordinates
    pale = Luminance > 150 and max(R,G,B) - min(R,G,B) < 45
    if number of pale >= 0.75 * count: run += 1; end = depth + 1
  if run >= max(2, side*4/100): deepest = max(deepest, end)
if deepest == 0: unchanged
deepest += max(1, side/40)      // and the shaded inner edge of the frame
shrink the box by deepest on all four sides
```

`GroundOf(picture)` = `Edge` if `Cover > 0.98`, otherwise none.

### 10.3 Ink: the icon in one colour

`Ink(ground?, photo, ink?, keepDark = false)`: light and shade turned into transparency. With a ground colour, whatever has that colour disappears. Without an ink colour the original colours stay.

```text
flat = high - low < 40                     // a sign in a single tone stays solid
if ink is none and not keepDark and not photo and (ground is none ? Brightness : signBrightness) < 70: ink = white
                                           // a dark sign keeping its colours would drown in the glass
for each pixel of Bounds:
  tone = flat ? 1 : clamp01((Luminance - low) / (high - low))
  strength = ground given ? clamp01((Distance(colour, ground) - 12) / 60)
           : photo        ? 0.08 + 0.9 * tone
           :                0.45 + 0.55 * tone
  out = (ink or colour), alpha = trunc(alpha * strength)
```

### 10.4 What a tile is made of

```text
oneColor = EvenRim and Differs > 0.05
full     = Cover > 0.9
disc     = not full and Cover > 0.72 and oneColor
signOnly = (full or disc) and oneColor and Differs < 0.6     // a sign on a plain ground: only the sign matters
photo    = full and not signOnly
scale    = full ? 1.08 : disc ? 1 : 0.72                     // 1.08 cuts off the bevels and outlines old icons have
picture  = source cropped to Bounds
```

**Light, Dark**: `light` = vertical gradient (255,255,255) -> (228,229,234); `dark` = (58,58,62) -> (28,28,30).

- `plain = full and signOnly and (Luminance(Edge) < 32 or > 235)`: picture = `Ink(Edge, false, none, keepDark = true)`, ground = `dark` for a dark edge, `light` for a pale one. **WHY** pure black would vanish on a dark wallpaper and pure white brings its old shading along, so these grounds become ours.
- else `full`: ground = `Edge`, even.
- else `disc`: vertical gradient `Edge * 1.06` -> `Edge * 0.92` (each channel, at most 255, truncated): the tile continues the disc.
- else Dark: `Brightness < 75 ? light : dark` (**WHY** a dark sign would drown in a dark tile, and the other way round); Light: `Brightness > 215 ? dark : light`.

**Clear** (ground = glass, dark glass unless `Bright`):

- If not `Colored`, or `signOnly`, or (not `photo` and `Brightness < 70`): with g = `signOnly ? Edge : none`: `shadow = Ink(g, photo, black)`, `picture = Ink(g, photo, Colored ? none : white)`.
- else if `photo`: `scale = 0.8` (**WHY** a photo would cover the glass, so it lies on it as a smaller tile).
- Paint: the shadow, if any, with opacity `photo ? 0.45 : 0.3`, moved down by `photo ? 0 : size/48`, scale times `photo ? 1 : 1.03` (**WHY** keeps a white sign readable on a white wallpaper). Then the picture; if `photo and Colored`, clipped to the squircle of the plate shrunk by 10 % of its width on each side.

**Tinted**: ground if `Bright`: vertical gradient `HSL(Hue, Strength, 0.66)` -> `HSL(Hue, Strength, 0.50)`, otherwise (46,46,50) -> (18,18,20). Picture = `Ink(signOnly ? Edge : none, photo, Bright ? white : HSL(Hue, Strength, 0.70))`.

`HSL(h, s, l)`: channel(n) = round(255 * (l - s*min(l,1-l)*max(-1, min(k-3, 9-k, 1)))), k = (n + h/30) mod 12; R = 0, G = 8, B = 4.

### 10.5 Painting

`inset = round(size * 0.04)`; plate = square from `inset` to `size - inset`; everything is clipped to the squircle of the plate. (A folder icon is drawn without this clip; all lines of the glass lie inside the plate, so only the smoothing of the edge differs.)

**Squircle** of a rectangle (the iOS corner: the curve starts gradually instead of where an arc meets a straight line): closed polygon of 180 points, i = 0..179, a = i*π/90, p = 2/5:

```text
x = X + W/2 * (1 + sign(cos a) * |cos a|^p)
y = Y + H/2 * (1 + sign(sin a) * |sin a|^p)
```

**Put(picture, plate, scale)**: while `max(pw, ph) >= 2 * plate.W * scale`, halve the picture; then fit it so that its longer side is `plate.W * scale`, centred. **WHY** drawn at less than half its size a picture gets jagged, so it is halved evenly as often as needed. Halving: premultiplied (**WHY** transparent pixels bring no colour in), size `(w+1)/2 x (h+1)/2`, each channel `(a+b+c+d+2)/4`, the last row or column repeated for odd sizes.

**Glass on an icon** (can only be painted: a clear plate, light from the top left and a rim that catches it), `DrawGlass(plate, size, density, dark, backdrop?)`. `White(a)` = white with alpha trunc(a); `avg` = backdrop average, 0 without one; `line = max(1, size/64)`:

1. If dark: fill (16,16,20) with alpha `trunc(34 + 166 * density)`.
2. If `avg > 0`: a 16x16 picture stretched over the plate, colour R=16 G=16 B=20, straight alpha `trunc(255 * Dimming(backdrop.At((x+0.5)/16, (y+0.5)/16)))`: the dimming flows from corner to corner.
3. Gloss: vertical gradient, `gloss = (dark ? 0.5 : 1) * (1 - 0.55 * avg)`:
   top `White((40 + 96*density + (dark ? 0 : 60*density²)) * gloss)`, bottom `White((12 + 48*density + (dark ? 0 : 100*density²)) * gloss)`.
4. Dark hairline: black alpha 0x48, width `line`, along the squircle of the plate shrunk by `line/2`. Shows the glass on white.
5. Rim: width `line`, along the squircle of the plate shrunk by `1.4*line`; gradient of white alpha 0xF0 at 0, 0x50 at 0.35, 0x40 at 0.65, 0xC0 at 1.
   **[WPF]** the gradient "at 45 degrees" runs from the top left corner to (**0.7071, 0.7071**) of the bounding box, not to its corner; beyond that the last colour stays.

**Dimming**: how much darker glass has to be over a wallpaper of this brightness. Rises gently, without a point where it switches: `t = clamp01((b - 0.2) / 0.8)`, `0.62 * t² * (3 - 2t)`.

### 10.6 Folder icon

`inset = round(size*0.04)`, `plate = size - 2*inset`, `mini = floor(plate*0.25)`, `gap = max(1, round(plate*0.055))`, `start = floor((size - 3*mini - 2*gap)/2)`. Each size is drawn on its own pixel grid, so the 48 px desktop icon stays sharp.

`DrawGlass(plate, size, Density, dark = Look is Clear and not Bright, backdrop of the folder)`, not clipped; then up to nine pictures at `start + (i%3)*(mini+gap)`, `start + (i/3)*(mini+gap)`, `mini` square. Pictures: the iOS tile at 64 px if icons are on, otherwise the shell's picture at **48 px, WHY** for anything larger the shell pads icons that have no big picture with an empty frame. A missing picture leaves a hole.

`Items(folder)`: entries that are neither hidden nor system, sorted by name (section 2). Full paths.

`Update(folder)`, also turns a plain folder into an iOS one:

1. First nine items. Name = `.icon-` + hash + `.ico`. **WHY** Explorer caches icons by path, so every new picture needs a new file name.
2. If that file exists, the folder is ours and `desktop.ini` mentions the name: done. (Otherwise the watcher would hear our own change and loop.)
3. Write the icon Hidden+System. If not ours yet, write `desktop.ini` with `[.ShellClassInfo]\r\nDirectoryClass=IosFolder\r\n`, UTF-16 with BOM, Hidden+System; otherwise the file is kept, it holds the folder's settings.
4. Set ReadOnly on the folder, **WHY** Explorer reads `desktop.ini` only in read-only or system folders.
5. `SetFolderIcon(folder, name)`.
6. Delete other `.icon-*.ico`; one that Explorer is reading stays until the next update.

Before overwriting a hidden or system file set its attributes to Normal, **WHY** Windows refuses otherwise.

Hash: first 6 bytes, lower-case hex, of MD5 over the UTF-16LE text: *build constant* + (`OfTiles` if icons are on) + `OfGlass` + `Bright` (`True`/`False`) + backdrop text + for each item `|` + file name + last write time (UTC). The build constant made a new version of the program redraw icons made by an old one; the C# version used its module id **[DROP]**. Use a constant that changes with the drawing code and is **the same on every run**. The value need not match the C# one, and MD5 is not needed: any stable hash with 12 hex digits does.

Announcing a change of `desktop.ini`: `SetFolderIcon` again with the icon file it already names.

### 10.7 Folder settings

- `SetWidget(on)`: write or remove `Widget`; set or clear Hidden **and** System on the folder (**WHY** hidden alone would leave a ghost icon for people who show hidden files); notify the item and the parent. The widget stands in for the desktop icon, so the folder is hidden while it is on.
- `SetShowsName(on)`: write `ShowName` 1/0; remove or set `LocalizedResourceName`; announce.
- `KeepNameHidden`: if `ShowName` is `0` but the label is not the no-break space, `SetShowsName(false)`. **WHY** renaming a folder in Explorer brings its label back.

---

## 11. iOS icons: applying and restoring

### 11.1 Which items

`Candidates(desktop)`: for each entry of the desktop folder (hidden ones too):

- a file: if `.lnk` or `.url`;
- one of our folders: the `.lnk`/`.url` directly inside;
- another folder: if it has no `desktop.ini`, or its icon is one of our tiles. Plain folders with an icon of their own are left alone.

For the user's own store additionally: `type:<ProgID>` for files on the desktop whose icon comes from their type, one for each type; `bin:empty`, `bin:full`; and every `type:`/`bin:` in line 3 of the notes, **WHY** those changed earlier count even when the last file of the kind is gone.

`TypesOn`: visible files that are not shortcuts, whose type is known, that have **no thumbnail**, and whose `HKCR\<ProgID>\DefaultIcon` exists without `%1`. Not pictures, which show themselves, or programs, which bring their own.

Stores: the user's desktop with `<Install>\icons`; the public desktop with `<Shared>`. An icon is "ours" if its path starts with either store.

The present icon ("file,index" or empty): registry items: 4.2. Folders: `IconResource`. `.lnk`: the link. `.url`: `IconFile` and `IconIndex` of `[InternetShortcut]`. A shortcut is recognised by the icon it points at, so it can be renamed or moved in between.

### 11.2 Switching on, refreshing

- `TurnOn`: create the store, create `on`, `Refresh`.
- `Refresh` (also picks up shortcuts that appeared since, or that an installer has written anew), under the lock: if not on, stop. `Backdrop.Measure`. `Apply(user desktop, own store)`. If `<Shared>` exists, `Apply(public desktop, shared store)`: **WHY** those can be redrawn once `TurnOnShared` has allowed it; new ones need administrator rights and are skipped. If anything was redrawn under its old name: `SHCNE_ASSOCCHANGED`, **WHY** Explorer remembers pictures by name, and only this makes it forget them all.

### 11.3 Apply(desktop, store)

`quietly` = own store and at most **12** outdated tiles. **WHY** after a few icons were moved only those get a new picture, under a new name. The same names for all need `SHCNE_ASSOCCHANGED`, which makes the whole desktop blink.

For each candidate; a file failure (no rights, in use, broken) skips it, it keeps its icon:

1. Read the icon; `former` = its id if ours. If ours but from another store: skip.
2. `backdrop` = `Backdrop.Of(path)`.
3. If `former` is current (line 2 = `OfTiles`, line 6 = backdrop text or empty): a `.url` that could not be replaced earlier is tried again (11.4); next item.
4. A new item for the shared store: open the file for writing once and close it. **WHY** without the right to change it, nothing is to be left behind.
5. Source: new: first source (below). Known with line 5 = `2`: the stored `.png` (none: search again). Known otherwise: search again.
6. Draw the ICO. No source or nothing to see: skip.
7. `rename` = known, `quietly` and `.lnk`. New id for new and renamed tiles, otherwise the same id.
8. Write `<id>.ico`, `<id>.png` (the source).
9. New: copy the shortcut to `<id>.bak` (files only); write `<id>.txt` with only the former icon (**WHY** before the shortcut changes, so the way back is never lost); point the item at `<id>.ico,0`.
   Renamed: copy `.txt` and `.bak` to the new id, point the item at it, delete the old id's four files, `SHCNE_UPDATEITEM` for the shortcut.
   Otherwise: `redrawn = true`.
10. Write the full notes last: until then the tile counts as not done.
11. A `.url`: replace it by a `.lnk`.

After the loop put the replaced files in place (11.4). Result: `redrawn`.

First source: `type:` the first file of that type on the desktop, section 10.1; `bin:` 256 px of the HKCR value; shortcut: `BetterIcon.Find(path, source)`; folder: section 10.1.

Search again: registry items and folders: the stored `.png`. Shortcuts: if the former icon names an existing `.ico` that is not ours, its largest frame (widest, then most bits per pixel); otherwise copy `<id>.bak` to a temporary file with a random name and the extension `.url` (line 4 = `url`) or that of the shortcut and ask the shell about that untouched copy; then `BetterIcon.Find`. Delete the copy.

### 11.4 Web shortcuts

**WHY** Explorer shows every few `.url` with a small picture in a frame, whatever its icon file holds. A `.lnk` to the same address is always right.

If there is an address, no `.lnk` of that name and a `.bak`: create the `.lnk` to the address with our icon; read its icon back and compare with `<id>.ico,0`; rewrite the notes with empty line 3 and `url` in line 4. On any failure delete the `.lnk`; the `.url` is still there. Then exchange:

- on the user's desktop: remember where the old icon was; in **all** `desktop-layout*.txt` replace the old item's id by the new one (`LargeIcons.Exchange`);
- note that files were exchanged (24.4): from now on no layout is remembered until `LargeIcons.Restore` has put everything where the file says;
- delete the old file.

The rewrite does this in a child process that may be ended at any moment. If it ends after the `.lnk` was made and before the `.url` is gone, both are there and share one id: the `.lnk` "of that name" exists, so the C# rule above would leave the `.url` for ever, and restoring would fail on it for ever. So: a `.lnk` of that name whose icon is this very `<id>.ico,0` is our own: write the notes if need be and go on with the exchange. In 11.6: if `<name>.url` is there and its icon is this very id, it is not a file of the user's that is in the way, but ours: copy the `.bak` over it. Then, if there is a `.lnk` of that name with this id, exchange `.lnk` -> `.url`, which deletes the `.lnk`; without one there is nothing more to do. All of this whatever line 4 says, and whichever of the two files comes first. **Never exchange a file with itself**: the last step would delete what was just restored.

Afterwards up to 60 rounds, 100 ms apart, put the new files where the old ones were. **WHY** Explorer needs a moment to notice new files and puts them wherever there is room.

### 11.5 Writing an icon

- Folder, icon given: ReadOnly on, `SetFolderIcon`. Empty: delete `desktop.ini` (attributes Normal first; **WHY** only folders without one get a tile, so the file is ours) and clear ReadOnly.
- `.lnk`: `SetIconLocation(file, index)`; empty = "" and 0.
- `.url`: in **one write**, **WHY** Explorer reads the file as soon as it changes and would remember a half-changed icon. Treat the bytes as Latin-1 (one character a byte, so whatever else is in the file survives); find `[InternetShortcut]` (none = failure); remove `IconFile=` and `IconIndex=` lines in that section only; insert `IconFile=` and `IconIndex=` right after the header (file name in the ANSI code page); join with `\r\n`.

### 11.6 Restoring

`Restore(desktop, store)`: for each candidate whose icon lies in this store: read the notes. Line 4 = `url`: copy `<id>.bak` to `<name>.url` (fails rather than overwrite a file that is not ours, see 11.4), exchange as above. Otherwise write back line 1. Then delete the four files of every id done, put moved ones in place. True if anything had a tile. **WHY** tiles still in use, by a shortcut moved elsewhere for example, stay.

`TurnOff` under the lock: delete `on`; then, if the store exists, `Restore`. Also finishes what was interrupted earlier; false if nothing was left to put back. **WHY** the mark goes first (the C# version deleted it last): the child process may be ended half way, and with the mark still there the next refresh would draw all tiles again instead of `FinishTurningOff` putting back the rest (24.5).

### 11.7 The part with administrator rights

`TurnOnShared`: create `<Shared>`; write `empty.ico`; for 29 and 77: keep the former value in `arrow.txt` / `shield.txt` unless it is already ours, set `empty.ico`; `Apply(public desktop, shared store)`; then give the current user **Modify** on the `.ico`, `.png` and `.txt` of the tiles used on the public desktop. **WHY** from now on the pictures, and nothing else, can be redrawn without asking for these rights again. Everyone can read them.

`TurnOffShared`: `Restore(public desktop, shared store)`; for 29 and 77, if the kept file exists: write the former value back or delete the value if it was empty; delete the file.

`OverlaysAreHidden` = both values are `empty.ico` (false after an update that hides one more of them).

`SharedIsOutdated` = on, and (overlays not hidden, or some shortcut or folder of the public desktop has no tile or one that is not current). The user said no to the administrator prompt, or a new version draws tiles differently.

### 11.8 Pictures for panels and folder icons

`Image(path, pixels)`: none if icons are off. If the item has a tile: from the `.ico` file itself, the smallest frame of at least `min(256, pixels)`, **WHY** the shell remembers the former icon of a `.url` for as long as this process runs. Otherwise draw a tile from the item's source at that size. For a plain file the icon of its type counts.

`SourceFor(path)` (opening animation, preview): the stored source if it has a tile, otherwise section 10.1.

Samples for the preview: known programs first: `Steam`, `Blender`, `Discord`, `Spotify`, `Google Chrome`, `Visual Studio Code`, `Firefox`, `WhatsApp`, `Epic Games Launcher`, `Obsidian`, `Microsoft Edge`; for each the shortcut (both desktops, both Start menus with subfolders) whose name starts with it, the shortest (`Steam` rather than `Steam Support Center`); then `explorer.exe`, `notepad.exe`, `regedit.exe`, `System32\cmd.exe`, `System32\Taskmgr.exe` of the Windows folder. The first five that have a picture. Never whatever else lies on the desktop.

---

## 12. Better icons and picture comparison

**WHY** Steam, Epic and some installers give a shortcut a tiny icon although the program itself has a large one.

`Find(shortcut, small)`: only if `small` is at most 64 px wide. `least = 58.0` (**WHY** the same picture with another background stays below, the logo of an engine does not). For up to 24 programs:

- its source (10.1) must be wider than `small`;
- `d = Difference(small, icon)`;
- if `d >= least`, nothing better found yet and `Plain(program) == Plain(shortcut)`: this is the game itself, even if its icon is drawn a little differently, unless it is only the one of Unity: take it if there is no `UnityCrashHandler*.exe` beside it with an icon, or that icon differs from this one by more than 12;
- if `d < least`: `least = d`, take it.

`Plain` = file name without extension, only letters and digits, lower case.

Programs: the target if it is an existing `.exe`. Otherwise the game's folder: `*.exe` in it and in its direct subfolders, without names matching (ignoring case) `crash|unins|setup|redist|dotnet|server|report|install|updat|benchmark|config`, **WHY** engines bring programs of their own along, with their own icons.

- Steam: `^steam://(rungameid|run)/(\d+)`; `SteamPath\steamapps\libraryfolders.vdf`, every `"path" "<library>"` (`\\` -> `\`); the first library with `steamapps\appmanifest_<id>.acf`; its `"installdir" "<name>"` -> `<library>\steamapps\common\<name>`.
- Epic: `com.epicgames.launcher://apps/` (30 characters, ignoring case); the rest up to `?`, percent-decoded, after the last `:` = app; in `%ProgramData%\Epic\EpicGamesLauncher\Data\Manifests\*.item` the file containing `"AppName": "<app>"`; its `"InstallLocation": "<folder>"` (`\\` -> `\`).

`Difference(a, b)`: 0 for the same picture, whatever its size, margins and ground; 255 for black and white. Both are drawn as 24x24 thumbnails, stretched to the full square, on a plain ground, with **linear** interpolation (measured: it gives 10.42 and 60.69 where the C# build gave 10.46 and 60.93; Fant gives 5.30 and 56.18, and with that notepad would count as regedit); mean of `|x-y|` over the three colour channels (the C# code averaged four bytes and multiplied by 4/3, **WHY** the fourth byte is always the same). Smaller of:

- ground grey (128,128,128), both cropped to their content (box of alpha > 24, or the whole);
- if `GroundOf(a)` exists: that ground, both uncropped. **WHY** one may stand on a coloured square and the other on nothing.

Limits in use: 58 (another icon), 12 (Unity). Measured with the C# build: the same icon scaled to 19 % differs by 10.46, regedit from notepad by 60.93.

---

## 13. Backdrop and glass

### 13.1 Backdrop: how bright the wallpaper is under each icon

**WHY** so that glass can be darker where white signs would vanish. Four corners, steps 0..8. Neighbours measure nearly the same place, which keeps them alike.

- `Average` = mean / 8. `At(x, y)` = bilinear between the corners / 8.
- Text = the four numbers with blanks.
- `Of(path)`: none unless the look is Clear (the others are opaque). `bin:*` -> the recycle bin's id. `type:<ProgID>`: the rounded mean of all known desktop items of that type, **WHY** one picture for all files of a kind, so it has to suit all their places. Otherwise the item itself, else its parent folder (for things inside a desktop folder), else none.

`Measure`, Clear only:

1. Not within 20 s after the start of the process if anything is known, **WHY** right after signing in the wallpaper may not be there yet; what was measured last still holds.
2. Read the layout; on shell failure stop. Icon rectangles = places + `DesktopOrigin`, icon size.
3. Capture the desktop (13.2); lightness 0..1 of 6x6 px cells from every second pixel in both directions: sum of `0.299R+0.587G+0.114B` of the 9 pixels / 9 / 255.
4. Cells covered by icons are blanked: they say nothing about the wallpaper.
5. For each corner of each icon: weighted mean over cells within 10 cells (60 px), weight `exp(-(dx²+dy²)/50)` in cells (30 px); 0 if there is none.
6. An item changes only if some corner moved by at least **1.3** steps (exact new value against the old rounded one). **WHY** small changes, such as those of a moving wallpaper, do not count. New value = rounded.
7. If anything changed, write `backdrops.txt`. Entries are never removed.

### 13.2 Captures

- Desktop: `PrintWindow(Progman, dc, PW_RENDERFULLCONTENT = 2)` into a bitmap of its window size: wallpaper and icons, without the windows in front. Used for widgets and backdrops. Full size (2560x1440 = 14 MB): free it at once.
- Screen: `BitBlt` from the screen. Used for an opened folder and the opening animation, **before** our window is shown, so the picture does not contain the panel itself.

Copying an area that reaches over the edge leaves what is outside as it was.

### 13.3 Refraction

Straight BGR(X) bytes, 4 a pixel. Draws the piece of glass `pane` (pixels, fractional) over `source` into `target`; pixels outside the pane are left alone. The flat middle stays as it is. In a rim as wide as the corner radius the surface curves down, so each pixel shows a point further inside; red and blue bend differently, which gives the coloured fringe.

```text
columns max(0, trunc(left)) .. min(width, ceil(right)), rows likewise
copy source to target for this row piece
for each pixel: c = (x+0.5, y+0.5) - centre of the pane
  qx = max(0, |cx| - (W/2 - r)); qy = max(0, |cy| - (H/2 - r))
  both 0: leave                                   // the flat middle
  f = sqrt(qx²+qy²); f > r: leave                 // outside the rounded corner
  t = f/r                                         // 0 where the rim starts, 1 at the edge
  shift = 2 * r * (1 - sqrt(1 - t²))
  n = (sign(cx)*qx/f, sign(cy)*qy/f)
  for channel 0..2 (B, G, R):
    bend = shift * (1 + 0.1 * (channel - 1))
    target = Sample(source, x - nx*bend, y - ny*bend)
Sample: clamp x to 0..width-1.001, y to 0..height-1.001; bilinear; truncate to a byte
```

### 13.4 Erase

Paints an area over with a blend of the pixels around it. Area cut to `1..width-1`, `1..height-1` (the blend needs a pixel on every side), then per channel, `fx = (x-left+1)/(w+1)`, `fy = (y-top+1)/(h+1)`: mean of the linear blend between the pixel left of the area and the one right of it, and the same between above and below. Works in place. An area partly or wholly outside must not fail.

### 13.5 Brightness, frosted screen

`Brightness(pixels)` = mean of `0.114B+0.587G+0.299R` / 255.

`Frosted(area)`, the screen as behind frosted glass, for large areas: capture, scale down to 1/10 (high quality bilinear), three times (horizontal, then vertical) box mean over 5 pixels (-2..2, fewer at the edges, integer division), then stretched again by whoever draws it.

---

## 14. Large icons and arrangement

### 14.1 Large icons

On while `desktop-layout.txt` exists. There is one remembered layout for every size of the virtual screen, **WHY** a game that lowers the resolution makes Explorer push the icons together, and it never pulls them apart again.

**On**: read the layout and whether Explorer snaps to its grid; write `desktop-layout.txt` (before anything moves); show `Spread(layout, virtual screen width)`; `Remember`.

**Show(layout)**: `SetDesktopIcons(size, no labels, steps, no snap)`, place all items, `Arrangement.Accept(layout)`.

**Restore** (at every start, after an Explorer restart, after a change of the screen; **WHY** Explorer forgets the hidden labels and the grid when it restarts): `unsettled = false` and nothing exchanged any more (24.4); if on: rename an old single-size file if this size has none; if there is a file for this size, `Show` it. Shell failure: Explorer is not there yet and will announce itself. (In the rewrite `unsettled` then stays set and the minute timer tries again: names stay hidden through a change of the screen, so the C# version could write down the icons as Explorer had pushed them together.) A size never seen before has no file: nothing is shown, the next `Remember` writes one.

**Remember** (notes where the user has put the large icons; every minute, after switching on, before an Explorer restart, at the end): not if off, `unsettled`, files were exchanged and not yet put in place (24.4), or a mouse button is down. Read the layout. Not if the labels are not hidden (8.2) or `StepX` differs from `Step(icon size)`, **WHY** not while a restarted Explorer still shows its own idea of the desktop. Then `Arrangement.Settle`; if that gives a layout, write the file.

**Unsettle** on `WM_DISPLAYCHANGE`: nothing seen now is worth remembering until `Restore`. **Settled** = off, or (not `unsettled` and a file for this size exists).

**Off**: `SetDesktopIcons(former size, labels, former steps, no snap)`; place the former items; if the desktop does not answer afterwards, fail and keep the files; if it snapped before, `SetDesktopIcons` again with snap; delete all `desktop-layout-large*.txt`; delete `desktop-layout.txt` last, so a failure on the way can be repeated. **WHY** placed first: with the grid on, an icon cannot take a place that another one is about to leave.

After switching (command or settings window): `LabelMenu`, `SyncWidgets`.

**Exchange(old, new)**: see 11.4.

### 14.2 Spread: the same rows and columns with larger icons

`Step(size) = size * 7 / 5` (integer). `size = min(256, former size * 3 / 2)`; `stepX = Step(size)`; `stepY = max(former stepY, Step(size))`. 48 px icons become 72 px on a 100x100 grid.

Item x = `(stepX - size)/2 + column * stepX`, y = `2 + row * stepY`. So with 72/100: x = 14 + 100c, y = 2 + 100r. Columns = `Assign(all x, stepX, screen width / stepX)`, rows = `Assign(all y, stepY, unlimited)`.

`Assign(places, step, count)`: every distinct old coordinate gets its own cell, in the same order; columns stay near their old place and move right only to make room:

```text
sorted distinct places p[0..n]
c[i] = max(i == 0 ? 0 : c[i-1] + 1, round(p[i] / step))
from the last to the first: c[i] = max(0, min(c[i], i == n-1 ? count-1 : c[i+1]-1))   // whatever was pushed over the far edge moves back, and its neighbours with it
```

Known limit: several monitors count as one wide desktop, so a column can land on a screen edge.

### 14.3 The grid of our own

**WHY** Explorer's own grid is switched off because it scatters the lower rows when several icons are dragged at once. So icons fall anywhere, and are put into the nearest cell before that can be seen.

State: `known` = the layout as the user left it, valid for one screen size only. `Grid` = `known` while large icons are on and the size fits, otherwise none.

`Cells(x, y, stepX, stepY, size)`: `left = (stepX - size)/2`, `top = 2`; number of columns = `max(1, (W - left - size)/stepX + 1)`, number of rows = `max(1, (H - top - size)/stepY + 1)` (virtual screen, integer division); cell = `(left + column*stepX, top + row*stepY)`, both counted from 0; ordered by `|cell.x - x| + |cell.y - y|`, ties column by column, then row by row. `Free` = the first not taken, or (x, y) itself if all are.

`Outcome(before, now, chosen, dx, dy)`, where everything belongs after the chosen icons were dragged:

1. Items in `now` that are not chosen and were in `before`: their old place, in the order of `now`.
2. `across = round(dx/stepX)*stepX`, `down = round(dy/stepY)*stepY`; a step below 16, the smallest icon, counts as 16, here and in `Cells`.
3. `taken` = the places of 1 and all cells covered by widgets.
4. Items chosen or new, ordered by their old y (new ones last, stable): a known one goes to `Free(old + (across, down))`, a new one to `Free(where it lies)`; each place becomes taken.

Items are matched by path; items without a path are left out; of several with one path the first counts. The result keeps the order: step 1, then step 4.

`Differences(wanted, now)`: items present in both whose place differs, with the wanted place.

### 14.4 Dragging

Only the button that drags (8.7) counts. The other one opens a menu: nothing of this may touch the selection then, or the menu lacks Cut, Copy, Rename and Delete.

1. The list takes the mouse (capture start) with the drag button down: remember the cursor.
2. The list lets go of it while the button is still down: a drag begins. Ignored if large icons are off, nothing is `known`, a drag is watched already or the screen size changed.
   - An 8 ms timer at top priority runs `Prepare` once and stops: chosen paths, `DesktopOrigin`, the ids of the chosen items ready to be moved. **WHY** asked while the icons are still held, so that nothing has to be asked when they are dropped.
   - A thread polls every 1 ms (with `timeBeginPeriod(1)`) until the drag button is up, noting Esc (0x1B) as cancelled, then posts `Drop` to the UI thread, first in line. **WHY** a timer would notice the drop a frame too late.
3. `Drop`: `dx, dy` = cursor now minus at the press. Start the check timer at 250 ms. `Prepare` if not done.
   Do nothing more if cancelled, Ctrl (0x11) or Alt (0x12) is down, the desktop does not lie open at the cursor, or the cursor is over an icon that is not chosen. **WHY** with these keys copies or shortcuts are made, and what is dropped on another icon or window does not move either.
   Otherwise `expected = Outcome(known, known, chosen, dx, dy)`, `known = expected` (the next drag may begin before the checks), move all at once; then for 6 frames (`DwmFlush`), while no mouse button is down, move them again if they are elsewhere (**WHY** in case Explorer was slower and has put them down only now).
4. `Check` after 250 ms, then 1 s, then 2 s later (**WHY** Explorer may have something to add a little later): read the layout; without an `expected` (dropped on a folder, copied or the like) `expected = Outcome(known, now, chosen, 0, 0)`: whatever is new gets a cell, the others stay. Put wrong items right one by one; `known = expected`.

Any shell failure ends the drag quietly. No glide: the icons have to be in their cells at once.

### 14.5 Settle (from Remember)

Nothing while a drag is being watched. If `known` fits this screen and these steps: put back what has moved without a drag, unless it is 60 % of all items or more, which looks like the user's doing, such as sorting. Then items off the grid (`(x - (stepX-size)/2) % stepX != 0` or `(y-2) % stepY != 0`) or under a widget go to the nearest free cell: something new lies where it fell, or where Explorer has put it, which knows nothing of the widgets. Accept and return the result.

---

## 15. Panel and widget

The opened folder is a rounded glass panel that grows out of the desktop icon. A widget is the same panel, always open, on the desktop. Lengths in units of 1/96 inch, multiplied by `scale` for pixels.

### 15.1 Windows

| | Opened folder | Widget |
|---|---|---|
| Style | borderless popup, layered, no taskbar button | same |
| Extended | topmost, takes the focus | `WS_EX_TOOLWINDOW` 0x80, `WS_EX_NOACTIVATE` 0x08000000 (out of Alt+Tab, and a click does not take the focus from the window the user works in), never activated on show |
| Owner | a hidden window of ours **[WPF]**: a visible popup without an owner and without `WS_EX_TOOLWINDOW` gets a taskbar button | `Progman`, **WHY** owned by the desktop, the widget stays visible when "Show desktop" clears the other windows away. Set before the window is first shown |
| Z order | top | `WM_WINDOWPOSCHANGING`: always `hwndInsertAfter = HWND_BOTTOM` (1), whatever the flags say |
| Drops | none | the folder's own drop target (8.13) |

One opened folder at a time; opening another closes the first. Widgets: one for each folder with `Widget=1`.

Hit testing: a layered window lets clicks through where alpha is 0. The glass is opaque and catches everything; the soft shadow around it also catches clicks, as dragging and menu area.

### 15.2 Content

Items as in 10.6 (visible ones, sorted). Columns = `clamp(ceil(sqrt(n)), 3, 5)`; the grid is always that many columns wide.

- Name: without extension for `.lnk` and `.url`, otherwise with it.
- Icon size: 72 with large icons, 48 otherwise. With large icons items have no label.
- Cell: 88x96, or for a widget while there is a `Grid`: `stepX/scale` x `stepY/scale`.
- Place in the cell: margins left and right 4, top 8, or `(cell height - icon)/2` in the grid; icon centred; label below with 4 distance: 12 px font, centred, wrapped, at most 32 high (two lines), ellipsis.
- Picture: `IosIcons.Image(path, icon size * scale)` or the shell's.
- Title (folder name): 17 px semibold, centred, at most 260 wide with ellipsis, 10 below it. Shown if `ShowsName(folder)`.
- Font: `Segoe UI Variable Text`, else `Segoe UI`.
- Tooltip and accessible name of each item: its name.
- Empty folder: 13 px, centred, wrapped, 264 wide, margins 20 above and 30 below: opened `This folder is empty. Drag shortcuts onto its icon on the desktop.`, widget `This folder is empty. Drag shortcuts or files here.`
- Order from top: title, empty text, scrolling grid. Scroll area at most 424 high (four rows and the top of the fifth, which shows there is more to scroll), in the grid 5 cells. No scroll bar. Wheel: about 48 a notch **[WPF, UNVERIFIED]**.

### 15.3 Size

`Space = 24` around the glass, for the shadow and the overshoot of the spring. Content margins 40 left and right, 38 above and below, so 16 and 14 inside the glass. Three columns: glass 296 wide, window 344.

In the grid (`Gap = 3` between the glass and the edge of its cells): content margin `Space - Gap = 21` on all sides, at least 3 cells wide and 1 high; the title gets 12 above. **WHY** the items lie exactly as the icons beside the widget do, so the glass covers whole cells.

The window always keeps room for the title, **WHY** switching it on needs no new picture of the screen. The glass = window minus `Space` on each side, its height measured without the title if that is hidden.

### 15.4 Position

**Opened folder**: icon rectangle = the desktop icon if the desktop is in front and has it (8.2); otherwise a 48x48 square centred on the cursor. Glass centred on the icon, then inside the working area of the monitor with 8 to spare. The motion starts from the icon shrunk by 4 % of its size on each side (the plate is a little smaller than the picture).

**Widget**: saved position, or the middle of the primary working area (`(work width - window width)/2`, likewise height). Then snapping, or if there is no grid or no room, the 8 rule above.

**Snapping** (`SnapToCells`): into the nearest cells without icons and other widgets.

```text
origin = DesktopOrigin + corner of the virtual screen - ((stepX-size)/2, (stepY-size)/2)     // corner of a cell instead of the picture; pixels
columns = ceil(glass width / cell width); rows = ceil(glass height / cell height)
left = (window left + Space - Gap) * scale
top  = (window top + Space + glass height + Gap) * scale - rows*stepY                        // the lower edge counts: with a title the glass ends within a cell
taken = all icons of the grid + cells of other widgets
for place in Cells(round(left) - origin.x, round(top) - origin.y, ...):
  glass left = (place.x + origin.x)/scale + Gap
  glass top  = (place.y + origin.y + rows*stepY)/scale - Gap - glass height
  skip if one of the columns x rows cells is taken, or the glass is not wholly inside the working area of some monitor
  take it: covered = those cells; window = glass - Space
```

`covered` cells are closed for icons (section 14.3).

### 15.5 Opening and closing

Spring for `progress` (0 = icon, 1 = open), section 16.4:

- open: frequency `2π/0.42`, damping 0.78, target 1; at rest when `|1-p| <= 0.0005` and `|v| <= 0.01`: set exactly 1 and **stop the frame clock**.
- close: `2π/0.28`, damping 1, target 0; the window closes at `p < 0.01`.
- It keeps its speed when the target changes, so closing halfway through opening is smooth.
- Frame time at most 1/30 s: a late frame slows the motion down for a moment instead of making it jump. The first frame counts 0.
- If Windows animations are off (`SPI_GETCLIENTAREAANIMATION`): open and close at once.

Each frame, `s = max(0, progress)`:

- glass = icon rectangle -> panel rectangle, linear in s; may overshoot. Radius: `icon width * 0.27` -> 32. Fractional pixels: must not snap while moving.
- items travel with the glass: same centre, zoom = glass width / panel width; opacity `clamp01((s - 0.03)/0.4)`. Draw them once and move that picture.
- everything: opacity `clamp01(s/0.12)`: melts out of the icon and back into it.

Closes on: loss of activation (not while dragging an item, and not in favour of its own menu, which was no window of its own to WPF), Esc, opening an item, a new `open`. Closing twice is one closing. **WHY** destroying the window deactivates it, which must not start the closing motion again.

### 15.6 The glass

Before the window is shown, capture the screen under it. If it grows out of a desktop icon, erase that icon (13.4) in an area 13 px left and right, 5 above and 44 below the icon rectangle (times scale): **WHY** the icon turns into the panel, so it must not show through the glass; covers its label and selection frame too. The picture stays the same while the panel is open (a live wallpaper stands still).

Layers from below, all with the glass rectangle and its radius:

1. Shadow: of a rectangle of black with alpha 0x80, blur 24, distance 4, direction 315°, opacity 0.35. **[WPF]** Meaning: offset (+2.83, +2.83), Gaussian with sigma 8, greatest alpha 0.35 * 0.5. The rectangle itself is covered by the next layer.
2. The refracted picture (13.3, in pixels, radius * scale), blurred with radius 3 = sigma 1, clipped **after** the blur: a hard edge.
3. Tint: `veil = trunc(8 + 190 * Density²)` (from almost nothing to almost solid); on a bright picture white with alpha `min(255, veil*1.25)`, otherwise black with alpha `veil`.
4. Glow: a line 5 wide, 1 inside, opacity 0.35, blur 6 = sigma 2, white gradient from the top left to the bottom right corner: alpha 0xB0 at 0, 0 at 0.3, 0 at 0.75, 0x80 at 1. Radius one less.
5. Rim: a line 1.5 wide, white gradient corner to corner: 0xF0 at 0, 0x40 at 0.35, 0x30 at 0.65, 0xC0 at 1. Light comes from the top left.
6. Items.

Bright = mean brightness of the captured picture > 0.6. **WHY** the glass is nearly clear, so the text follows the picture behind it rather than the Windows theme: text black on bright, white otherwise; each text has a halo of the opposite colour, blur 5 (sigma 5/3), no offset, opacity 0.9.

**[WPF]** blur "radius" R is a Gaussian with sigma R/3 (measured, section 21). A line along a rounded rectangle has its corner radius measured at the middle of the line.

### 15.7 Items: mouse and keyboard

- Hover: rounded field (radius 16, white alpha 0x38) fades in over 0.12 s, out over 0.25 s.
- Pressed: shrinks to 0.9 over 0.1 s around (50 %, 40 %) of the cell; back over 0.3 s with overshoot (ease out, `1 - f(1-t)`, `f(t) = t³ - 0.6 t sin(πt)`).
- Opens on **release** over the same item. Keyboard **[WPF]**: Tab and arrows move between items and stay inside the grid, Enter and Space open, Menu key and Shift+F10 open the menu.
- Opening: an opened folder starts to close; a widget ignores the same item again within the double click time (**WHY** a double click is one launch). Unless it is one of our folders, start the opening animation from the icon's rectangle. `ShellExecuteEx` with the item's folder as working directory, `SW_SHOWNORMAL`, `SEE_MASK_FLAG_NO_UI` 0x400 (**[WPF]** .NET sets it; without it Windows shows a message of its own besides ours) and, as it is called on a thread that ends right afterwards, `SEE_MASK_NOASYNC` 0x100. Failure: message box with the reason, title = file name, error icon; error 1223 (the user declined the UAC prompt) is silent.
- Dragging out: after the system's drag distance (4 px) with the left button held.
  - Widget: revoke the drop target during the drag and register it again after, **WHY** letting go over the widget must not "move" the item to where it already is.
  - Opened folder: every 30 ms check the cursor; once it has left the glass, fade the window to 0 within 120 ms (**WHY** get out of the way once the item leaves the panel: transparent pixels let the drop reach the desktop); after the drag close if it had left, otherwise it stays open. **[UNVERIFIED]** Windows lets the mouse through where the *picture* of a layered window is transparent; whether an opacity of 0 for the whole window does the same is not known. At the end of the fade show an empty picture, or set `WS_EX_TRANSPARENT`.

### 15.8 Menu

Right click or Menu key; the keys are for the item with the focus. The command `settings` opens it as well: at the cursor, on no item. Its look: background `#F2242428`, border 1 `#40FFFFFF`, radius 14, padding 5; rows: radius 9, padding 8,7,18,7, check mark column 22 wide with `✓`, highlighted `#30FFFFFF`, disabled opacity 0.4; 13 px, white text.

| Entry | Behaviour |
|---|---|
| `Widget on the desktop` | checked in a widget; enabled only if the folder lies directly on the desktop; switches (15.9) |
| `Show name` | checked if the title is shown; the menu stays open; `SetShowsName`, fit again; a widget also keeps on screen and refreshes its backdrop |
| `Open in Explorer` | `explorer.exe "<folder>"` |
| `Delete shortcut “<name>”` for `.lnk`/`.url`, `Delete “<name>”` otherwise | `#FFFF6961`, at most 260 wide with ellipsis; only if the menu was opened on an item |

Deleting: 8.13; then if the content changed and the panel is not closing: a widget reloads; an opened folder loads and fits again but keeps its window size (**WHY** the panel only gets smaller, so the picture of the screen that it has is enough).

A widget calls `SetForegroundWindow` on itself before its menu opens, **WHY** the menu closes on a click elsewhere only if its window was active.

### 15.9 Widget life

- `SyncWidgets(desktop)`: close those whose folder is gone, no longer ours or no longer a widget; reload or create the others; if there are any, refresh in 1.5 s.
- Reload only if the signature changed: large icons on, grid (sizes and the screen it holds for), icons on, `OfTiles`, `OfGlass`, title shown, backdrop, and path + last write time of every item. Then load, fit, keep on screen, refresh the backdrop.
- Backdrop: from the desktop capture at the widget's place. Refreshed after moving, reloading, the refresh timer, and when the mouse enters (low priority, not while moving or dragging; **WHY** icons under the widget may have moved since the last look).
- Moving: press the left button on a free part. Capture the desktop once and use it while moving, refresh the glass on every move; at the end keep on screen (snap), save `Position`, refresh from a new capture. A click without moving goes the same way.
- Pin (menu in an opened folder): save the position of the present window, show the widget, **then** `SetWidget(true)` (hides the icon, so only once the widget is there), refresh in 1.5 s (the folder's own icon is still in the first picture), close the panel.
- Unpin: forget the widget, `SetWidget(false)`, shrink into a 48x48 square in its own middle (Explorer decides where the icon comes back).

---

## 16. Opening animation

As in iOS: the icon grows into a card, and the card turns into the window as soon as there is one. The picture lies above everything, but clicks go through it and it never takes the focus.

Enabled = Windows animations on and `[Desktop] OpenAnimation` is not `0`. Started from the desktop (8.7) and from panels (15.7). One at a time: a new one closes the old. Nothing happens if the item has no picture.

### 16.1 Window

Layered, topmost, covers the working area of the icon's monitor, `WS_EX_TRANSPARENT` 0x20 | `WS_EX_TOOLWINDOW` | `WS_EX_NOACTIVATE`, not shown in the taskbar. It exists only for the animation.

With `UpdateLayeredWindow` a full-screen surface each frame is the most expensive picture of the program: update only the changed rectangle (`UpdateLayeredWindowIndirect`) or let the window follow the card. **[UNVERIFIED]**

### 16.2 Parts

Ground and sign of the item's tile as separate layers (10.4): the sign drawn alone at 256 px (with inset and squircle clip), the ground as a gradient, or none = glass. For glass: `Frosted(working area)` in the background (**WHY** takes a few frames, in which the card is hardly larger than the icon and has nothing to show yet) and `dimming = Dimming(Brightness(frosted))`, so that a white sign stands out from a white screen.

Start: icon rectangle shrunk by 4 % on each side. First target: the last place of this program's window from `[Windows]`, otherwise 18 % / 15 % from the left / top of the area, 64 % x 70 % of it.

### 16.3 Finding the window

Every window that comes to the front (event 3) or appears (0x8002) while it runs is noted; "runs" begins when the item is opened, not when its picture is loaded. **WHY** many are still hidden at that moment, so they are looked at again on every frame. The first one that is an app window counts:

- visible, its own root, not `WS_EX_TOOLWINDOW`, not of our process, not cloaked (`DWMWA_CLOAKED` 14);
- `DWMWA_EXTENDED_FRAME_BOUNDS` (9) at least 80x60, not minimised;
- class not one of `Progman`, `WorkerW`, `Shell_TrayWnd`, `Shell_SecondaryTrayWnd`, `XamlExplorerHostIslandWindow`, `ForegroundStaging`, `MultitaskingViewFrame`, `#32768`, `Windows.UI.Core.CoreWindow`.

Its visible frame becomes the target and is read again on every frame until the fading begins.

### 16.4 Motion

Spring, 8 parts a frame: `v += (f²*(target - x) - 2*d*f*v) * dt/8; x += v * dt/8`. Centre x, y, width and height each on their own spring. Without a window `f = 2π/0.46`, `d = 0.86`; with one `f = 2π/0.34`, `d = 1` (quicker once the window waits). Frame time at most 1/30 s.

Fading out (`leaving` from 0.001 by `dt/0.24`; closes at 1) starts when

- there is a window, `age > 0.22` and `|Δw|+|Δh|+|Δx|+|Δy| < 0.12 * (target width + height)`: the last stretch is covered while the card fades. The window's place is written to `[Windows]`; or
- `age > 2.4` s: some programs take longer or have none.

### 16.5 Picture

`grown = clamp01((width - icon width) / max(1, target width - icon width))`, `Ease(t) = t²(3-2t)`.

- Corner radius `min(height/2, icon width*0.27*(1-grown) + 9*grown + 26*sin(π*grown))`.
- All with opacity `1 - Ease(leaving)`.
- Ground: the gradient over the card. For glass: the frosted screen, which stays put while the card grows over it; dimming (16,16,20) with alpha `255*(start + (dimming-start)*grown)`, `start = Dimming(average backdrop of the item)`; veil with alpha `trunc(26 + 120*Density)`: (12,12,16) for dark glass, white otherwise; then a rim 1.2 wide, 0.6 inside, white alpha 0xE0 at 0, 0x40 at 0.35, 0x30 at 0.65, 0xB0 at 1, 45 degrees as in 10.5 (ends at 0.7071).
- Sign: grows along at first and then rests in the middle, as on a launch screen: `full = icon width / 0.92` (the picture includes the margin around the plate); size `full + (min(180, 0.5*min(target w, h)) - full) * Ease(min(1, grown*1.5))`; opacity `1 - Ease(min(1, leaving*2))`.

---

## 17. Settings window

An ordinary window: title `Wind-Ios`, 560x780, at least 480x480, centred on the screen, resizable, one at a time (opening again restores and activates it). Content scrolls; the bottom bar stays. All measures in 1/96 inch. Font as in the panel, 14 px.

Colours, by `AppsUseLightTheme` when it opens (light / dark): page `#F2F2F7`/`#000000`, card `#FFFFFF`/`#1C1C1E`, text `#000000`/`#FFFFFF`, faint `#6C6C70`/`#98989F`, rule `#1E000000`/`#22FFFFFF`, off `#E3E3E8`/`#39393D`, chosen `#D9D9E0`/`#48484C`. Accent `#0A84FF`, green `#34C759`, red `#FF453A`.

Column: margins 20,14,20,24, at most 620 wide.

1. `Settings`, 30 px bold, margins 4,0,0,12.
2. Stage: 132 high, radius 22, background = the middle of the desktop capture (at most 560x140 px, **WHY** the middle of the desktop is usually free of icons), scaled to fill. On it, centred, up to five samples (11.8) as tiles in the look being edited, 72x72, 9 apart on each side, drawn over an even backdrop of that picture's brightness.
3. `ICONS`: card with
   - switch `iOS icons`
   - four segments: `Default` (Light), `Dark` (Dark), `Liquid Glass` (Clear), `Tinted` (Tinted)
   - switch `Light variant`: only for Clear and Tinted
   - switch `Keep logo colors`: only for Clear
   - only for Tinted: `Color`, slider 0..360, small step 2, large 15, track = gradient `#FF3B30` 0, `#FFD60A` 0.167, `#34C759` 0.333, `#32D7E0` 0.5, `#0A5CFF` 0.667, `#E040FB` 0.833, `#FF3B30` 1; `Saturation`, slider 0..1, steps 0.02 / 0.1
   - note: `Windows asks for administrator rights for shortcuts of all users. The former icons are kept and come back when you turn this off.`
4. `LIQUID GLASS`: slider 0..1, steps 0.02 / 0.1 (accessible name `Glass density`), below it left `Clear`, right `Solid`; note: `Changes open folders, widgets, folder icons and Liquid Glass icons.`
5. `DESKTOP`: switches `Large icons without names`, `Animation when apps open`, `Now Playing widget`, and while that is on `Cover colors on the widget`, and the button `Fix blurry icons` (32); notes: `If all icons look blurry, Explorer is stuck with small pictures. This restarts it; open folder windows may close.`, `Now Playing shows the song from Spotify, a browser or any other player, with its cover and buttons. Drag it anywhere on the desktop.`
6. `FOLDERS`: for each iOS folder on the desktop its name (semibold), switches `Widget on the desktop`, `Show name`; then the button `New iOS folder`.
7. `APP`: switch `Start with Windows`, red button `Uninstall…`; note: `Without this, widgets, large icons and new tiles do not come back after a restart until the program is running.`

Bottom bar (card colour, padding 20,12): status text (13 px, faint, wraps), button `Apply` (white on accent, semibold, padding 22,9).

Controls: headings 13 px faint, margins 16,22,16,7; notes 12 px, margins 16,7,16,0; cards radius 18, padding 16,4; rules 1 px. Switch: row at least 44 high (38 in folders), label left, 50x28 track radius 14, knob 24 with margin 2, moves 22 in 0.22 s (cubic ease out), green fades in 0.2 s, soft shadow under the knob. Segments: radius 10, chosen colour, hover = rule colour. Slider: height 34, track 8 radius 4, white knob 24 with a 1 px border `#20000000` and a soft shadow. Buttons: radius 14, hover opacity 0.8, pressed 0.55, disabled 0.35. Disabled switches 0.4.

Further measures. Focus ring: 2 wide; around the track of a switch with 1 between (radius 17), around the whole slider (radius 17), around segment and button (their own radius); the space for it is always kept. Segments: four equal columns, margin 8 above and below, padding 4,6. Slider labels: `Color` 10 above, `Saturation` 6 above, its slider 6 below; card of the glass slider: margin 8 above and below; `Clear` and `Solid` 12 px faint. Shadow of the switch's knob: blur 5 (sigma 5/3), distance 1, opacity 0.25; of the slider's: blur 6, 1, 0.3; direction as in 15.6. Folders: name 12 above, with ellipsis, a rule after each folder, 6 above it. `New iOS folder` (accent) and `Uninstall…` (red): left aligned, padding 0,10, no ground. Status: 16 to the button.

Keyboard and accessibility **[WPF]** (free there, must be made here): Tab through all controls, a 2 px accent ring on the focused one, Space switches, Space or Enter presses buttons, arrows / PageUp / PageDown / Home / End move sliders by the steps above, a click on the track jumps there. Names and states must be readable by screen readers (UI Automation or MSAA). This is real work with self-drawn controls; plan it.

### Behaviour

- On opening and on every activation, unless work is going on: read what is in force (something may have been switched from the desktop menu). An unapplied look stays as chosen.
- The look (segments, `Light variant`, `Keep logo colors`, sliders) is a draft: only the preview changes until `Apply`. Hue is rounded to a whole number, the others to 2 places.
- `Apply` is enabled if the draft differs in `OfTiles` or `OfGlass`, or if nothing differs but `SharedIsOutdated`; never during work.
- Everything else acts at once.

Status text when no work goes on: changed and icons on: `The look has been changed but not applied yet.`; changed and off: `The icons change once you turn on “iOS icons”.`; unchanged but shared outdated: `Shared shortcuts and the marks on icons still have their former look. “Apply” updates them and needs administrator rights.`; else empty.

Slow work (apply, iOS icons, large icons): the three controls are disabled, the status says what goes on, afterwards everything is read again and the result shown. A second one meanwhile is refused and its switch springs back. The window cannot be closed meanwhile, **WHY** the work reports back to it.

| Work | While | Done | Refused |
|---|---|---|---|
| apply | `Redrawing icons…` | `Done.` | `Done, but shared shortcuts are as before: the rights were not granted.` |
| iOS icons | `Redrawing icons, Explorer will restart…` | `Done.` | `Nothing has changed: administrator rights were not granted.` |
| large icons | (empty) | `Done.` | |

If another switch is at work already, started from the desktop menu, nothing happens: the switch springs back and no result is shown. (The C# version claimed missing rights.)

- `New iOS folder`: minimise the window (the name is typed on the desktop), then as `new`.
- Folder switches: `SetWidget` / `SetShowsName`, then `SyncWidgets`.
- `Animation when apps open`: writes `0` or removes the key. `Start with Windows`: writes or removes the autostart value.

---

## 18. Known defects: do not port

### 18.1 Endless repaint after an Explorer restart (the reason for the rewrite)

When iOS icons were switched **from the settings window** (UAC prompt, background work, Explorer restart), GDI objects grew by about 1300 a second from the moment Explorer was shut down until its old process was gone, again when the new one came, and then for ever: 7387 objects and 15.6 GB private memory a minute later; in earlier runs the limit of 10,000 objects and an out-of-memory error, once a hung UI thread that froze Explorer's desktop. The UI thread got `WM_PAINT` again and again. The new widget was in the right place with the right owner but completely transparent. **The root cause lies in WPF's hardware path for layered windows, which the rewrite does not have; the exact trigger is not known (24.3).** Not reproduced: with widget and settings window when Explorer was restarted from outside or from inside without a UAC prompt; without the settings window and without a UAC prompt. Never tested: a UAC prompt with the settings window closed. What is left as the difference is the UAC prompt (secure desktop) shortly before, with the settings window open during it.

Requirements:

- Layered windows are fed by `UpdateLayeredWindow` only and draw nothing in `WM_PAINT`. `WM_PAINT` must always validate (`BeginPaint`/`EndPaint` or `DefWindowProc`), also when drawing fails, also in the settings window.
- No drawing loop is driven by failure: a failed update is dropped until the next real event.
- Every DC, bitmap, region and icon is owned by a type that frees it. One surface for each window, reused.
- Widgets survive or are recreated after `TaskbarCreated`; losing the owner must not start any work of its own.
- Test exactly the failing sequence: settings window open, UAC prompt, both directions, slow Explorer exit, settings window minimised; and once more with the settings window closed (switched from the desktop menu).

### 18.2 Labels come back

With large icons Explorer drops `FWF_HIDEFILENAMES` about 90 ms after the context menu of the **empty desktop background** opens (right click or `WM_CONTEXTMENU` to `SHELLDLL_DefView`): names appear under all icons and the spacing is Explorer's own (80x127). A right click on an icon does not do it. The C# program put its flags back only at start and after an Explorer restart; `Remember` just returned, because the labels were not hidden.

Seen in the registry at that time: `HKCU\Software\Microsoft\Windows\Shell\Bags\1\Desktop`: `FFlags` 0x40220220, `Mode` 1, `LogicalViewMode` 3, `IconSize` 0x48.

**Solved** in 8.3: names are hidden by the style of the list, which Explorer leaves alone, and `FWF_HIDEFILENAMES` is never set. Nothing has to be repaired afterwards, and no menu has to be listened for.

### 18.3 Found while writing this document

- INI values are read with a buffer of 260 characters. The address of a `.url` goes through it, so one with more than 259 characters would be cut, and the `.lnk` that replaces the shortcut would open a wrong address. Read with a growing buffer.
- If the administrator prompt is answered with **another** account, the elevated child has that account's `%LOCALAPPDATA%` and identity: wrong style, and the wrong user gets the right to redraw. Pass the installation folder and the user's SID along, or accept the limit knowingly. A path given to an elevated process must be treated as data only.
- The picture cache of the panel was never emptied. With a target of 20 MB keep pictures only while a panel or widget shows them.
- `SharedIsOutdated` reads all public shortcuts on the UI thread whenever the preview is refreshed without a change. Ask once for each activation or finished work.
- `RestartDesktop` read the layout without catching a shell failure. If the desktop cannot be read, go on without a kept layout.
- "Nothing was changed: no rights" is also shown when another switch was still running.
- `backdrops.txt` only grows. Harmless; may be cut to existing items when written.

---

## 19. What goes: only there because of WPF or net48

- The pool of `RenderTargetBitmap` canvases and the weak tables for halves and analyses (**WHY** they existed: WPF gives back the graphics objects of a canvas only when memory is collected, and Windows allows a program 10,000 of them). The rule behind it stays: drawing must not pile up GDI objects.
- `GC.Collect`, shutting down a dispatcher for each worker thread, keeping delegates, watcher and listener in fields against garbage collection. (Callbacks and hooks still need state that outlives them.)
- `Panel.Warm`: loading icons, markup and code ahead of time so that the first opening starts at once.
- The check for two rendering events in one frame; dispatcher priorities (needed order: the drop first, the refresh on mouse enter last).
- Revoking WPF's own drop target before registering ours; `BitmapCache`; layout rounding switches; loading data before the markup.
- `AllowsTransparency`, `HwndSource`, the module id in the icon hash.
- The .NET SDK in the README's build steps, `dotnet build`, `test.ps1` loading the exe by reflection.
- Parallel refraction: measure first, one thread is probably enough for a panel. **[UNVERIFIED]**

---

## 20. Acceptance criteria

### 20.1 The self-checks of `test.ps1`

They ran in a temporary folder with the installation folder redirected, and changed nothing on the real desktop. `test.ps1` calls the C# code by reflection and cannot test a Rust exe. Port each one. (U) = unit test on pure code, (F) = needs files and the shell but only a temporary folder, (D) = reads the real desktop, changes nothing.

The Rust code needs one switch for the tests: installation folder and desktop folder as parameters of the library code, not as globals and not as a public command.

| # | Kind | Check | Expected |
|---|---|---|---|
| 1 | F | a plain folder | is not ours |
| 2 | F | after `Update` | is ours |
| 3 | F | `Update` again without a change | same `.icon-*.ico` name (otherwise the watcher loops) |
| 4 | F | copy `notepad.exe`, `regedit.exe` in, `Update` | exactly one icon file, with a new name |
| 5 | F | `Items` | 2: service files are not listed |
| 6 | F | widths of the frames of that ICO, decoded with WIC | `16,24,32,48,64,72,96,128,256` |
| 7 | F | defaults of a new folder, large icons off | shows its name, is no widget, has no position |
| 8 | F | name off, widget on, position (-120.5, 40), add a file, `Update` | all three survive, x = -120.5 |
| 9 | F | the folder of a widget | attributes Hidden and System |
| 10 | F | its name as the shell shows it | one U+00A0 |
| 11 | F | name on, widget off | neither Hidden nor System |
| 12 | F | its name as the shell shows it | the folder's real name |
| 13 | F | `desktop-layout.txt` with `48 75 100` exists | a name switched on (`ShowName=1`) stays shown |
| 14 | F | the same without a `ShowName` line | the name is hidden |
| 15 | F | the layout file removed | the name is shown |
| 16 | D | read the desktop layout | icon size > 0, at least one item |
| 17 | D | `Format(Parse(Format(layout)))` | the same lines |
| 18 | D | `Spread(layout, virtual screen width)` | no two items share a place |
| 19 | D | the same | every item has x >= 0 and x + size <= screen width |
| 20 | U | `empty.ico` read at 48x48 | 48 wide, alpha at (24,24) at most 1 |
| 21 | U | `Dimming` at 0, 0.05 .. 1 | 0 at 0; above 0.5 at 1; each step between 0 and 0.07 |
| 22 | U | the source of `regedit.exe`, scaled to 19 %, against itself | `Difference` < 12 |
| 23 | U | the source of `regedit.exe` against `notepad.exe` | > 30 |
| 24 | U | 150 comparisons | fewer than 50 new GDI objects (`GetGuiResources`) |
| 25 | F | `Apply` on a test desktop with `a.lnk` (target notepad, arguments `/p x`, icon `regedit.exe,0`), store other than the program's own | the icon of `a.lnk` is `<store>\*.ico,0` |
| 26 | F | the same with `b.url` to `https://example.com/` | `b.lnk` opens `https://example.com/`, `b.url` is gone |
| 27 | F | rename `a.lnk` to `c.lnk`, `Restore` | icon `C:\Windows\regedit.exe,0`, target and arguments as before |
| 28 | F | the same | `b.url` byte for byte as before, no `b.lnk`, the store is empty |
| 29 | U | drag a column up (below) | the column stays a column, the bystander stays |
| 30 | D | a widget let go over that column at (250, 640), icons of 29 as the grid | covers at least 6 cells, none with an icon |
| 31 | D | the same | its first item lies in the grid of the icons: less than 1 px off |
| 32 | U | an icon dropped where the widget lies | does not go under it |
| 33 | F | menu of a widget and of an opened folder, not on an item (run for both) | the delete entry is hidden |
| 34 | F | menu on an item | the entry is shown and contains its name |
| 35 | F | delete through the menu | the file is gone from the folder and the item from the panel |
| 36 | F | afterwards | the others stay |
| 37 | F | the recycle bin | holds the 2 deleted ones (the test then removes only those) |
| 38 | U | `Refract`, ramp 200x120 (each byte of a pixel = x), pane (8, 8, 184, 104), radius 32, row 60, channel 0 | x=100 gives 100 |
| 39 | U | the same | x=9 gives more than 30, x=190 less than 169 |
| 40 | U | the same | x=3 gives 3 (outside the pane) |
| 41 | U | on the ramp a square of 255 at (80,40) 20x20, `Erase` it | (90, 50) within 1 of 90 |
| 42 | U | `Erase` (-30, 90, 60, 60) | does not fail |

Data of 29: icon size 72, steps 100x100. Before: ten chosen items at (314, 402), (314, 502) .. (314, 1302) and a bystander at (14, 1202). What Explorer had made of it: (314, 302), (314, 402), then (714, 802), (814, 802) .. (1414, 802), and the bystander at (1014, 802). `Outcome(before, after, chosen, -8, -93)` must give, in this order: `14,1202 314,302 314,402 314,502 314,602 314,702 314,802 314,902 314,1002 314,1102 314,1202`.

This needs a virtual screen at least 1202 + 72 high; pass the screen size in instead of reading it.

Criterion 42 was a "must not throw" line, not an assertion; the script has 41 assertions.

### 20.2 Further criteria from the measured faults and the goals

| # | Check | Expected |
|---|---|---|
| 43 | idle for 10 minutes with one widget, large icons, Clear look | under 20 MB private memory; no CPU time except at the minute timer |
| 44 | the sequence of 18.1, both directions, repeated | GDI and USER objects return to the level before within 5 s after the widgets are back |
| 45 | `WM_PAINT` for each window after an Explorer restart | a handful, not a stream |
| 46 | right click on the empty desktop with large icons | labels stay hidden, steps stay 100x100, no icon moves |
| 47 | start with the files of an existing C# installation (settings, layouts, stores) whose notes start with `6 ` (older `5 ` ones are redrawn) | nothing is redrawn except folder icons once; no administrator prompt |
| 48 | `install` over a running C# version | it quits, the exe is replaced, autostart stays as chosen |
| 49 | `uninstall` | folders visible with names, icons as before, layout back, no key of 4.1 left |
| 50 | `open <folder>` with the resident running | the client ends without loading COM or Direct2D |
| 51 | iOS icons off and on with large icons and `.url` files on the desktop; once more with the child process ended half way | every icon, the replaced ones too, is where it was |
| 52 | "no" at the administrator prompt; a change of the wallpaper while it is open | no widget while it is open, all of them afterwards |
| 53 | Explorer ended from outside (Task Manager) with a widget | one widget after the restart, no orphan, cells closed only under it |
| 54 | `install` while a child process is at work | the exe is replaced |

43 to 54 need a real or a test machine and the user's consent: they restart Explorer or change the desktop.

---

## 21. Reference numbers

From the C# build. The formulas of this document were typed in again from the text and give the same values for `Dimming`, `HSL`, `Squircle`, `Refract` and check 29.

`Dimming(0, 0.05 .. 1)`: 0 0 0 0 0 0.0070 0.0266 0.0572 0.0969 0.1438 0.1962 0.2522 0.3100 0.3678 0.4238 0.4762 0.5231 0.5628 0.5934 0.6130 0.6200

`HSL(h, 0.7, l)` for l = 0.5 / 0.66 / 0.7:

| h | 0.5 | 0.66 | 0.7 |
|---|---|---|---|
| 0 | D92626 | E56C6C | E87D7D |
| 60 | D9D926 | E5E56C | E8E87D |
| 210 | 2680D9 | 6CA8E5 | 7DB2E8 |
| 300 | D926D9 | E56CE5 | E87DE8 |

`Squircle` of (0,0,100,100), points 0..3: (100, 50) (99.9878, 63.0646) (99.9512, 67.2347) (99.8903, 70.2611)

`Refract`, data of check 38, row 60, x = 6 .. 42:

```text
B: 6 7 55 49 45 42 40 38 36 35 34 33 32 32 31 31 31 31 31 31 31 31 31 32 32 33 33 34 34 35 36 37 38 39 40 41 42
G: 6 7 60 53 49 45 43 41 39 37 36 35 34 33 33 32 32 32 32 31 31 32 32 32 32 33 33 34 34 35 36 37 38 39 40 41 42
R: 6 7 66 58 53 49 46 43 41 40 38 37 36 35 34 33 33 33 32 32 32 32 32 32 33 33 33 34 35 35 36 37 38 39 40 41 42
```

WPF blur of a hard edge at 100, alpha at pixels 97 .. 102: radius 3: `254 240 178 77 15 1`; radius 6: `229 198 153 102 57 26`; radius 24: `159 146 134 121 109 96`. This is a Gaussian with sigma = radius / 3.

WPF shadow of 15.6 (box 40..140): alpha left of the box at 26 .. 39: `1 1 2 2 3 4 5 6 7 9 10 12 14 16`; right of it at 140 .. 151: `25 23 21 18 16 14 12 10 9 7 6 5`.

`Difference`: regedit at 19 % against itself 10.46; regedit against notepad 60.93 (depends a little on the Windows build).

---

## 22. All texts

Typographic quotes “”, the ellipsis `…`, the check mark `✓` and the no-break space are part of the texts. `\n` = line break. All message boxes have the title `Wind-Ios`, except the error for an item that cannot be opened (title = its file name).

| Where | Text |
|---|---|
| start without arguments (OK/Cancel) | `Install Wind-Ios?\n\nThe desktop menu gets the entry “New iOS folder”, and the program starts with Windows to keep folder icons up to date.` |
| install, copy failed (error) | `The program could not be replaced: ` + reason |
| uninstall (OK/Cancel) | `Uninstall Wind-Ios? Your folders and everything in them stay where they are.` |
| uninstall, rights refused | `Without administrator rights the shared shortcuts and the arrows stay changed. To restore them, install Wind-Ios again and turn off “iOS icons”.` |
| uninstall, a folder failed | `The folder “{name}” could not be given back its normal look: {reason}\n\nIt is on the desktop, but it may be hidden.` |
| Explorer: folder verbs | `Open iOS folder`, `iOS folder settings` |
| Explorer: desktop menu | `New iOS folder`, `iOS icons`, `Large icons without names`, `Wind-Ios settings`; prefix `✓ ` |
| new folder | `Folder`, `Folder 2`, ... |
| panel, empty | `This folder is empty. Drag shortcuts onto its icon on the desktop.` |
| widget, empty | `This folder is empty. Drag shortcuts or files here.` |
| player | `Not Playing`; menu `Small`, `Medium`, `Large`, `Cover colors`, `Remove widget` |
| panel menu | `Widget on the desktop`, `Show name`, `Open in Explorer`, `Delete shortcut “{name}”`, `Delete “{name}”` |
| settings: headings | `Settings`, `ICONS`, `LIQUID GLASS`, `DESKTOP`, `FOLDERS`, `APP` |
| settings: icons | `iOS icons`, `Default`, `Dark`, `Liquid Glass`, `Tinted`, `Light variant`, `Keep logo colors`, `Color`, `Saturation` |
| settings: glass | `Glass density` (accessible name), `Clear`, `Solid` |
| settings: desktop, folders, program | `Large icons without names`, `Animation when apps open`, `Now Playing widget`, `Cover colors on the widget`, `Widget on the desktop`, `Show name`, `New iOS folder`, `Start with Windows`, `Uninstall…`, `Apply` |
| settings: notes and status | section 17 |

Error reasons were the texts of Windows in the user's language (`FormatMessage` gives the same).

## 23. README

For users: the list of features, what the program changes in the system, the known limits, how to build it, and which file does what.

## 24. Decisions made after this specification (they win over the sections above, which already follow them)

The last C# version learned some things that belong here. Its commands `recover` and `restart-desktop`, by which a new process takes over from a failing one, are a remedy for WPF and are not ported.

1. **Names under large icons (replaces 18.2).** Proven in shell32.dll: when Explorer builds the menu of the empty desktop it tests the folder flag FWF_HIDEFILENAMES and switches it off, and the spacing goes back to its default with it. It leaves the style of the list alone. So never set FWF_HIDEFILENAMES. In this order: `SetCurrentFolderFlags(FWF_HIDEFILENAMES | FWF_SNAPTOGRID, snap ? FWF_SNAPTOGRID : 0)` (the saved flag must be cleared), `SetViewModeAndIconSize`, then on the desktop's SysListView32 `LVM_SETEXTENDEDLISTVIEWSTYLE (0x1036, mask 0x20000 LVS_EX_HIDELABELS, value 0x20000 or 0)`, then `LVM_SETICONSPACING (0x1035)`. "Names hidden" is read from `LVM_GETEXTENDEDLISTVIEWSTYLE (0x1037) & 0x20000`. Verified on the live desktop: three requests for the menu, names stay hidden, 100x100 stays, no icon moves. Explorer does not save this style: after it starts anew the names are visible until the program has set it again.
2. **Right mouse button.** Only the primary button (GetSystemMetrics(SM_SWAPBUTTON)) starts a watched drag. A right click must not touch the selection: Explorer builds its menu for the chosen icons, and without a selection the menu lacks Cut, Copy, Rename, Delete and the rest. Placing icons after a drop uses SVSI_SELECT | SVSI_POSITIONITEM (0x81) for the same reason.
3. **Runaway repainting (18.1).** It is inside WPF's hardware path for layered windows; the exact trigger was not found. It is NOT the administrator prompt alone and NOT an Explorer restart alone. The rewrite has no such path. Still keep: widgets are closed before all icons are switched and come back afterwards; no window of ours is owned by Progman while Explorer is being closed by us; widgets outlive a Progman that dies (their owner does not take them along), so they have to be noticed as orphans and made anew.
4. **Icon places while shortcuts are replaced (.url to .lnk and back).** Explorer drops the new files wherever there is room. The remembered layout file is already right (Exchange renames the entry and keeps x, y). Therefore: remember the layout BEFORE a switch begins; do not write the layout file while a replacement is pending (flag "exchanged"); afterwards place all icons from the file (LargeIcons.Restore), which also gives Arrangement its new idea of "known"; clear the flag only then. An interrupted switch must not end with wrong places being remembered as right: this happened (19 icons).
5. **Switching must be uninterruptible or resumable.** Turning off is finished at the next start if the mark "on" is gone but tiles are left (FinishTurningOff). Turning on and restyling are repeated by the next refresh. Refresh and TurnOff exclude each other from the question "is it on" to the end.
6. **Drop of dragged icons:** no glide. They must be in their cells at once: selection, origin and pidls are asked for while the button is still held, the release is noticed within 1-2 ms, icons are placed immediately and checked for six more frames.
7. **Widget grid:** with large icons on, a widget covers whole cells of the desktop grid, its items continue the grid, it snaps to the nearest cells free of icons and other widgets, and icons are never put under it.
8. **Menu of an item inside a folder or widget:** "Delete shortcut “Name”" for .lnk/.url, "Delete “Name”" otherwise, red, last, only when the menu was opened on an item; into the recycle bin without a question (SHFileOperation, FOF_SILENT|NOCONFIRMATION|ALLOWUNDO|WANTNUKEWARNING); the panel or widget shows the change at once.
9. Never synthesise keys or mouse input, in the program or in tests.

## 25. Switching fast (wins over the sections above)

1. **A new Explorer** has its list window after a third of a second and all icons after half a second, but `IShellWindows::FindWindowSW` finds the desktop only after about ten seconds. Until then only messages to the list work: LVM_SETEXTENDEDLISTVIEWSTYLE, LVM_SETICONSPACING, LVM_GETITEMCOUNT, SetWindowTheme. So first names, grid and widgets by messages (`Desk::dress`), then, when it can be asked, a look at everything that changes nothing if all is as it should be.
2. **Explorer's own list of places**, `HKCU\Software\Microsoft\Windows\Shell\Bags\1\Desktop\IconLayouts`: it is written when Explorer ends and read when it starts. Icons go by their file names there, so replaced .url and .lnk lay anywhere. Between the end and the start `bags.rs` writes the present names and places. `FFlags` in the same key must be without FWF_HIDEFILENAMES (0x20000), or the cells have another height and all icons move closer together. Format: 24 bytes (version 3, 1, 1, 1 from byte 16), u64 count and names (u64 length, UTF-16 with a zero, `file>` + `\\` for folders or a blank + `|` for the public desktop or a blank), u64 count of grids, each 44 bytes (columns at 32, rows at 36), u64 count and spots (f32 column, f32 row, u16 name). Column and row are pixels by the spacing Explorer starts with: `x = 80 * column + 4, y = 127 * row` for icons of 72.
3. **Tiles** are drawn on up to eight threads, and before the user has answered the administrator prompt; nothing is changed before that. While another thread loads the same picture the shell answers E_PENDING: ask again.

## 26. One icon dropped on another makes a folder

1. **Explorer must not get the drop.** It would open the target with what is dropped: a shortcut on a shortcut starts the program. So while the button is down the question that watches the drag (`Shared::watch`) tells which icon the mouse is over, and a window of ours with an `IDropTarget` lies on that icon from the first moment. It is owned by the desktop window, and no pixel of it is wholly transparent, or Windows would look through it. `Drop` answers DROPEFFECT_NONE: after "moved" Explorer deletes the files itself. It answers at once, the work comes later.
2. **When:** the target is a file, whatever kind it is, and files or plain folders are held: a document, an archive or a folder dropped on a program goes into a new iOS folder with it instead of being opened with it. An iOS folder that is held does not go into another and flies back. The recycle bin and anything with Ctrl or Alt stay with Explorer. Plain folders inside iOS folders have tiles like those on the desktop. With small icons, too.
3. **The end of a drag** is noticed by us before OLE calls `Drop`, so the window stays for 0.4 s after the mouse has left. A drop counts only on the icon itself.
4. **The folder** is made hidden (hidden + system, as for widgets), filled, drawn, and only then shown, as Explorer first puts new things anywhere. It then goes to the place of the target, on the screen and in the grid. One that is ours, hidden and no widget was left by a program that ended half way: `update_all` shows it.
5. **Moving:** `SHFileOperation(FO_MOVE)` with FOF_ALLOWUNDO | FOF_RENAMEONCOLLISION | FOF_NOCONFIRMATION. Files of the public desktop go first, as they need an administrator: if that is refused nothing else is moved, and an empty folder is deleted again. All under the lock of 6.7.
6. **A shortcut of all users that has come to the user** (by this or by hand) still shows a tile of the shared store, and only there its former icon is written down. The next refresh puts that back and gives it a tile of the user's own; otherwise switching off would leave it with a tile.
7. **Look:** see 27.
8. `IFolderView::GetItemPosition` does not find items of the public desktop by an id made from their path, only by the id from the view.

## 27. Motion on the desktop, and folders with one thing left

Measured on Windows 11 26H2 at 179 Hz with a live wallpaper.

1. **Hiding an icon of Explorer** (`veil.rs`): `SetWindowRgn` on the SysListView32 of the desktop, from our process, with a hole where the icon is. Takes 0.7 ms, and the wallpaper behind goes on moving, as the list is a layered window over it. A picture of the wallpaper under an icon always shows while the wallpaper moves, so there is none. What is new and not in its place yet is hidden by a region of only the known cells. **What is uncovered is drawn only 0.2 to 0.3 s later**, whatever is invalidated; between WM_SETREDRAW off and on around the change it is there within 5 ms, and the other icons do not blink. The region outlives us: it is taken off at the start, at the end, and by `Drop` whatever happens in between.
2. **Pictures of icons:** `PrintWindow(SHELLDLL_DefView, flags 0)` gives them with their transparency, all at once in 25 ms. With PW_RENDERFULLCONTENT everything is opaque.
3. **A click is no drag.** At every press on an icon the list sends capture start, end and start again within a millisecond, with the button down; when it is let go comes one more end, with the button up. A drag is an end with the button down after the mouse has moved by SM_CXDRAG. What is needed for flying is made ready at the press, but nothing may be shown before that: a window over the desktop takes the second click of a double click from Explorer (this happened: nothing opened any more).
   **While icons are held** a window of ours with an opacity of 1/255 covers the desktop, under the widgets: Explorer does not learn of the drag and draws no pale picture at the mouse. It steps aside for whatever sees to a drop by itself (recycle bin, Ctrl or Alt). Windows put to HWND_BOTTOM lie the lower the later that was done, so the window over an icon comes first and the cover once more after it. It is closed only after its `Drop`: we notice the button before OLE tells us.
4. **Flying** (`flight.rs`): a window for each icon, up to 16 (0.3 ms a frame each), otherwise and with small icons Explorer draws them as ever. It stays exactly on the mouse, 12 % larger; what it lags behind at the beginning goes within 0.2 s. It lands with the speed of the mouse on a spring of 0.4 s and a damping of 0.86. The desktop has the icon in its cell from the moment of the drop, hidden. Then that is shown and ours cloaked (DWMWA_CLOAK) in the same frame of the screen: `DwmFlush`, change the list, cloak, all on the thread of the veil (`Veil::together`). Measured frame by frame: the brightness does not change at all. With ours three frames longer it is 25 % brighter meanwhile, glass on glass, which the user sees as blinking. The same way round at the beginning.
5. **Over an icon** nothing is to be seen for 0.08 s, but a drop counts at once. Then the glass grows 11 % beyond the icon, a folder grows as a whole. What is dropped flies to its place among the first nine (`folder::slots`) while the files are moved, what has arrived is from then on drawn by the folder itself (`Flight::give`; a window over the same icon in the finished folder is glass on glass), and the finished icon is mixed in pixel by pixel. A folder that dissolves begins the same way round with its own icon; fading one in and the other out lets the wallpaper through half way. Explorer loads an icon only when it has to draw it, so it gets to draw a few single pixels of it under solid parts of our picture, and that stays until they are right (`Desk::until_drawn`). Whole rows of pixels shine through the glass.
6. **Out of a panel or widget** it flies as well; the opened folder goes back into its icon as soon as the mouse has left it. On the free desktop we move the file ourselves, to the cell nearest to where it was let go.
7. **A widget** is seized by everything but the pictures and names in it. When it is let go it slides into its cells. **A new folder** from the menu appears in the free cell nearest to where the menu was opened.
8. **No blue.** A chosen icon is tinted while the list believes it has the focus. WM_KILLFOCUS is sent, not posted, and not by the thread for questions, which may be watching a drag: right before pictures of icons are taken and at every change of the veil. Opening a folder leaves nothing chosen, or its icon would flash when the panel closes.
9. **The same picture:** `IShellItemImageFactory::GetImage` for the .ico file with SIIGBF_ICONONLY gives what Explorer draws, to 1 of 255; read and scaled by ourselves it differs by up to 124 at the edges, and one taking the place of the other is seen.
10. **A live wallpaper is a little different at every look.** Measuring all icons at every small change (6.3) gave some of them another shade each time, which is seen as blinking anywhere on the desktop. So a refresh of named items measures only what was never measured; the look at everything (6.4) counts 1.3 steps for an icon that has moved and 2.6 for one that has not. backdrops.txt therefore has the place of the icon as a third part, `path|2 4 6 8|14 102` (replaces 3.5, 13.1). Something new takes over the measurement of what it comes from.
    **One picture cannot be changed under its name.** SHCNE_UPDATEITEM, SHUpdateImage and SHCNE_UPDATEIMAGE do nothing for it; SHCNE_ASSOCCHANGED does, and for 0.12 s all icons of the desktop are blank sheets. So shortcuts and plain folders of the user always get a file of a new name when only the wallpaper is another, however many they are, and what cannot be renamed (shortcuts of all users, file types, the recycle bin) follows the wallpaper only when the style is changed (replaces "at most 12" in 11.3).
    **Explorer hears of files** 1 to 2 s late by itself, and at once by SHChangeNotify with SHCNF_FLUSHNOWAIT (SHCNE_MKDIR, RMDIR, CREATE, DELETE). It draws the icon of a new item first as that of any folder or file, for 20 to 70 ms. `examples/demo.rs` writes down what is to be seen in a cell while a folder is made and dissolved, without a mouse.
    **Finished at once.** Shortcuts that come into a folder stand over another part of the wallpaper, so their tiles are drawn anew and with them the icon of the folder. That happens before the folder is shown (`tiles::apply_in`); left to the next child it changes half a second later, which is seen as blinking.
    **Explorer answers before it paints.** After WM_SETREDRAW the list is still to be painted, which happens 1 to 20 ms later (50 when it is asked for pictures at the same time). A window of ours that went right after the answer left a hole, now and then. `UpdateWindow` from our process waits for the painting, so ours go after that; those that come do so at once, as the hole is there with the region. Every change draws all icons, so none is told twice, least of all right after a hand-over. While Explorer hears of files that come and go it answers nothing for 0.2 s: WM_NULL comes before the change, a folder that dissolves touches no file before its picture is on the screen and stands still until then, and begins only when what was taken out has landed.
11. **One thing left:** a folder of ours that once held two (`Filled=1` in its desktop.ini) and now holds one or nothing dissolves as soon as it is neither open nor anything held: the thing takes its place, with a number if there is one of that name. Not widgets, and not if there are hidden files of the user in it.

## 28. A widget between two sizes

1. **Making room.** While something is held over a widget for 0.12 s and would not fit into the rows and columns it has, the widget grows to the size it will have with it (15.2, 15.3), and shrinks again when that leaves. The drop target of the window passes everything on to that of the folder (8.13) and tells how many files are held (`widget::told_target`); those that are in the folder already do not count, nor what the folder does not take.
2. **After the drop** the room stays until the things are in the folder, at most 2.5 s, and the contents are looked at every 60 ms instead of after the next child process. Then the others move aside to their new cells and the new one appears in its own. The same happens at every other change of the contents: what is taken out or deleted makes the widget shorter.
3. **The window** reaches over both sizes from the first to the last frame, with one picture of what is behind (while something is held the thread for questions to Explorer watches the drag and answers nobody, so another one takes it); glass, cells and name go from one plan to the other on one spring (0.42 s, damping 0.86; `frames::Former`, `Plan::within`). At the end it is cut to its true size without a visible change. Meanwhile the mouse does nothing in it.
4. **Icons in the way.** A widget that gets another size stays where it is. At the edge of the screen or beside another widget it moves by as many cells as it has to; if the larger one would not cover the present one, there is no preview. While something is only held, icons under the larger size are covered. After the drop they go to the nearest free cells (`Desk::make_room`), up to 16 of them flying (27). A widget that is put down by the user or comes back still looks for a place without icons (15.4).

## 29. The order in a folder

1. **Where it is kept:** `Order=|name|name|` in the section `IosFolder` of desktop.ini, small letters, `.url` written as `.lnk` (tiles make one of the other). What is not in it comes last, sorted by name (replaces the sorting in 10.6 and 15.2). Drawing the icon of a folder writes the present order down, so a folder that had none keeps what is seen and everything new goes to the end. A folder made of several things has them in the order in which they were given: the one that lay there first.
2. **A place for what is held.** Over a widget the others make room for it at the cell nearest to the mouse, over its own panel or widget for one of its own items as well (`Panel::arrange`); 28 is the case in which a row is missing. There are no holes: behind the last item it goes to the end.
3. **Let go**, the icon flies to that cell, the order is written down, and the panel draws the item in the moment the flying picture goes. A cancelled drag changes nothing.

## 30. The Now Playing widget

1. **What is playing** comes from the media controls of Windows (`GlobalSystemMediaTransportControlsSessionManager`); no account and no network. A thread of its own listens and asks (`media.rs`), as a player that hangs may keep it waiting; it lives as long as the widget. Shown is the player that plays, among several the one Windows calls current, and if none plays the one shown last. Players tell of one change in several steps, and of the cover after the title: steps within 50 ms count as one, and for 1.2 s a missing title or cover leaves the former one. They tell the place in the song only now and then (Spotify every 4.5 s), so it is counted on from there; after a pause or its end it goes on from the place shown, until the player tells a new one. Covers come from strangers: at most 20 MB and 4096 pixels.
2. **Picture** (`scene.rs`): the glass of a widget (15.6) with the colours of the cover in it, in 4x4 soft fields over the backdrop (0.5 + 0.35 x density), neither very dark nor very light; text dark if that is brighter than 0.6. Without `Cover colors` it is the plain glass of a folder, and the bars have the colour of the text. Cover, title, artist, four bars in the liveliest colour of the cover, line, times, three buttons. Four and five columns have the cover beside everything, three have it small above the line.
3. **Motion**: another song: cover and words go out to the left while the new ones come in from the right, the other way round after `Previous`; the glass melts from one colour to the other in 0.7 s, mixed pixel by pixel, as laying one over the other would darken the shadow. Pause: the cover shrinks to 0.87 (spring 0.55 s, damping 0.62), the bars sink to dots, the sign turns. Bars are sums of waves, not the sound. A title that is too long waits 2.5 s, runs 32 units a second with soft ends and comes to rest at its beginning. Skipping moves the arrows on by one.
4. **Buttons and line** act when let go, the line follows the mouse and seeks when let go. What the user asks for is shown at once; if the player has not done it after 1.5 s, it is believed again. What a player does not allow is faint and does nothing: there the widget is seized instead.
5. **Without a player**: `Not Playing`, a note on grey, faint buttons.
6. **Place and size**: two rows of the grid high, and as wide as the widget of a folder with 3, 4 (first) or 5 columns; without the grid 194 units high. The right edge can be dragged (it shows a grip, the mouse a double arrow) and goes to the nearest of these widths; the menu has them as `Small`, `Medium`, `Large`. Icons under the larger size make room (28.4), and the widget moves by itself only at the edge of the screen or beside another widget. Carrying, cells and backdrop as in 15.4 and 15.9. In settings.ini, section `Player`: `On`, `X`, `Y`, `Columns`.
7. **Cost**: everything is drawn once and then only moved. With nothing but bars and title moving, every n-th frame of the screen is drawn, about 60 a second. It draws nothing while it is covered, the screen is locked or off (looked at every 0.7 s), or nothing moves.

## 31. New shortcuts of all users

Installers put their shortcuts on the public desktop, where only an administrator may change them, so they stayed without a tile until somebody pressed `Apply`. Now that desktop is watched as well, and every refresh with iOS icons on (11.3) brings shortcuts there that have no tile to the desktop of the user (`tiles::bring_over`), where they get one like all others. They are copied, as a moved file keeps its rights, take over place and layout entry, and then the one of all users is deleted. Only if Windows lets the user delete it there; nobody is asked for rights. Those with a tile of the shared store stay. If the user has the same one already (name, target and arguments; also inside an iOS folder), as an update writes it again, it is only deleted. A file the installer still has open is waited for, 3 s at most; otherwise the next refresh tries again. Turning iOS icons off leaves them with the user.

## 32. All icons blurry

Seen once on this PC and reported by others without this program: Explorer draws every desktop icon from its 48 px picture, stretched to 72, although the files have all sizes and other processes get sharp ones. It began with a SHCNE_ASSOCCHANGED, after Explorer had been running for four hours, and no notice gets it out of that (SHCNE_UPDATEITEM, UPDATEDIR, ASSOCCHANGED, `ie4uinit -show`); a restart with an empty icon cache does. Not the cause: more than 500 pictures in its list, in memory or in the saved cache, with or without our tiles in it, a saved cache at the start, nor installing. What is done: an update over the same registry entries sends no SHCNE_ASSOCCHANGED any more, and the settings have a button that restarts Explorer (`App::sharpen`, the way of switching icons, with the layout remembered and the widgets away).
