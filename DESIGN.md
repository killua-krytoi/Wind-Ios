# Wind-Ios in Rust: how it is built

SPEC.md says what the program does; this says which part does it and on which thread. The interfaces are in the sources: every public item has a comment that names its section of SPEC.md. If this file and a source disagree, the source counts. Section 24 of SPEC.md is the newest; the sections before it follow it.

The tests that are ignored by default look at the real desktop, measure, or draw pictures to be looked at. In daily use are tried: dragging, folders, widgets, menus, the opening animation, switching the icons with administrator prompt and Explorer restart. Hardly or not tried are uninstalling, several monitors, scales over 100 %, a hanging Explorer and Narrator; section 8 lists what to look at.

## 1. Decisions

| Question | Decision | Why |
|---|---|---|
| Shape | library `wind_ios` and a program of one call | tests reach everything. The compiler does not warn about dead code in a library: to look for it, make the modules part of the program in a copy |
| Crates | `windows`, `windows-core` (its `implement` macro needs it), `windows-numerics` | nothing else is needed; tasks, timers and base64 are a few lines each |
| DPI | **system aware**, one scale for all monitors | as the C# version was (SPEC 1). Saved places, layouts and the 5 px offset of icons depend on it. It is not per-monitor aware |
| Resources | `build.rs` writes a `.res` file with icon, manifest and version | link.exe takes it as it is; no resource compiler, no crate |
| Start | shell, COM, Direct2D, DirectWrite, WIC and others are loaded on first use (`/DELAYLOAD`), and DLLs only from System32 | a process that only passes on a command must not load them (check 50). A call into a new DLL needs a line in `build.rs`: look at `dumpbin /dependents` after each. Only kernel32, ntdll, user32, gdi32, advapi32, bcryptprimitives and one api-ms-win-core-synch may be loaded at start |
| Accessibility | MSAA (`access.rs`): one small object for each window | Windows passes it on to UI Automation. `accesskit_windows` 0.35 brings a second copy of the `windows` crate (0.62) |
| Large icons in bulk | a child process of our own exe | see section 3 |
| Panics | the release build ends at once (`panic = "abort"`) | a panic may not cross a window procedure. Failures are `Result`s; `unwrap` only where failing is impossible |

## 2. Modules

```text
main -> commands -+-> install -> desk, tiles, folder, bulk    (own process)
                  +-> bulk -> tiles, folder                   (child process, elevated process)
                  +-> app  -> desk, panel, launch, settings, bulk     (resident)

settings -> app, controls, install, launch, tiles, folder
panel    -> desk, launch, contents, frames, menu, widget, folder
player   -> desk, media, scene, contents (only the plan), menu, panel
contents -> tiles, folder, desk (only its data)
desk     -> grid, layout, desktop, explorer, veil, combine (what a drag comes to)
combine  -> desk, flight, veil, folder, widget, tile, tiles
launch   -> card, tile, tiles, folder
tiles    -> store, better, backdrop, layout, tile -> sign, ico
all      -> ui, explorer, shell, system, gfx, glass, access, place, style
```

`App` owns `Desk`, `Launcher`, `Panels` and `Combiner`. `Panels` knows the others, none knows it back: a widget tells the desk which cells it covers (`Desk::cover`), the desk never asks. The settings are the one loop: `app` opens the window, which calls back through a `Weak<App>`. On disk `folder`, `tiles` and `store` know each other: the icon of a folder shows tiles, and what lies in our folders has tiles. `Place` (all folders) is passed in, so tests run in a folder of their own.

Four things are global, each a `Weak` in a `thread_local` of the UI thread: `APP` in `app.rs`, `COMBINER` in `combine.rs` and `SHOWN` in `player.rs`, for what other threads post, and `OPEN` in `settings.rs`, the settings window there is. `COVERS` in `combine.rs` is a list of windows that every thread may ask.

