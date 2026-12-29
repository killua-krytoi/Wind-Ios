//! How icons and glass look: `[Style]` in settings.ini (SPEC 3.1, 9).

use windows::core::Result;

use crate::place::Place;
use crate::shell::{read_ini, write_ini};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Look {
    Light,
    Dark,
    /// Liquid Glass.
    Clear,
    Tinted,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Style {
    pub look: Look,
    /// The light variant of Clear and Tinted.
    pub bright: bool,
    /// Clear only: signs keep their colours.
    pub colored: bool,
    /// 0..360, a whole number.
    pub hue: f64,
    /// 0 grey, 1 full colour; two decimals.
    pub strength: f64,
    /// Of glass: 0 ultra clear, 1 almost solid; two decimals.
    pub density: f64,
}

impl Default for Style {
    fn default() -> Self {
        Self { look: Look::Dark, bright: false, colored: false, hue: 210.0, strength: 0.7, density: 0.5 }
    }
}

fn truth(value: bool) -> &'static str {
    if value { "True" } else { "False" } // as .NET wrote it
}

impl Style {
    pub fn load(place: &Place) -> Self {
        let read = |key| read_ini(&place.settings(), "Style", key);
        let number = |key, default: f64, most| read(key).trim().parse().ok().filter(|n: &f64| n.is_finite()).unwrap_or(default).clamp(0.0, most);
        let look = match read("Look").as_str() {
            "Light" => Look::Light,
            "Clear" => Look::Clear,
            "Tinted" => Look::Tinted,
            _ => Look::Dark,
        };
        Self { look, bright: read("Bright") == "1", colored: read("Colored") == "1", hue: number("Hue", 210.0, 360.0), strength: number("Strength", 0.7, 1.0), density: number("Density", 0.5, 1.0) }
    }

    pub fn save(&self, place: &Place) -> Result<()> {
        let write = |key, value: &str| write_ini(&place.settings(), "Style", key, Some(value));
        let number = |on| if on { "1" } else { "0" };
        write("Look", &format!("{:?}", self.look))?;
        write("Bright", number(self.bright))?;
        write("Colored", number(self.colored))?;
        write("Hue", &format!("{:.0}", self.hue))?;
        write("Strength", &format!("{:.2}", self.strength))?;
        write("Density", &format!("{:.2}", self.density))
    }

    /// What a tile depends on; line 2 of its notes. Blanks at the end belong to it: any other text marks all tiles outdated.
    /// The 6 is the version of the drawing. Raise it only if tiles are meant to look different.
    pub fn of_tiles(&self) -> String {
        let bright = truth(self.bright && matches!(self.look, Look::Clear | Look::Tinted));
        let clear = if self.look == Look::Clear { format!("{} {}", truth(self.colored), self.of_glass()) } else { String::new() };
        let tinted = if self.look == Look::Tinted { format!("{:.0} {:.2}", self.hue, self.strength) } else { String::new() };
        format!("6 {:?} {bright} {clear} {tinted}", self.look)
    }

    /// What folder icons and panels depend on besides.
    pub fn of_glass(&self) -> String {
        format!("{:.2}", self.density)
    }

    /// Whether the glass of folder icons and tiles is the dark one.
    pub fn dark_glass(&self) -> bool {
        self.look == Look::Clear && !self.bright
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::place::TestFolder;

    #[test]
    fn notes_of_the_former_version_still_match() {
        let of = |look| Style { look, ..Style::default() }.of_tiles();
        assert_eq!(of(Look::Light), "6 Light False  ");
        assert_eq!(of(Look::Dark), "6 Dark False  ");
        assert_eq!(of(Look::Clear), "6 Clear False False 0.50 ");
        assert_eq!(of(Look::Tinted), "6 Tinted False  210 0.70");
        assert_eq!(Style { look: Look::Dark, bright: true, ..Style::default() }.of_tiles(), "6 Dark False  ");
    }

    #[test]
    fn settings_are_kept() {
        let folder = TestFolder::new();
        let place = folder.place();
        assert_eq!(Style::load(&place), Style::default());
        let style = Style { look: Look::Tinted, bright: true, colored: true, hue: 33.0, strength: 0.25, density: 1.0 };
        style.save(&place).unwrap();
        assert_eq!(Style::load(&place), style);
        std::fs::write(place.settings(), "[Style]\r\nLook=Odd\r\nHue=900\r\nStrength=x\r\nDensity=NaN\r\nBright=yes\r\n").unwrap();
        assert_eq!(Style::load(&place), Style { hue: 360.0, ..Style::default() });
    }
}
