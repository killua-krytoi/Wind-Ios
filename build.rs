//! Icon, manifest and version as a .res file, which link.exe takes as it is: no resource compiler, no crate.

use std::{env, fs, path::Path};

const ICON: u16 = 3;
const GROUP_ICON: u16 = 14;
const VERSION: u16 = 16;
const MANIFEST: u16 = 24;

fn main() {
    for file in ["build.rs", "app.ico", "app.manifest"] {
        println!("cargo:rerun-if-changed={file}");
    }
    let mut res = vec![];
    add(&mut res, 0, 0, &[]); // every .res file begins with an empty one
    icon(&mut res, &fs::read("app.ico").unwrap());
    add(&mut res, MANIFEST, 1, &fs::read("app.manifest").unwrap());
    add(&mut res, VERSION, 1, &version());
    let file = Path::new(&env::var("OUT_DIR").unwrap()).join("app.res");
    fs::write(&file, res).unwrap();
    let link = |argument: &str| println!("cargo:rustc-link-arg-bins={argument}");
    link(&file.display().to_string());
    link("/MANIFEST:NO"); // ours is in the .res

    // A process that only hands over its command must start at once, so everything it does not need is loaded on first use (SPEC 1, check 50).
    for dll in ["combase", "comctl32", "d2d1", "dwmapi", "dwrite", "msi", "ole32", "oleacc", "oleaut32", "propsys", "rpcrt4", "rstrtmgr", "shell32", "shlwapi", "uxtheme", "windowscodecs", "winmm"] {
        link(&format!("/DELAYLOAD:{dll}.dll"));
    }
    link("delayimp.lib");
    link("/DEPENDENTLOADFLAG:0x800"); // DLLs from System32 only, never from the folder of the program, which any program of the user can write to
}

fn add(res: &mut Vec<u8>, kind: u16, id: u16, data: &[u8]) {
    res.extend((data.len() as u32).to_le_bytes());
    res.extend(32u32.to_le_bytes()); // length of this header
    let (flags, language) = if kind == 0 { (0, 0) } else { (0x1030, 0x409) };
    for word in [0xFFFF, kind, 0xFFFF, id, 0, 0, flags, language, 0, 0, 0, 0u16] {
        res.extend(word.to_le_bytes());
    }
    res.extend(data);
    res.resize(res.len().next_multiple_of(4), 0);
}

/// The pictures one by one, and a list of them, which is the head of the .ico file with numbers in place of offsets.
fn icon(res: &mut Vec<u8>, ico: &[u8]) {
    let number = |at: usize| u32::from_le_bytes(ico[at..at + 4].try_into().unwrap()) as usize;
    let mut list = ico[..6].to_vec();
    for i in 0..ico[4] as usize {
        let entry = 6 + i * 16;
        let (length, offset) = (number(entry + 8), number(entry + 12));
        add(res, ICON, i as u16 + 1, &ico[offset..offset + length]);
        list.extend(&ico[entry..entry + 12]);
        list.extend((i as u16 + 1).to_le_bytes());
    }
    add(res, GROUP_ICON, 1, &list);
}

/// What the administrator prompt, the task manager and the properties of the file show.
fn version() -> Vec<u8> {
    let numbers: Vec<u16> = env::var("CARGO_PKG_VERSION").unwrap().split('.').map(|n| n.parse().unwrap()).collect();
    let version = [numbers[1], numbers[0], 0, numbers[2]]; // as two numbers of 32 bits, the higher half second
    let mut fixed: Vec<u16> = vec![0x04BD, 0xFEEF, 0, 1];
    fixed.extend(version);
    fixed.extend(version);
    fixed.extend([0x3F, 0, 0, 0, 4, 4, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0]); // for Windows NT, a program
    fixed.resize(26, 0);
    let text = |key: &str, value: &str| node(key, &value.encode_utf16().chain([0]).collect::<Vec<_>>(), true, &[]);
    let full = env::var("CARGO_PKG_VERSION").unwrap();
    let texts = [text("FileDescription", "Wind-Ios"), text("ProductName", "Wind-Ios"), text("OriginalFilename", "IosFolders.exe"), text("FileVersion", &full), text("ProductVersion", &full)];
    let strings = node("StringFileInfo", &[], true, &[node("040904B0", &[], true, &texts)]);
    let languages = node("VarFileInfo", &[], true, &[node("Translation", &[0x409, 0x4B0], false, &[])]);
    node("VS_VERSION_INFO", &fixed, false, &[strings, languages])
}

fn node(key: &str, value: &[u16], text: bool, children: &[Vec<u8>]) -> Vec<u8> {
    let mut node = vec![0, 0];
    let length = if text { value.len() } else { value.len() * 2 } as u16;
    node.extend(length.to_le_bytes());
    node.extend((text as u16).to_le_bytes());
    let words = |node: &mut Vec<u8>, words: &mut dyn Iterator<Item = u16>| {
        words.for_each(|w| node.extend(w.to_le_bytes()));
        node.resize(node.len().next_multiple_of(4), 0);
    };
    words(&mut node, &mut key.encode_utf16().chain([0]));
    words(&mut node, &mut value.iter().copied());
    for child in children {
        node.resize(node.len().next_multiple_of(4), 0);
        node.extend(child);
    }
    let length = (node.len() as u16).to_le_bytes();
    node[..2].copy_from_slice(&length);
    node
}
