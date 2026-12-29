//! Icon files (SPEC 3.7).

use std::path::Path;

use windows::core::Result;

use crate::gfx::{Gfx, Picture};
use crate::shell::Image;

/// The sizes of every icon we make, in the order they have in the file.
pub const SIZES: [usize; 9] = [16, 24, 32, 48, 64, 72, 96, 128, 256];

/// An .ico file from square pictures, each kept as PNG.
pub fn pack(gfx: &Gfx, pictures: &[Picture]) -> Result<Vec<u8>> {
    let frames = pictures.iter().map(|p| Ok((p.width, gfx.png(p)?))).collect::<Result<Vec<_>>>()?;
    Ok(join(&frames))
}

/// `empty.ico`: nothing to be seen, neither by its mask, which small icons go by, nor by its alpha, which large ones do.
/// Alpha is 1 of 255, as all zeros would count as "no alpha" and wipe out what is below.
pub fn empty() -> Vec<u8> {
    let frames: Vec<_> = SIZES
        .iter()
        .map(|&size| {
            let mask = size.div_ceil(32) * 4 * size;
            let mut frame = vec![];
            for number in [40, size as u32, size as u32 * 2, 1 | 32 << 16, 0, (size * size * 4 + mask) as u32, 0, 0, 0, 0] {
                frame.extend(number.to_le_bytes());
            }
            frame.extend(0x01000000u32.to_le_bytes().repeat(size * size));
            frame.resize(frame.len() + mask, 0xFF);
            (size, frame)
        })
        .collect();
    join(&frames)
}

fn join(frames: &[(usize, Vec<u8>)]) -> Vec<u8> {
    let mut file: Vec<u8> = [0, 1, frames.len() as u16].iter().flat_map(|w| w.to_le_bytes()).collect();
    let mut offset = 6 + frames.len() * 16;
    for (size, frame) in frames {
        file.extend([*size as u8, *size as u8, 0, 0, 1, 0, 32, 0]); // 256 is stored as 0
        file.extend((frame.len() as u32).to_le_bytes());
        file.extend((offset as u32).to_le_bytes());
        offset += frame.len();
    }
    frames.iter().for_each(|(_, frame)| file.extend(frame));
    file
}

/// The smallest picture of an .ico file that is at least this wide, or else the widest.
pub fn load(gfx: &Gfx, file: &Path, at_least: usize) -> Result<Image> {
    // Of several of one size the one with the most colours, which Windows puts last.
    gfx.load(file, |sizes| {
        let widths = || sizes.iter().map(|s| s.0 as usize).enumerate();
        let enough = widths().filter(|w| w.1 >= at_least).min_by_key(|w| (w.1, usize::MAX - w.0));
        enough.or(widths().max_by_key(|w| w.1)).map_or(0, |w| w.0)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::place::TestFolder;
    use crate::shell::Com;

    /// Checks 6 (the file itself) and 20.
    #[test]
    fn windows_reads_our_icons() {
        let _com = Com::start().unwrap();
        let gfx = Gfx::new().unwrap();
        let folder = TestFolder::new();
        let pictures = SIZES.map(|size| Picture { width: size, height: size, pixels: vec![size as u8 / 2; size * size * 4] });
        let file = folder.join("a.ico");
        std::fs::write(&file, pack(&gfx, &pictures).unwrap()).unwrap();
        gfx.load(&file, |sizes| { assert_eq!(sizes, SIZES.map(|s| (s as u32, s as u32))); 0 }).unwrap();
        for (wanted, got) in [(1, 16), (48, 48), (49, 64), (200, 256), (1000, 256)] {
            assert_eq!(load(&gfx, &file, wanted).unwrap().width, got);
        }

        let empty = empty();
        assert_eq!(empty.len(), 432254);
        std::fs::write(&file, empty).unwrap();
        let frame = load(&gfx, &file, 48).unwrap();
        assert!(frame.width == 48 && frame.pixels[(24 * 48 + 24) * 4 + 3] <= 1);
    }
}
