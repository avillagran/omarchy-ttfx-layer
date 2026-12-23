//! The scenes' neon colors, carried over to the Omarchy theme.
//!
//! Scenes keep painting in the colors they were written in. The last shader
//! looks each one up in a small 3D table built from the theme's `colors.toml`:
//! a hue lands on the theme's color of the same name (what was red stays the
//! theme's red, so a hot core still reads as hot), greys land between the
//! theme's background and foreground, and brightness stays in order. On a light
//! theme the same drawing comes out as ink on paper.
//!
//! The table is built when the theme changes, never per frame, and costs one
//! texture fetch for each pixel that a glyph covers.
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

/// Entries per axis. A power of two keeps every entry on a texel center.
pub const SIZE: usize = 32;
/// How long the colors take to ease from one theme into the next.
const EASE: Duration = Duration::from_millis(600);
const POLL: Duration = Duration::from_millis(500);

type V3 = [f32; 3];

/// Red, yellow, green, cyan, blue, magenta: every 60 degrees of the hue wheel.
const HUES: [(&str, &str); 6] =
    [("red", "color1"), ("yellow", "color3"), ("green", "color2"), ("cyan", "color6"), ("blue", "color4"), ("magenta", "color5")];

#[derive(Clone, Debug, PartialEq)]
pub struct Palette {
    /// What a black cell becomes.
    paper: V3,
    /// What a white cell becomes.
    ink: V3,
    hues: [V3; 6],
    /// Below 1 lifts dim cells: theme colors carry less contrast than neon
    /// on black, and ink on paper less still.
    gamma: f32,
}

fn mix(a: V3, b: V3, t: f32) -> V3 {
    std::array::from_fn(|i| a[i] + (b[i] - a[i]) * t)
}

fn chroma(c: V3) -> f32 {
    c[0].max(c[1]).max(c[2]) - c[0].min(c[1]).min(c[2])
}

fn luma(c: V3) -> f32 {
    c[0] * 0.2126 + c[1] * 0.7152 + c[2] * 0.0722
}

/// Bring a color up to a neon's brightness without touching its hue. Themes
/// pick their colors for text, which is dimmer than a scene's light.
fn lit(c: V3) -> V3 {
    let max = c[0].max(c[1]).max(c[2]);
    let k = if max > 0. { (0.94 / max).clamp(1., 1.5) } else { 1. };
    c.map(|v| (v * k).min(1.))
}

impl Palette {
    /// `None` when the theme names no background or foreground: the scenes
    /// then keep their own colors.
    pub fn from_theme(theme: &[(String, String)]) -> Option<Self> {
        let get = |name: &str| {
            theme.iter().find(|(k, _)| k == name).and_then(|(_, v)| crate::parse_hex_color(v))
                .map(|(r, g, b)| [r, g, b].map(|v| v as f32 / 255.))
        };
        let (background, foreground) = (get("background")?, get("foreground")?);
        let light = luma(background) > 0.5;
        let accent = get("accent").unwrap_or(foreground);
        // A theme may give a hue no color of its own (Matte Black's cyan is a
        // grey). Its accent says more about it than a grey would.
        let hues = HUES.map(|(name, ansi)| get(name).or_else(|| get(ansi)).filter(|c| chroma(*c) > 0.12).unwrap_or(accent));
        Some(if light {
            Self { paper: background, ink: mix(foreground, [0.; 3], 0.25), hues, gamma: 0.66 }
        } else {
            // Scenes are drawn on black: a night a little deeper than the
            // terminals' background keeps their contrast.
            Self { paper: background.map(|v| v * 0.6), ink: lit(foreground), hues: hues.map(lit), gamma: 0.82 }
        })
    }

    pub fn map(&self, c: V3) -> V3 {
        let (max, min) = (c[0].max(c[1]).max(c[2]), c[0].min(c[1]).min(c[2]));
        if max <= 0. {
            return self.paper;
        }
        let d = max - min;
        let full = if d <= 0. {
            self.ink
        } else {
            let sector = if max == c[0] {
                ((c[1] - c[2]) / d).rem_euclid(6.)
            } else if max == c[1] {
                (c[2] - c[0]) / d + 2.
            } else {
                (c[0] - c[1]) / d + 4.
            };
            let i = sector as usize % 6;
            let hue = mix(self.hues[i], self.hues[(i + 1) % 6], sector.fract());
            mix(self.ink, hue, (d / max).powf(0.8))
        };
        mix(self.paper, full, max.min(1.).powf(self.gamma))
    }