| Module | Content |
|---|---|
| `ui` | message loop, windows, tasks, timers, frame clock, spring, message boxes |
| `explorer` | questions to Explorer with a limit in time |
| `shell`, `system` | desktop view (reading), icons, capture, shortcuts, ini; events, folder watcher, mutex, pipe, registry |
| `gfx`, `glass`, `ico` | canvas, text, sprites, `Dib`; refraction, panel glass, erase, frosted; .ico files |
| `access`, `place`, `style` | screen readers; folders; `[Style]` and `OfTiles` |
| `backdrop`, `sign`, `tile`, `better` | wallpaper under icons; analysis and ink; drawing tiles; icons of games |
| `store`, `tiles`, `folder` | notes and icons of items; applying and restoring; iOS folders |
| `layout`, `grid`, `desktop`, `desk`, `bags`, `restart` | layout files; the grid as numbers; changing the desktop; large icons and dragging; restarting Explorer |
| `combine` | what a drag comes to: a folder of two icons, a folder that takes something in, one that dissolves; the windows that take the drops |
| `flight`, `veil` | held icons and their way to a place; hiding those of Explorer meanwhile |
| `contents`, `frames`, `menu`, `panel`, `widget` | what is where; its picture; menu; opened folder and widgets; files, drops and the screen |
| `media`, `scene`, `player` | what is playing; its picture and motion; the window of that widget |
| `app`, `bulk`, `commands`, `install`, `launch`, `card` | resident; child processes; commands; installing; opening animation |
| `controls`, `settings` | switches and sliders; settings window |

## 3. Processes

1. **Resident**: all windows. Aims at under 20 MB private memory when idle.
2. **Passing on** (`open`, `settings`, `new`, ...): cursor, mutex, pipe, gone.
3. **Child** (`work on|off|refresh`): everything that loads many icons or photographs the whole desktop. Measured: 79 icons at 256 px leave 23 MB in a process for good, and one picture of the desktop takes 14 MB for a moment. Ending the process gives it all back, and one that hangs on Explorer is ended after three minutes; the order of steps in SPEC 11.3 and 11.4 makes that safe. Its exit code is 0 for done, 10 for done and something had to be put back or changed, otherwise the HRESULT of the failure, so that the user reads the real reason (not 1: the task manager ends processes with that). It lies in a job object and ends with the resident, or it would keep the exe open while an update replaces it.
4. **Elevated** (`shared-icons-on|off "<install>" <SID>`): arguments come from a process with fewer rights and are only data. Folder and SID are passed because the prompt may be answered with another account (SPEC 18.3).
5. **Install, uninstall**: may block; they have no widgets.

The lock of SPEC 6.7 becomes the named mutex `IosFoldersTiles`, taken in `tiles::turn_on`, `refresh` and `turn_off`. It is held while the child talks to Explorer, which is harmless: **the resident never takes it**. Children wait for each other by it. The flag `switching` in `App` is only for switching and applying; a refresh in the background does not take it, or a click of the user would be refused.

**One refresh in the background at a time** (`App::look_at_changes`, `App::adapt`): as long as a child is at work the timer only rings again. Otherwise one child that hangs and a program that makes a file every second would give hundreds of waiting processes. There may be 30 looks at once and then 5 a minute, so that even a look that causes the next one stays harmless.

**A child may replace files on the desktop** (`.url` by `.lnk` and back), and Explorer puts the new ones anywhere. What C# kept in a flag of the process lies between two processes here, so: every child is started by `App::in_child`, inside `Desk::while_files_change`. As long as one is at work the resident writes no layout file; afterwards the *time of the file* tells whether the child has exchanged something in it, and then all icons are put where it says. That works for a child that failed or was ended, too. Before icons are switched the layout is remembered (`App::without_widgets`), not after.

The resident may still load single icons: those of a panel, of the opening animation, of the preview (about 256 KB each stay). With iOS icons on they come from our own `.ico` and `.png` files, which cost nothing.

## 4. Threads of the resident

| Thread | Lives | Does |
|---|---|---|
| UI (STA, OLE) | always | windows, painting, hooks, timers, drop targets, tasks |
| Explorer's (`explorer.rs`, STA) | from the first question | all questions to Explorer, one after the other |
| pipe | always | waits for commands, posts them |
| folder watcher | always | waits for changes on the desktop, posts them |
| workers (`ui::work`, STA) | up to two wait for more work: for every new thread that asks for icons Windows loses a handle | loading pictures, starting programs, waiting for children, restarting Explorer |
| media (`media.rs`, MTA) | while the Now Playing widget is there | asks and hears the players |
| frame clock | while something moves | waits for the next frame of the screen |

