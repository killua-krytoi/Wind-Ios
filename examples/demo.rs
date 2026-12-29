//! Makes a folder of two shortcuts of its own on the real desktop, as a drag does but without a mouse, takes it apart again, and writes down
//! what is to be seen in its cell every few milliseconds. For looking into blinking. Cleans up after itself.
//!
//! `cargo run --release --features demo --example demo -- log.txt`, while the program itself is running.

use std::io::Write;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use wind_ios::combine::{Combiner, Over, Use};
use wind_ios::desk::Desk;
use wind_ios::flight::Icon;
use wind_ios::gfx::{Dib, Gfx, Picture};
use wind_ios::place::Place;
use wind_ios::shell::{Com, Link, desktop_window, drawn_icons, notify, write_ini};
use wind_ios::{folder, ui};
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::UI::Shell::SHCNE_UPDATEDIR;
use windows::Win32::UI::WindowsAndMessaging::{EnumWindows, GetClassNameW, GetWindowRect, IsWindowVisible};
use windows::core::{BOOL, Result};

/// Windows of ours over a cell that are to be seen, by their width.
fn ours_over(cell: RECT) -> Vec<i32> {
    unsafe extern "system" fn look(window: HWND, list: LPARAM) -> BOOL {
        // SAFETY: the pair below, which outlives the call.
        let (cell, found) = unsafe { &mut *(list.0 as *mut (RECT, Vec<i32>)) };
        let (mut name, mut area, mut cloaked) = ([0u16; 16], RECT::default(), 0u32);
        unsafe {
            let length = GetClassNameW(window, &mut name) as usize;
            if String::from_utf16_lossy(&name[..length]) == "WindIos" && IsWindowVisible(window).as_bool() {
                _ = GetWindowRect(window, &mut area);
                _ = DwmGetWindowAttribute(window, DWMWA_CLOAKED, &mut cloaked as *mut _ as _, 4);
                if cloaked == 0 && area.left < cell.right && area.right > cell.left && area.top < cell.bottom && area.bottom > cell.top {
                    found.push(area.right - area.left);
                }
            }
        }
        true.into()
    }
    let mut both = (cell, vec![]);
    unsafe { _ = EnumWindows(Some(look), LPARAM(&mut both as *mut _ as isize)) };
    both.1
}

/// How bright a cell is in what Explorer has really painted, which can be later than it says.
fn painted(cell: RECT, dib: &mut Dib) -> u64 {
    unsafe { _ = PrintWindow(desktop_window().unwrap(), dib.dc, PRINT_WINDOW_FLAGS(2)) };
    let (width, pixels) = (dib.width, dib.pixels());
    let rows = (cell.top as usize..cell.bottom as usize).map(|y| &pixels[(y * width + cell.left as usize) * 4..(y * width + cell.right as usize) * 4]);
    rows.flatten().map(|v| *v as u64).sum::<u64>() / ((cell.right - cell.left) * (cell.bottom - cell.top)) as u64
}

