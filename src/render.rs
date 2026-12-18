use crate::{config::Profile, icons};
use anyhow::{Context, Result};
use image::{Rgb, RgbImage, RgbaImage};
use std::{cell::RefCell, path::PathBuf, sync::OnceLock};
use swash::{
    FontRef,
    scale::{Render, ScaleContext, Source},
    zeno::Format,
};
/// The key font. Glyphs are read from the font file when drawn, so this costs
/// about the file's size; rasterizers that pre-build every outline take ~19 MB
/// for DejaVu Sans Bold's 6,000 glyphs.
struct Font {
    data: Vec<u8>,
}
struct Metrics {
    xmin: i32,
    ymin: i32,
    width: usize,
    height: usize,
    advance_width: f32,
}
thread_local! {
    static SCALER: RefCell<ScaleContext> = RefCell::new(ScaleContext::new());
}
impl Font {
    fn new(data: Vec<u8>) -> Option<Self> {
        FontRef::from_index(&data, 0)?;
        Some(Self { data })
    }
    fn face(&self) -> Option<FontRef<'_>> {
        FontRef::from_index(&self.data, 0)
    }
    fn advance(&self, c: char, size: f32) -> f32 {
        self.face().map_or(0., |f| {
            f.glyph_metrics(&[])
                .scale(size)
                .advance_width(f.charmap().map(c))
        })
    }
    fn metrics(&self, c: char, size: f32) -> Metrics {
        Metrics {
            xmin: 0,
            ymin: 0,
            width: 0,
            height: 0,
            advance_width: self.advance(c, size),
        }
    }
    /// An 8-bit coverage mask of `c`, as rows of `width` bytes.
    fn rasterize(&self, c: char, size: f32) -> (Metrics, Vec<u8>) {
        let mut m = self.metrics(c, size);
        let Some(face) = self.face() else {
            return (m, vec![]);
        };
        let image = SCALER.with_borrow_mut(|ctx| {
            let mut scaler = ctx.builder(face).size(size).hint(false).build();
            Render::new(&[Source::Outline])
                .format(Format::Alpha)
                .render(&mut scaler, face.charmap().map(c))
        });
        let Some(image) = image.filter(|i| i.placement.width > 0) else {
            return (m, vec![]);
        };
        let p = image.placement;
        (m.xmin, m.width, m.height) = (p.left, p.width as usize, p.height as usize);
        // `top` is the bitmap's top edge above the baseline.
        m.ymin = p.top - p.height as i32;
        (m, image.data)
    }
}
static FONT: OnceLock<Font> = OnceLock::new();
fn font() -> Result<&'static Font> {
    if let Some(f) = FONT.get() {
        return Ok(f);
    }
    let known = ["dejavu-sans-fonts", "dejavu", "truetype/dejavu"]
        .map(|dir| PathBuf::from(format!("/usr/share/fonts/{dir}/DejaVuSans-Bold.ttf")));
    // Fontconfig finds a user-installed copy, e.g. under ~/.local/share/fonts
    // on an immutable system, or else the closest bold sans.
    for path in known.into_iter().chain(fc_match("DejaVu Sans:style=Bold")) {
        if let Ok(bytes) = std::fs::read(path)
            && let Some(f) = Font::new(bytes)
        {
            return Ok(FONT.get_or_init(|| f));
        }
    }
    anyhow::bail!("install DejaVu Sans Bold")
}
fn fc_match(pattern: &str) -> Option<PathBuf> {
    let out = std::process::Command::new("fc-match")
        .args(["-f", "%{file}", pattern])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    let path = PathBuf::from(String::from_utf8(out.stdout).ok()?.trim());
    path.is_file().then_some(path)
}
fn width(f: &Font, s: &str, size: f32) -> f32 {
    s.chars().map(|c| f.metrics(c, size).advance_width).sum()
}
const TEXT_SIZES: [f32; 8] = [20., 18., 16., 14., 12., 11., 10., 9.];
const LABEL_SIZES: [f32; 7] = [15., 14., 13., 12., 11., 10., 9.];
const ICON_ONLY: u32 = 88;
const ICON_WITH_LABEL: u32 = 70;
const LINE_GAP: i32 = 3;
/// Wrap `title` into at most `max_lines` lines of `max_w` px. Above the
/// smallest size, a word that doesn't fit or too many lines is a failure, so
/// the caller can try a smaller size; at 9 px the text is cut instead.
fn wrap(f: &Font, title: &str, size: f32, max_w: f32, max_lines: usize) -> Option<Vec<String>> {
    let mut lines = vec![String::new()];
    let mut len = 0.;
    for word in title.split_whitespace() {
        let w = width(f, word, size);
        if w > max_w && size > 9. {
            return None;
        }
        if len > 0. {
            let gap = width(f, " ", size);
            if len + w + gap > max_w {
                lines.push(String::new());
                len = 0.;
            } else {
                lines.last_mut()?.push(' ');
                len += gap;
            }
        }
        for c in word.chars() {
            let advance = f.metrics(c, size).advance_width;
            if len + advance > max_w {
                lines.push(String::new());
                len = 0.;
            }
            if lines.len() > max_lines {
                if size > 9. {
                    return None;
                }
                lines.truncate(max_lines);
                return Some(lines);
            }
            lines.last_mut()?.push(c);
            len += advance;
        }
    }
    Some(lines)
}
fn is_dark(rgb: [u8; 3]) -> bool {
    let [r, g, b] = rgb.map(f32::from);
    0.299 * r + 0.587 * g + 0.114 * b < 128.
}
fn blend(px: &mut Rgb<u8>, color: [u8; 3], a: u8) {
    for (b, c) in px.0.iter_mut().zip(color) {
        *b = ((u16::from(*b) * (255 - u16::from(a)) + u16::from(c) * u16::from(a)) / 255) as u8;
    }
}
/// Draw centred lines; `top` is the top of the first line.
fn draw_lines(img: &mut RgbImage, f: &Font, lines: &[String], size: f32, top: i32, fg: [u8; 3]) {
    let mut baseline = top + (size * 0.82) as i32;
    for line in lines {
        let mut x = (118. - width(f, line, size)) / 2.;
        for ch in line.chars() {
            let (m, mask) = f.rasterize(ch, size);
            for (i, a) in mask.into_iter().enumerate() {
                let u = (x.round() as i32 + m.xmin + (i % m.width) as i32) as u32;
                let v = (baseline - m.ymin - m.height as i32 + (i / m.width) as i32) as u32;
                if let Some(px) = img.get_pixel_mut_checked(u, v) {
                    blend(px, fg, a);
                }
            }
            x += m.advance_width;
        }
        baseline += size as i32 + LINE_GAP;
    }
}
fn block_height(lines: usize, size: f32) -> i32 {
    (size as i32 + LINE_GAP) * lines as i32 - LINE_GAP
}
/// An icon, with the key's title as a label of up to two lines under it.
fn icon_tile(f: &Font, [bg, fg]: Colors, icon: &RgbaImage, title: &str, b: u32) -> RgbImage {
    let mut img = RgbImage::from_pixel(118, 118, Rgb(bg));
    let (lines, size) = if title.is_empty() {
        (vec![], 0.)
    } else {
        LABEL_SIZES
            .iter()
            .find_map(|&s| wrap(f, title, s, 110., 2).map(|l| (l, s)))
            .unwrap_or_default()
    };
    let label = if lines.is_empty() {
        0
    } else {
        6 + block_height(lines.len(), size)
    };
    // Lay out against the full square box, not the icon's own height, so a
    // wide icon is centred in its slot and its label lines up with the
    // labels on square-icon keys.
    let top = (118 - (b as i32 + label)) / 2;
    let x0 = (118 - icon.width() as i32) / 2;
    let y0 = top + (b as i32 - icon.height() as i32) / 2;
    for (x, y, p) in icon.enumerate_pixels() {
        let [r, g, bl, a] = p.0;
        if let Some(px) = img.get_pixel_mut_checked((x0 + x as i32) as u32, (y0 + y as i32) as u32)
        {
            blend(px, [r, g, bl], a);
        }
    }
    draw_lines(&mut img, f, &lines, size, top + b as i32 + 6, fg);
    img
}
/// Background and text colors.
type Colors = [[u8; 3]; 2];
/// Colors of a `toggle:` key while it holds its chord down.
const HELD: Colors = [[40, 150, 70], [255; 3]];
pub fn tiles(profile: &Profile, page: usize) -> Result<Vec<Vec<u8>>> {
    tiles_held(profile, page, 0)
}
/// Like `tiles`, with the keys in the `held` bit mask (bit i = GRID_i)
/// highlighted as held `toggle:` keys.
pub fn tiles_held(profile: &Profile, page: usize, held: u16) -> Result<Vec<Vec<u8>>> {
    let f = font()?;
    let keys: Vec<_> = (0..9)
        .map(|i| {
            let colors = if held & (1 << i) != 0 {
                HELD
            } else {
                [profile.bg_color, profile.fg_color]
            };
            let dark = is_dark(colors[0]);
            let b = profile.page(page).get(&format!("GRID_{i}"));
            let title = b.map_or("", |b| b.title.trim());
            let box_size = if title.is_empty() {
                ICON_ONLY
            } else {
                ICON_WITH_LABEL
            };
            // A missing or broken icon falls back to a text key.
            let icon = b
                .filter(|b| !b.icon.trim().is_empty())
                .and_then(|b| icons::load(&b.icon, box_size, dark))
                .map(|img| (img, box_size));
            (title, icon, colors)
        })
        .collect();
    // Text keys share one font size, so the page looks even; icon keys size
    // their labels on their own.
    let (size, layouts) = TEXT_SIZES
        .into_iter()
        .find_map(|s| {
            keys.iter()
                .map(|(t, icon, _)| {
                    if icon.is_some() {
                        Some(vec![])
                    } else {
                        wrap(f, t, s, 106., 3)
                    }
                })
                .collect::<Option<Vec<_>>>()
                .map(|l| (s, l))
        })
        .context("layout failed")?;
    keys.into_iter()
        .zip(layouts)
        .map(|((title, icon, colors), lines)| {
            let img = match icon {
                Some((icon, b)) => icon_tile(f, colors, &icon, title, b),
                None => {
                    let mut img = RgbImage::from_pixel(118, 118, Rgb(colors[0]));
                    let top = (118 - block_height(lines.len(), size)) / 2;
                    draw_lines(&mut img, f, &lines, size, top, colors[1]);
                    img
                }
            };
            Ok(logilinux::encode(&img)?)
        })
        .collect()
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn lcd_dimensions_and_blanking() -> Result<()> {
        let mut p = Profile::default();
        p.keys.entry("GRID_4".into()).or_default().title = "Full Screen".into();
        p.extra_pages.push(Default::default());
        let a = tiles(&p, 0)?;
        let b = tiles(&p, 1)?;
        assert_eq!(a.len(), 9);
        assert_ne!(a[4], b[4]);
        for (i, tile) in b.iter().enumerate() {
            assert_eq!(tile, &a[0]);
            if i != 4 {
                assert_eq!(tile, &a[i]);
            }
            let img = image::load_from_memory(tile)?;
            assert_eq!((img.width(), img.height()), (118, 118));
        }
        Ok(())
    }
    #[test]
    fn whole_words() -> Result<()> {
        let f = font()?;
        assert!(wrap(f, "Fullscreen", 20., 106., 3).is_none());
        assert_eq!(
            wrap(f, "Fullscreen", 12., 106., 3),
            Some(vec!["Fullscreen".to_owned()])
        );
        assert!(wrap(f, &"W".repeat(512), 9., 106., 3).is_some_and(|l| l.len() == 3));
        Ok(())
    }
    #[test]
    fn icons_and_fallback() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let svg = dir.path().join("dot.svg");
        std::fs::write(
            &svg,
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"><circle cx="5" cy="5" r="5" fill="#0f0"/></svg>"##,
        )?;
        let mut p = Profile::default();
        let mut set = |key: &str, title: &str, icon: String| {
            let b = p.keys.entry(key.into()).or_default();
            b.title = title.into();
            b.icon = icon;
        };
        set("GRID_0", "", svg.display().to_string());
        set("GRID_1", "Play", svg.display().to_string());
        set(
            "GRID_2",
            "Play",
            dir.path().join("missing.png").display().to_string(),
        );
        set("GRID_3", "Play", String::new());
        let t = tiles(&p, 0)?;
        assert_eq!(t[2], t[3], "a missing icon falls back to the text key");
        assert_ne!(t[1], t[3]);
        let green = |tile: &[u8]| -> Result<usize> {
            let img = image::load_from_memory(tile)?.to_rgb8();
            Ok(img.pixels().filter(|p| p.0[1] > 200 && p.0[0] < 80).count())
        };
        // 88 px icon alone, 70 px with a label (JPEG blurs the edges).
        let (alone, labelled) = (green(&t[0])?, green(&t[1])?);
        assert!(
            alone > 5000 && labelled > 3000 && alone > labelled,
            "{alone} {labelled}"
        );
        Ok(())
    }
    #[test]
    fn held_toggle_keys() -> Result<()> {
        let mut p = Profile::default();
        for k in ["GRID_0", "GRID_1"] {
            p.keys.entry(k.into()).or_default().title = "Auto W".into();
        }
        let plain = tiles(&p, 0)?;
        let held = tiles_held(&p, 0, 0b10)?;
        assert_eq!(plain[0], held[0]);
        assert_ne!(plain[1], held[1]);
        let px = *image::load_from_memory(&held[1])?.to_rgb8().get_pixel(2, 2);
        assert!(px.0[1] > 130 && px.0[0] < 60, "{px:?}");
        Ok(())
    }
}