**The UI thread never waits for Explorer, a disk or another process.** Widgets belong to Explorer's desktop window; if this thread hangs, the desktop hangs with it (seen in the C# version). So:

- Everything of `shell::Desktop`, `shell::capture`, `SendMessage` to Explorer's windows and `SetWindowTheme` on the list goes through `explorer::ask`. Whoever gets no answer in time gives up, but the thread goes on, so the order holds. Only a job that runs longer than 10 s (or than its own limit, if that is longer) counts as stuck: then its thread is left alone and a new one takes over the rest, eight times at most until one of them comes back. Opening a folder waits 300 ms for the place of its icon, then takes the cursor.
- To Explorer's windows only `PostMessage` is allowed from the UI thread. Asking Windows about windows (class, place, parent) is fine.
- `ShellExecuteEx`, `SHFileOperation`, reading shortcuts and pictures: `ui::work`. A program that asks for administrator rights keeps `ShellExecuteEx` waiting as long as the prompt is open.
- `SHDoDragDrop`, menus and message boxes run on the UI thread, as they must; they pass messages on.
- **One operation of the desk is one question**: turning large icons on or off, restoring, remembering, a drag. Between two questions of one operation another could slip in, and one that has timed out still runs to its end. So a question reads what is `known` when its turn comes, not when it is asked, and replaces it itself. The asker only learns that it is done.
- A whole drag of desktop icons (SPEC 14.4) is such a question with a long limit: prepare, wait for the button (1 ms steps), work out the outcome, replace `known`, move, look again for six frames or until a button is down. It ends itself before its limit (`desk::LONGEST_DRAG`), moving nothing: else its thread counts as stuck, another takes over, and the drop comes later all the same. Remembering is refused from the start of the drag to the last look after it.

**Tasks** (`ui::spawn`, `async`) replace chains of callbacks. They run on the UI thread, wait without blocking it, and need no crate. Three rules:

1. **No `RefCell` borrow across anything that lets messages through**: `.await`, `SendMessage`, `SetWindowPos`, `DestroyWindow`, menus, COM calls. Copy out what is needed, or clone the `Rc`.
2. After an `.await` the world may have changed: the window may be gone, the folder deleted. Long tasks hold a `Weak`.
3. The C# version did most of this without a pause; here others run at every `.await`. Whatever must not happen twice at a time needs a flag: `switching` for all three switches, `replacing`, the second round of `sync_widgets`.

No Rust lock is ever held while calling anything: `explorer` releases its queue before it runs a job, `Remote` likewise.

## 5. Windows, frames, memory

- `ui::window` makes every window. **The window owns its handler** and lets go of it on `WM_NCDESTROY`, whoever destroyed it; everybody else holds a `Weak`. So a window that somebody else destroys cleans up by itself.
- The menu of a panel is a window of its own and is activated. The panel is deactivated by that and must not close.
- `WM_PAINT` never reaches a handler: `ui` calls `paint` between `BeginPaint` and `EndPaint`, so the area always counts as painted, also after a failure. Layered windows are fed only by `Dib::show`. A failed picture is dropped until the next real event. SPEC 18.1 came from WPF's hardware path (SPEC 24.3), which does not exist here.
- `ui::every_frame` calls back once a frame and stops by itself when nothing moves. The clock asks for the next frame only after the last one is painted, so input keeps its turn, and it slows down when Windows shows nothing (administrator prompt, screen off).
- GDI and COM objects belong to types that free them (`Dib`, `Canvas`, `Pidl`, `Owned<...>`). Brushes and sprites belong to their canvas. Render targets are always SOFTWARE, never `HIGH_QUALITY_CUBIC`: both would load the graphics driver or its compiler (up to 56 MB).
- Direct2D's software renderer still loads d3d11 and WARP on this Windows. That costs about 1.5 MB and no idle time.
- Buffers of a panel are 2 to 5 MB. A widget at rest drops them and keeps only its small icons; Windows keeps what is on the screen. The card of the opening animation (25 MB on a full screen) goes when its window closes.
- One frame of a panel takes 2.5 ms at 100 % and 6 ms at 150 %. A 179 Hz screen has 5.6 ms, so at 150 % some frames are left out; the springs go by time, so the motion stays right.
- Scale: lengths are in units of 1/96 inch and multiplied by `ui::scale()` once, in `contents::Plan`, `Form::arrange` and the card. Pictures of icons are asked for in the final pixels.