fn main() -> Result<()> {
    let log = std::env::args().nth(1).expect("a file for the log");
    let ui = ui::Ui::start()?;
    let place = Arc::new(Place::real()?);
    let (gfx, desk) = (Rc::new(Gfx::new()?), Desk::new(place.clone()));
    let combiner = Combiner::new(place.clone(), gfx, desk.clone());
    let begun = Instant::now();
    let file = Arc::new(Mutex::new(std::fs::File::create(log)?));
    let say = move |text: &str| _ = writeln!(file.lock().unwrap(), "{:.0} {text}", begun.elapsed().as_secs_f32() * 1000.0);
    ui::spawn(async move {
        let links: Vec<PathBuf> = [("1", r"C:\Windows\regedit.exe"), ("2", r"C:\Windows\notepad.exe"), ("3", r"C:\Windows\explorer.exe")]
            .into_iter()
            .map(|(n, target)| {
                let path = place.desktop.join(format!("Wind-Ios check {n}.lnk"));
                let link = Link::new().unwrap();
                link.set_target(target).unwrap();
                link.save(&path).unwrap();
                path
            })
            .collect();
        ui::sleep(8000).await; // they get their tiles
        desk.clone().restore().await?;
        desk.clone().remember().await?;
        let area = async |path: PathBuf| desk.clone().where_is(&path).await.map(|place| place.0);
        let mut folder = None;
        let other = area(links[1].clone()).await;
        if let (Some(cell), Some(other)) = (area(links[0].clone()).await, other) {
            let stop = Arc::new(AtomicBool::new(false));
            let watching = {
                let (say, stop) = (say.clone(), stop.clone());
                std::thread::spawn(move || {
                    let _com = Com::start();
                    let (mut last, mut before) = (String::new(), None::<Picture>);
                    let (mut whole, mut shown) = (Dib::new(cell.right.max(other.right) as usize, cell.bottom.max(other.bottom) as usize).unwrap(), [0; 2]);
                    while !stop.load(Ordering::SeqCst) {
                        let now = [cell, other].map(|area| painted(area, &mut whole));
                        if now[0].abs_diff(shown[0]) + now[1].abs_diff(shown[1]) > 6 {
                            say(&format!("PAINTED {now:?}, ours {:?} {:?}", ours_over(cell), ours_over(other)));
                            shown = now;
                        }
                        let Ok(now) = drawn_icons(&[cell]).map(|mut p| p.remove(0)) else { continue };
                        let bright = now.pixels.iter().map(|v| *v as u64).sum::<u64>() / now.pixels.len() as u64;
                        let off = before.as_ref().map_or(0.0, |b| b.pixels.iter().zip(&now.pixels).map(|(a, b)| a.abs_diff(*b) as f32).sum::<f32>() / now.pixels.len() as f32);
                        let look = format!("Explorer {bright}, ours {:?}", ours_over(cell));
                        if look != last || off > 0.3 {
                            say(&format!("{look}, changed by {off:.1}"));
                            last = look;
                        }
                        before = Some(now);
                        std::thread::sleep(Duration::from_millis(2));
                    }
                })
            };
            let picture = drawn_icons(&[cell])?.remove(0);
            let hold = |target: PathBuf, what, held: &PathBuf, picture: &Picture| combiner.over(Over::Icon { target: Icon { path: target, area: cell, picture: picture.clone() }, what, held: vec![held.clone()] });
            say("ACT held over");
            hold(links[0].clone(), Use::Make, &links[1], &picture);
            ui::sleep(700).await;
            say("ACT dropped");
            combiner.drop_now();
            ui::sleep(6000).await;
            folder = folder::on_desktop(&place).into_iter().find(|f| f.join(links[0].file_name().unwrap()).exists());
            if let Some(folder) = &folder {
                let picture = drawn_icons(&[cell])?.remove(0);
                say("ACT one more held over");
                hold(folder.clone(), Use::TakeIn, &links[2], &picture);
                ui::sleep(700).await;
                say("ACT dropped");
                combiner.drop_now();
                ui::sleep(6000).await;
                say("ACT one is taken out");
                _ = folder::take_out(&place, &folder.join(links[2].file_name().unwrap()));
                ui::sleep(3000).await;
                let filled = |on| write_ini(&folder.join("desktop.ini"), folder::CLASS, "Filled", on);
                filled(None)?; // the program itself keeps out of it
                ui::sleep(2000).await;
                say("ACT the other one flies out");
                let at = desk.clone().where_is(&links[1]).await.and_then(|place| place.1);
                let at = at.or_else(|| desk.free_place(POINT { x: (other.left + other.right) / 2, y: (other.top + other.bottom) / 2 }).map(|place| place.0));
                let from = RECT { left: cell.left + 150, top: cell.top + 150, right: cell.left + 222, bottom: cell.top + 222 };
                if let Some(at) = at {
                    combiner.clone().take_out_now(folder.join(links[1].file_name().unwrap()), from, (other, at)).await?;
                }
                filled(Some("1"))?;
                say("ACT dissolve");
                combiner.clone().dissolve_leftovers(vec![folder.clone()], |_| false).await;
                ui::sleep(5000).await;
            }
            stop.store(true, Ordering::SeqCst);
            _ = watching.join();
        }
        for link in &links {
            for path in [Some(link.clone()), folder.as_ref().map(|f| f.join(link.file_name().unwrap()))].into_iter().flatten() {
                _ = std::fs::remove_file(path);
            }
        }
        notify(SHCNE_UPDATEDIR, &place.desktop);
        ui::sleep(1500).await;
        desk.clone().remember().await?;
        say("ACT cleaned");
        ui::quit();
        Ok(())
    });
    ui.run();
    Ok(())
}