    fn table(&self) -> Vec<u8> {
        let n = (SIZE - 1) as f32;
        let mut out = Vec::with_capacity(SIZE * SIZE * SIZE * 4);
        for b in 0..SIZE {
            for g in 0..SIZE {
                for r in 0..SIZE {
                    let c = self.map([r as f32 / n, g as f32 / n, b as f32 / n]);
                    out.extend(c.map(|v| (v.clamp(0., 1.) * 255. + 0.5) as u8));
                    out.push(255);
                }
            }
        }
        out
    }
}

/// The active theme's `colors.toml`, however it was installed: the copy Omarchy
/// keeps of the current theme covers the ones that came with the system and the
/// user's own alike.
pub fn current_colors_path() -> Option<PathBuf> {
    let set = |key: &str| std::env::var_os(key).filter(|v| !v.is_empty()).map(PathBuf::from);
    let home = set("HOME");
    let under = |xdg: &str, default: &str| set(xdg).or_else(|| home.as_ref().map(|h| h.join(default)));
    [under("XDG_STATE_HOME", ".local/state"), under("XDG_CONFIG_HOME", ".config")]
        .into_iter()
        .flatten()
        .map(|base| base.join("omarchy/current/theme/colors.toml"))
        .find(|path| path.is_file())
}

type Stamp = (PathBuf, SystemTime, u64);

fn stamp(path: &Path) -> Option<Stamp> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path).ok()?;
    Some((path.to_path_buf(), meta.modified().ok()?, meta.ino()))
}

/// Follows the theme and hands the layer a table whenever it has to change.
pub struct ThemeGrade {
    checked: Option<Instant>,
    seen: Option<Stamp>,
    palette: Option<Palette>,
    from: Vec<u8>,
    to: Vec<u8>,
    table: Vec<u8>,
    easing: Option<Instant>,
}

impl ThemeGrade {
    pub fn new() -> Self {
        Self { checked: None, seen: None, palette: None, from: vec![], to: vec![], table: vec![], easing: None }
    }

    /// The table to upload before the next frame, or `None` while it stands.
    pub fn update(&mut self, now: Instant) -> Option<&[u8]> {
        if self.checked.is_none_or(|at| now.duration_since(at) >= POLL) {
            self.checked = Some(now);
            // A theme being swapped in is briefly missing: keep the last one.
            if let Some(at) = current_colors_path().and_then(|path| stamp(&path)) {
                if self.seen.as_ref() != Some(&at) {
                    if let Ok(text) = std::fs::read_to_string(&at.0) {
                        self.seen = Some(at);
                        if let Some(palette) = Palette::from_theme(&crate::parse_theme_colors(&text)) {
                            self.set(palette, now);
                        }
                    }
                }
            }
        }
        let start = self.easing?;
        let t = now.duration_since(start).as_secs_f32() / EASE.as_secs_f32();
        if self.from.is_empty() || t >= 1. {
            self.easing = None;
            self.from = vec![];
            self.table = std::mem::take(&mut self.to);
        } else {
            let k = (t * t * (3. - 2. * t) * 256.) as i32;
            self.table.clear();
            self.table.extend(self.from.iter().zip(&self.to).map(|(&a, &b)| (a as i32 + ((b as i32 - a as i32) * k >> 8)) as u8));
        }
        Some(&self.table)
    }

    fn set(&mut self, palette: Palette, now: Instant) {
        if self.palette.as_ref() == Some(&palette) {
            return;
        }
        // Empty the first time: a scene starts in the theme's colors.
        self.from = self.table.clone();
        self.to = palette.table();
        self.palette = Some(palette);
        self.easing = Some(now);
    }