## 6. Explorer goes and comes back

What a widget is lives in the `desktop.ini` of its folder; the window is only its present appearance.

- **By our hand** (`App::restart_desktop`): keep the layout, **`Panels::suspend`**, which closes all widgets and forbids new ones, then restart on a worker thread. No window of ours belongs to Explorer while it dies.
- **By itself**: the widgets outlive it and stay on the screen as orphans until `TaskbarCreated` closes them. Should Windows destroy one after all, it leaves the list on `WM_NCDESTROY` and starts nothing. Questions under way fail.
- **The start of the program** is treated like a new Explorer, too: the desktop may still be starting at sign-in. So the widgets can come a little before the first refresh of the tiles.
- **In both cases** `TaskbarCreated` marks the new desktop as `announced`, suspends the panels and starts the refresh timer (1.5 s). Then `App::desktop_replaced`, never two at a time: wait until the desktop answers (up to 40 x 1.5 s), listen to the new list, hide its highlight, wait until the number of icons stays the same (`explorer::icons_are_there`, up to 5 s, 15 if it does not answer: what is moved before it is there stays where Explorer puts it), put the icons back, `Panels::resume`, `sync_widgets`. If a restart of our own fails, nobody announces a taskbar; so `restart_desktop` always does it itself at the end.
- "Suspended" alone does **not** mean that a new desktop is there, and "the desktop answers" does not mean that it is the new one: the old Explorer has gone on answering for up to 12 s. So nothing is put back unless one was announced, and nothing while our own restart is under way (`restarting`), whatever settings change meanwhile. The other way round nothing reads the layout of a new desktop before it has been seen to (`App::no_new_desktop`): neither switching large icons nor another restart. Small icons that could not be put back yet (`owed`) are never replaced by what the desktop shows meanwhile.
- **While all icons are switched** the widgets are away as well (SPEC 24.3): `App::without_widgets`. They come back at its end, also after "no" or an error, or with the new desktop if one was announced.
- While the panels are suspended nobody makes a widget, neither syncing nor pinning; they ask right before making the window. While the desk is unsettled nobody remembers a layout.
- After every WM_DISPLAYCHANGE the layout is restored (`Desk::is_unsettled`), also if the screen has its former size again by then: a game that has ended leaves the icons pushed together. The same goes for replaced files and a new Explorer. If restoring fails the desk stays unsettled and the minute timer tries again; until then nothing is remembered.
- If the desktop has not answered after those 40 rounds the desk stays unsettled and the panels suspended; the minute timer then asks once a minute, and an answer counts as a new desktop.
- On a screen never seen before there is no grid until the first remembering has written a layout, at most a minute later. The widgets stand freely until then and are synced when the grid is there (`App::remember`).
- If Explorer hangs without ending, questions time out and the widgets stay as they are and keep reacting. While it hangs Windows may hold back their mouse input, as their owner shares its input queue with them. That cannot be avoided for windows owned by the desktop.

Names under large icons do not come back any more: they are hidden by the style of the list, never by `FWF_HIDEFILENAMES` (SPEC 8.3). No event of a menu is needed for that. After a new Explorer the style is gone; `Desk::restore` sets it again.

## 7. Accessibility and keyboard

A window implements `access::Accessible` (name, parts, focus, act, set) and returns itself from `Handler::accessible`; the rest is done. Call `access::focused` and `access::changed` when something moves. `controls::Form` gives its parts and handles keys without knowing about windows; `panel` gives its icons as `Role::Icon` (their names stand in for tooltips), `menu` its rows. A widget never takes the focus by itself, but a screen reader finds its icons.

## 8. Tests

`cargo test` from the crate folder (`.cargo/config.toml` counts only there; it also makes tests run one at a time, because graphics objects are counted for the whole process). No test touches the live desktop, the real registry, the recycle bin or the installed program: they use `TestFolder` and `TestRegistry`; windows are made but never shown; in test builds everything that would change the desktop fails (`desktop::may_change`, `desk::open`), and `widget::live` has something made up. Keep it so for every new test.

