//! Pixel diff (screenshots) and structural diff (UI trees, render-free).

use std::collections::BTreeMap;
use std::io::Cursor;

use anyhow::{bail, Context, Result};
use image::{imageops, ImageFormat, Rgba, RgbaImage};
use serde::{Deserialize, Serialize};

use crate::config::DiffDefaults;
use crate::model::UiNode;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DiffOptions {
    /// Percent of the height removed from the top of each image (status bars, URL bars).
    pub crop_top_pct: f64,
    /// Percent of the height removed from the bottom of each image (home indicators, nav bars).
    pub crop_bottom_pct: f64,
    /// Max per-channel difference still counted as equal.
    pub tolerance: u8,
    /// Resize the right image to the left image's size before comparing.
    /// Without it, the area outside the overlap counts as different.
    pub normalize_size: bool,
}

impl Default for DiffOptions {
    fn default() -> Self {
        DiffDefaults::default().into()
    }
}

impl From<DiffDefaults> for DiffOptions {
    fn from(d: DiffDefaults) -> Self {
        Self {
            crop_top_pct: d.crop_top_pct,
            crop_bottom_pct: d.crop_bottom_pct,
            tolerance: d.tolerance,
            normalize_size: d.normalize_size,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PixelDiff {
    pub width: u32,
    pub height: u32,
    pub diff_pixels: u64,
    pub total_pixels: u64,
    /// 0–100.
    pub diff_pct: f64,
    /// Left image dimmed to grey with differing pixels in red.
    #[serde(skip)]
    pub highlight_png: Vec<u8>,
}

pub fn decode_png(bytes: &[u8]) -> Result<RgbaImage> {
    Ok(image::load_from_memory_with_format(bytes, ImageFormat::Png).context("decoding PNG")?.to_rgba8())
}

pub fn encode_png(img: &RgbaImage) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    img.write_to(&mut Cursor::new(&mut buf), ImageFormat::Png).context("encoding PNG")?;
    Ok(buf)
}

fn crop_vertical(img: &RgbaImage, top_pct: f64, bottom_pct: f64) -> Result<RgbaImage> {
    if !(0.0..100.0).contains(&top_pct) || !(0.0..100.0).contains(&bottom_pct) || top_pct + bottom_pct >= 100.0 {
        bail!("crop percentages must be in [0,100) and sum below 100 (got top {top_pct}, bottom {bottom_pct})");
    }
    let h = img.height();
    let top = ((h as f64) * top_pct / 100.0).round() as u32;
    let bottom = ((h as f64) * bottom_pct / 100.0).round() as u32;
    let new_h = h.saturating_sub(top + bottom).max(1);
    Ok(imageops::crop_imm(img, 0, top.min(h - 1), img.width(), new_h).to_image())
}

fn differs(a: &Rgba<u8>, b: &Rgba<u8>, tolerance: u8) -> bool {
    a.0.iter().zip(b.0.iter()).any(|(x, y)| x.abs_diff(*y) > tolerance)
}

/// Compare two PNGs.
pub fn diff_images(left_png: &[u8], right_png: &[u8], opts: &DiffOptions) -> Result<PixelDiff> {
    let left = crop_vertical(&decode_png(left_png)?, opts.crop_top_pct, opts.crop_bottom_pct)?;
    let mut right = crop_vertical(&decode_png(right_png)?, opts.crop_top_pct, opts.crop_bottom_pct)?;
    if opts.normalize_size && right.dimensions() != left.dimensions() {
        right = imageops::resize(&right, left.width(), left.height(), imageops::FilterType::Triangle);
    }
    let width = left.width().max(right.width());
    let height = left.height().max(right.height());
    let mut out = RgbaImage::new(width, height);
    let mut diff_pixels = 0u64;
    let red = Rgba([255, 0, 0, 255]);
    for y in 0..height {
        for x in 0..width {
            let l = (x < left.width() && y < left.height()).then(|| left.get_pixel(x, y));
            let r = (x < right.width() && y < right.height()).then(|| right.get_pixel(x, y));
            let px = match (l, r) {
                (Some(a), Some(b)) if !differs(a, b, opts.tolerance) => {
                    let g = ((u16::from(a[0]) * 3 + u16::from(a[1]) * 6 + u16::from(a[2])) / 10) as u8;
                    let dim = 160 + g / 3;
                    Rgba([dim, dim, dim, 255])
                }
                _ => {
                    diff_pixels += 1;
                    red
                }
            };
            out.put_pixel(x, y, px);
        }
    }
    let total_pixels = u64::from(width) * u64::from(height);
    let diff_pct = if total_pixels == 0 { 0.0 } else { diff_pixels as f64 * 100.0 / total_pixels as f64 };
    Ok(PixelDiff { width, height, diff_pixels, total_pixels, diff_pct, highlight_png: encode_png(&out)? })
}

#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct StructureOptions {
    /// Prefix each entry with a normalised role (`button:Sign in`).
    /// Off by default: roles differ between platforms more than text does.
    pub include_roles: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StructureDiff {
    pub only_in_left: Vec<String>,
    pub only_in_right: Vec<String>,
    pub common_count: usize,
    /// Multiset Jaccard similarity in [0,1]; two empty trees are 1.0.
    pub similarity_ratio: f64,
    pub left_count: usize,
    pub right_count: usize,
}

/// Map platform roles onto a small shared vocabulary.
pub fn normalize_role(role: &str) -> &'static str {
    let r = role.to_ascii_lowercase();
    let r = r.rsplit(['.', ':']).next().unwrap_or("");
    match r {
        "button" | "imagebutton" | "menuitem" | "tab" | "switch" | "togglebutton" => "button",
        "a" | "link" => "link",
        "textbox" | "input" | "textarea" | "edittext" | "textfield" | "searchbox" | "combobox" | "securetextfield" => {
            "textbox"
        }
        "img" | "image" | "imageview" | "icon" => "image",
        "checkbox" | "radio" | "radiobutton" => "checkbox",
        "heading" | "header" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => "heading",
        "text" | "statictext" | "textview" | "label" | "paragraph" | "p" | "span" => "text",
        _ => "other",
    }
}

fn normalize_text(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

/// The multiset a tree is compared by: one entry per distinct label/text of each node.
pub fn structure_keys(root: &UiNode, opts: &StructureOptions) -> BTreeMap<String, usize> {
    let mut keys = BTreeMap::new();
    for n in root.walk() {
        let label = normalize_text(&n.label);
        let text = normalize_text(&n.text);
        let mut names = Vec::new();
        if !label.is_empty() {
            names.push(label);
        }
        if !text.is_empty() && !names.contains(&text) {
            names.push(text);
        }
        for name in names {
            let key = if opts.include_roles { format!("{}:{name}", normalize_role(&n.role)) } else { name };
            *keys.entry(key).or_insert(0) += 1;
        }
    }
    keys
}

/// Compare two UI trees by their visible text / labels. No pixels involved.
pub fn diff_structure(left: &UiNode, right: &UiNode, opts: &StructureOptions) -> StructureDiff {
    let l = structure_keys(left, opts);
    let r = structure_keys(right, opts);
    let mut only_in_left = Vec::new();
    let mut only_in_right = Vec::new();
    let mut common = 0usize;
    for (k, &lc) in &l {
        let rc = r.get(k).copied().unwrap_or(0);
        common += lc.min(rc);
        for _ in rc..lc {
            only_in_left.push(k.clone());
        }
    }
    for (k, &rc) in &r {
        let lc = l.get(k).copied().unwrap_or(0);
        for _ in lc..rc {
            only_in_right.push(k.clone());
        }
    }
    let left_count: usize = l.values().sum();
    let right_count: usize = r.values().sum();
    let union = left_count + right_count - common;
    let similarity_ratio = if union == 0 { 1.0 } else { common as f64 / union as f64 };
    StructureDiff { only_in_left, only_in_right, common_count: common, similarity_ratio, left_count, right_count }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Bounds;

    fn solid(w: u32, h: u32, c: [u8; 4]) -> RgbaImage {
        RgbaImage::from_pixel(w, h, Rgba(c))
    }

    fn png(img: &RgbaImage) -> Vec<u8> {
        encode_png(img).unwrap()
    }

    #[test]
    fn identical_images_have_no_diff() {
        let a = png(&solid(10, 10, [10, 20, 30, 255]));
        let d = diff_images(&a, &a, &DiffOptions::default()).unwrap();
        assert_eq!((d.diff_pixels, d.total_pixels, d.diff_pct), (0, 100, 0.0));
        assert_eq!(decode_png(&d.highlight_png).unwrap().dimensions(), (10, 10));
    }

    #[test]
    fn tolerance_absorbs_small_changes() {
        let a = png(&solid(4, 4, [100, 100, 100, 255]));
        let b = png(&solid(4, 4, [112, 100, 100, 255]));
        assert_eq!(diff_images(&a, &b, &DiffOptions::default()).unwrap().diff_pixels, 0);
        let strict = DiffOptions { tolerance: 11, ..Default::default() };
        assert_eq!(diff_images(&a, &b, &strict).unwrap().diff_pixels, 16);
    }

    #[test]
    fn counts_changed_region_and_highlights_it() {
        let a = solid(10, 10, [0, 0, 0, 255]);
        let mut b = a.clone();
        for y in 0..5 {
            for x in 0..2 {
                b.put_pixel(x, y, Rgba([255, 255, 255, 255]));
            }
        }
        let d = diff_images(&png(&a), &png(&b), &DiffOptions::default()).unwrap();
        assert_eq!(d.diff_pixels, 10);
        assert!((d.diff_pct - 10.0).abs() < 1e-9);
        let hl = decode_png(&d.highlight_png).unwrap();
        assert_eq!(hl.get_pixel(0, 0), &Rgba([255, 0, 0, 255]));
        assert_ne!(hl.get_pixel(9, 9), &Rgba([255, 0, 0, 255]));
    }

    #[test]
    fn crop_removes_status_and_nav_bars() {
        // Top 10 rows and bottom 10 rows differ, the middle 80 rows match.
        let a = solid(10, 100, [50, 50, 50, 255]);
        let mut b = a.clone();
        for x in 0..10 {
            for y in (0..10).chain(90..100) {
                b.put_pixel(x, y, Rgba([255, 255, 0, 255]));
            }
        }
        let plain = diff_images(&png(&a), &png(&b), &DiffOptions::default()).unwrap();
        assert_eq!(plain.diff_pixels, 200);
        let cropped = DiffOptions { crop_top_pct: 10.0, crop_bottom_pct: 10.0, ..Default::default() };
        let d = diff_images(&png(&a), &png(&b), &cropped).unwrap();
        assert_eq!((d.width, d.height, d.diff_pixels), (10, 80, 0));
        let bad = DiffOptions { crop_top_pct: 60.0, crop_bottom_pct: 40.0, ..Default::default() };
        assert!(diff_images(&png(&a), &png(&b), &bad).is_err());
    }

    #[test]
    fn different_resolutions_normalize_or_count_overhang() {
        // Same picture at 1x and 2x.
        let small = solid(10, 20, [0, 128, 255, 255]);
        let big = solid(20, 40, [0, 128, 255, 255]);
        let d = diff_images(&png(&small), &png(&big), &DiffOptions::default()).unwrap();
        assert_eq!((d.width, d.height, d.diff_pixels), (10, 20, 0));

        let raw = DiffOptions { normalize_size: false, ..Default::default() };
        let d = diff_images(&png(&small), &png(&big), &raw).unwrap();
        assert_eq!((d.width, d.height), (20, 40));
        assert_eq!(d.diff_pixels, 800 - 200);
        assert!((d.diff_pct - 75.0).abs() < 1e-9);
    }

    #[test]
    fn rejects_non_png() {
        assert!(diff_images(b"nope", b"nope", &DiffOptions::default()).is_err());
    }

    fn n(role: &str, label: &str, text: &str, children: Vec<UiNode>) -> UiNode {
        UiNode {
            id: String::new(),
            role: role.into(),
            label: label.into(),
            text: text.into(),
            bounds: Bounds::default(),
            children,
        }
    }

    #[test]
    fn structure_diff_reports_missing_and_extra_text() {
        let web = n(
            "main",
            "",
            "",
            vec![
                n("heading", "", "Welcome  back", vec![]),
                n("button", "Sign in", "", vec![]),
                n("link", "", "Forgot password?", vec![]),
            ],
        );
        let android = n(
            "android.widget.FrameLayout",
            "",
            "",
            vec![
                n("android.widget.TextView", "", "welcome back", vec![]),
                n("android.widget.Button", "", "Sign in", vec![]),
                n("android.widget.TextView", "", "Create account", vec![]),
            ],
        );
        let d = diff_structure(&web, &android, &StructureOptions::default());
        assert_eq!(d.common_count, 2);
        assert_eq!(d.only_in_left, ["forgot password?"]);
        assert_eq!(d.only_in_right, ["create account"]);
        assert!((d.similarity_ratio - 0.5).abs() < 1e-9);

        let with_roles = diff_structure(&web, &android, &StructureOptions { include_roles: true });
        // heading vs text role no longer match; button matches across platforms.
        assert!(with_roles.only_in_left.contains(&"heading:welcome back".to_string()));
        assert!(!with_roles.only_in_left.contains(&"button:sign in".to_string()));
    }

    #[test]
    fn structure_diff_counts_duplicates_and_empties() {
        let a = n("list", "", "", vec![n("text", "", "Item", vec![]), n("text", "", "Item", vec![])]);
        let b = n("list", "", "", vec![n("text", "", "Item", vec![])]);
        let d = diff_structure(&a, &b, &StructureOptions::default());
        assert_eq!((d.common_count, d.only_in_left.len(), d.only_in_right.len()), (1, 1, 0));
        let empty = n("root", "", "", vec![]);
        assert_eq!(diff_structure(&empty, &empty, &StructureOptions::default()).similarity_ratio, 1.0);
        assert_eq!(diff_structure(&a, &a, &StructureOptions::default()).similarity_ratio, 1.0);
    }

    #[test]
    fn structure_diff_is_fast_on_large_trees() {
        let big = n("root", "", "", (0..5000).map(|i| n("text", "", &format!("row {i}"), vec![])).collect());
        let start = std::time::Instant::now();
        let d = diff_structure(&big, &big, &StructureOptions::default());
        assert_eq!(d.common_count, 5000);
        // Generous bound for unoptimised test builds on a loaded machine.
        assert!(start.elapsed().as_millis() < 2000);
    }

    #[test]
    fn role_normalization() {
        assert_eq!(normalize_role("android.widget.Button"), "button");
        assert_eq!(normalize_role("XCUIElementType:Button"), "button");
        assert_eq!(normalize_role("EditText"), "textbox");
        assert_eq!(normalize_role("h2"), "heading");
        assert_eq!(normalize_role("div"), "other");
    }
}