    /// Whether the colors are still on their way to another theme.
    #[cfg(test)]
    fn easing(&self) -> bool {
        self.easing.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn theme(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }
    fn dark() -> Vec<(String, String)> {
        theme(&[("background", "#1a1b26"), ("foreground", "#a9b1d6"), ("accent", "#7aa2f7"), ("red", "#f7768e"),
            ("yellow", "#e0af68"), ("green", "#9ece6a"), ("cyan", "#7dcfff"), ("blue", "#7aa2f7"), ("magenta", "#bb9af7")])
    }

    #[test]
    fn hues_land_on_the_themes_colors_and_greys_between_paper_and_ink() {
        let p = Palette::from_theme(&dark()).unwrap();
        let pure = [[1., 0., 0.], [1., 1., 0.], [0., 1., 0.], [0., 1., 1.], [0., 0., 1.], [1., 0., 1.]];
        for (c, want) in pure.into_iter().zip(p.hues) {
            assert!(p.map(c).iter().zip(want).all(|(a, b)| (a - b).abs() < 1e-5), "{c:?}");
        }
        assert_eq!(p.map([0.; 3]), p.paper);
        assert_eq!(p.map([1.; 3]), p.ink);
        let grey = p.map([0.5; 3]);
        assert!(luma(grey) > luma(p.paper) && luma(grey) < luma(p.ink));
    }

    #[test]
    fn brighter_stays_brighter_on_dark_themes_and_becomes_darker_ink_on_light_ones() {
        let light = theme(&[("background", "#eff1f5"), ("foreground", "#4c4f69"), ("red", "#d20f39"), ("yellow", "#df8e1d"),
            ("green", "#40a02b"), ("cyan", "#179299"), ("blue", "#1e66f5"), ("magenta", "#ea76cb")]);
        for (theme, sign) in [(dark(), 1.), (light, -1.)] {
            let p = Palette::from_theme(&theme).unwrap();
            for c in [[1., 0.2, 0.1], [0.1, 0.9, 1.], [0.8, 0.8, 0.8], [0.6, 0.1, 1.]] {
                let mut last = luma(p.map([0.; 3])) * sign;
                for step in 1..=10 {
                    let now = luma(p.map(c.map(|v: f32| v * step as f32 / 10.))) * sign;
                    assert!(now > last, "{c:?} step {step}: {now} after {last}");
                    last = now;
                }
            }
        }
    }

    #[test]
    fn ansi_names_stand_in_and_an_unusable_theme_changes_nothing() {
        let p = Palette::from_theme(&theme(&[("background", "#000000"), ("foreground", "#ffffff"), ("color1", "#ff0000"), ("accent", "#00ff00")])).unwrap();
        assert_eq!(p.map([1., 0., 0.]), [1., 0., 0.]);
        assert_eq!(p.map([0., 0., 1.]), [0., 1., 0.], "a color the theme lacks falls back to its accent");
        let grey = Palette::from_theme(&theme(&[("background", "#000000"), ("foreground", "#ffffff"), ("cyan", "#bebebe"), ("accent", "#ff8000")])).unwrap();
        assert_eq!(grey.map([0., 1., 1.]), [1., 128. / 255., 0.], "so does one it paints grey");
        assert!(Palette::from_theme(&theme(&[("foreground", "#ffffff")])).is_none());
        assert!(Palette::from_theme(&theme(&[("background", "nonsense"), ("foreground", "#ffffff")])).is_none());
    }

    #[test]
    fn the_first_theme_applies_at_once_and_the_next_one_eases_in() {
        let mut grade = ThemeGrade::new();
        let start = Instant::now();
        // Keep the user's real theme out of it.
        grade.checked = Some(start + Duration::from_secs(3600));
        let (a, b) = (Palette::from_theme(&dark()).unwrap(), Palette { paper: [0.; 3], ink: [1.; 3], hues: [[1.; 3]; 6], gamma: 1. });
        grade.set(a.clone(), start);
        assert_eq!(grade.update(start).unwrap(), a.table());
        assert!(!grade.easing() && grade.update(start).is_none());
        grade.set(a.clone(), start);
        assert!(!grade.easing(), "the same colors again are no change");
        grade.set(b.clone(), start);
        let half = grade.update(start + EASE / 2).unwrap().to_vec();
        assert!(half != a.table() && half != b.table() && grade.easing());
        assert_eq!(grade.update(start + EASE).unwrap(), b.table());
        assert!(!grade.easing() && grade.update(start + EASE).is_none());
    }
}