Never run all ignored tests at once, only one by its name (`cargo test <name> -- --ignored`):

| Test | Does |
|---|---|
| `frames`: `how_long_a_frame_takes`; `settings`: `pictures`; `backdrop`: `explorer_has_an_age` | harmless; the second writes pictures to `%TEMP%\wi-settings` |
| `layout`: `ids_of_the_real_desktop_lead_to_their_files_and_back` | lists the desktop in its own process |
| `desk`: `the_real_desktop_can_be_read_and_spread` (checks 16, 17); `backdrop`: `the_live_desktop_is_measured`; `shell`: `a_piece_of_the_desktop_is_the_same_as_in_the_whole` | ask Explorer: live test |
| `widget`: `deleted_items_lie_in_the_bin` (check 37) | uses the recycle bin of the user: live test |
| `bulk`: `parent`; `app`: `hanging` | parts of other tests, never alone |

If `WIND_IOS_PICTURES` names a folder, the tests of `frames` leave their pictures there.

### The live test

It restarts Explorer and moves icons. What to look at after larger changes:

- **Start and end**: `install` over the running C# version and while a child is at work (48, 54); nothing redrawn but folder icons, no prompt (47); 10 minutes idle (43); `open` from a second process loads no COM (50); sign-out and sign-in; `uninstall` (49).
- **iOS icons**: on and off, with `.url` files, with the child ended half way (51); "no" at the prompt, a new wallpaper while it is open (52); prompt answered with another account; Explorer shows the new pictures (the last notice of a child arrives); the sequence of SPEC 18.1 in both directions, settings window open, minimised and closed, counting GDI objects and `WM_PAINT` (44, 45); wallpaper measured in the Clear look, and not in Explorer's first 20 seconds.
- **Large icons**: on and off, with Explorer's own grid on and off before: every icon returns. Right click on the empty desktop: names stay hidden (46). Right click on chosen icons: Cut, Copy, Rename, Delete are there. No blue box, no tint.
- **Dragging**: one icon, a column, many at once; quick flicks; with Esc, Ctrl, Alt; onto a folder, a window, the recycle bin, a widget; two within 3 seconds; with swapped buttons. A file dropped from a window gets a cell.
- **Screen**: another resolution and back; a size never seen before, with a widget, also right after Explorer has started. A scale above 100 %: size of icons in widgets, the 5 px of the picture, the animation.
- **Explorer**: ended from outside with small and with large icons and a widget (53); hanging, with a widget on the screen.
- **Panels**: opening out of the icon and out of an Explorer window; activation, order of windows, closing by a click elsewhere; name switched, deleting, pinning, unpinning, `Open in Explorer`; tooltip; menu by mouse, by key and by the command `settings`; dragging out over the desktop (the panel fades and lets the drop through) and over the own widget; dropping on a widget; carrying a widget; hover ends after a drag or a menu.
- **New folder** and typing its name, from the menu and from the settings.
- **Opening animation**: click, double click, Enter, from a panel; a slow program, one without a window, one that asks for administrator rights; smoothness on the real compositor.
- **Settings**: opened twice, minimised, right after closing; all three slow switches; the preview with real icons while a slider is dragged; Narrator.

## 9. Where the program differs on purpose

From SPEC.md or the C# version. The reasons are in the sources.

- **Tiles**: a tile is deleted only when no item shows it any more; a `.url` equal to its `.bak` counts as ours; other line ends in a `.url` stay; an item not measured yet keeps its tile; a redraw empties line 2 of the note first. Pictures on folder icons are averaged, which is smoother than in C#. `backdrops.txt` is written beside and renamed.
- **Large icons**: after an Explorer start on a screen never seen before names, size and grid are set although there is no file. An unchanged layout is not written again. Icons are settled in one go.
- **Panels**: the opened folder is a tool window without an owner; in the grid the icons of a widget have the size of the grid at any scale; the menu takes foreground and mouse itself and has no fade-in; Enter and Space act when the key goes down; the focus is a light field with an outline.
- **Animation**: windows are listened for only while something is being opened; the desktop has one second to name the item, then there is none.
- **Switching**: errors of the menu command `icons` are shown (SPEC 2 and 6.5 disagree); the check marks are written after a failure, too, and when switching off is finished at the start.
- **Uninstall** stops before anything is deleted if the former layout cannot be given back or turning icons off fails: the last step deletes the only copies. A single shortcut that cannot be changed does not stop it; then the folder `icons` stays, and installing again puts that one back.
- **Turning icons off** deletes the mark `on` first, not last: a child that is ended half way has still turned them off, and the next start puts back the rest (SPEC 11.6). Until then the rest keeps its tiles.
- **Administrator rights**: only the SID of an account and a folder on a drive letter are accepted.
- **Settings**: a slim scroll bar over the margin, a dark title bar on a dark Windows, never larger than the working area; the result of a work stays until the next change.

## 10. Known limits and open questions

- If `desktop-layout.txt` is damaged, the former places are lost: switching off then gives the size and grid Windows begins with (C# failed for ever, and uninstalling would have failed with it). Our own saving leaves no half file.
- Restoring a `.url` copies the `.bak` back: what the user has changed in it since then is lost (SPEC 11.6).
- A child ended after it has redrawn tiles under their old names and before it tells Explorer: Explorer shows the former pictures until it forgets them. A process ended while the shell writes a new `.lnk` can leave a damaged one beside the `.url`; the `.url` keeps its tile.
- The part with administrator rights and the child are two steps. If the program is ended between them, arrows and the public desktop are switched and the user's own icons are not. Nothing finishes that by itself: switching once more (after "on") or `Apply` (after "off") does.
- With iOS icons on, a program that keeps creating files on the desktop keeps starting child processes, one after the other and after the first 30 only five a minute. New tiles and widgets are up to a minute late then.
- The process with administrator rights is given up after five minutes, but cannot be ended: it may still finish its work later. Until then switching is blocked and the widgets are away.
- `quit` ends the program after ten seconds even if its UI thread hangs (`app::end_in_any_case`), but not while Explorer is being restarted. The C# version has nothing of that kind: if it hangs, installing says that the program cannot be replaced, and uninstalling stops.
- An Explorer that takes longer than five seconds to fill its desktop, or pauses for half a second meanwhile, gets its icons put back too early.
- A drag watched for 110 seconds ends without moving anything. If Explorer's thread is busy when a drag begins, the drop may be noticed late and count for the cell under the cursor by then.
- The cell of an icon deleted a moment ago counts as taken until the next remembering.
- While a widget is carried, one picture of the whole desktop is held (14 MB at 2560x1440).
- If an item was dragged after the last click and is then opened with Enter, the animation can start from its former place.
- The switches of folders in the settings go by position: if a folder comes or goes while the window is open, another one may glide once.
- Making, ordering and destroying a window that belongs to a window of Explorer can wait for Explorer if it hangs; "only `PostMessage`" does not cover that. New widgets are only made right after the desktop has answered. Closing them during a hang is not covered.
- When the thread for questions is stuck, starting another one keeps the UI thread waiting for as long as COM takes to start there, some milliseconds. The stuck one can still finish its question later, side by side with the new one: harmless for reading; for moving icons only a dying Explorer, which fails, was thought of.
- The part with administrator rights does not take the lock `IosFoldersTiles`: with another account it could not open it. A refresh begun before the click may work on the public desktop at the same time, as in C#; both skip what is in use.
- Whether the last notice of a child reaches Explorer although the child ends right afterwards (SHCNF_FLUSH) has to be seen live.
- One scale for all monitors, and the 5 px between cell and picture measured only at 100 %.
- `Lock`, `Remote`, tasks and the frame clock are tested on hidden windows only; how smooth motion is on the real screen is not known yet.
- How long Explorer takes to answer under load was measured up to about 12 times slower than usual; the 300 ms for opening a folder may need another value.
- `capture` draws from the top left corner to the end of the wanted piece: a widget in the lower right corner still needs nearly the whole 14 MB for a moment.
- The third-party DLLs that this computer puts into every process load COM and the shell by themselves. So "loaded at start" must be judged by `dumpbin`, not by looking at the running process.
