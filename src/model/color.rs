use egui::Color32;

/// Average channel brightness the treemap renderer's lighting is tuned for.
pub const PALETTE_BRIGHTNESS: f64 = 0.6;

/// Color for entries deleted since an earlier scan.
pub const DELETED: Color32 = Color32::from_rgb(220, 50, 50);

/// Color for entries added since the baseline scan.
pub const ADDED: Color32 = Color32::from_rgb(40, 180, 70);

const DIR_COLOR: Color32 = Color32::from_rgb(100, 100, 100);

/// File categories: (name, hue in degrees, lowercase extensions most common first).
/// Hues are 36 degrees apart; an extension's list position picks its shade.
#[rustfmt::skip]
const CATEGORIES: &[(&str, f32, &[&str])] = &[
    // Blue
    ("Video", 234.0, &["mp4", "mov", "mkv", "avi", "webm", "m4v", "wmv", "flv", "mpg"]),
    // Orange-red
    ("Image", 18.0, &[
        "jpg", "png", "heic", "jpeg", "gif", "webp", "tiff", "psd", "svg", "raw", "dng", "cr2",
        "nef", "bmp", "ico", "tif",
    ]),
    // Magenta
    ("Audio", 306.0, &["mp3", "m4a", "flac", "wav", "aac", "ogg", "opus", "aiff", "mid"]),
    // Amber
    ("Archive", 54.0, &[
        "zip", "7z", "rar", "tar", "gz", "xz", "zst", "bz2", "dmg", "iso", "tgz", "pkg", "xip",
    ]),
    // Green
    ("Source", 126.0, &[
        "c", "h", "rs", "py", "cpp", "js", "ts", "go", "hpp", "java", "swift", "cc", "m", "sh",
        "kt", "rb", "lua", "s",
    ]),
    // Teal
    ("Build output", 162.0, &[
        "o", "a", "dylib", "so", "rlib", "rmeta", "bin", "d", "wasm", "jar", "class", "pyc",
        "exe", "dll", "obj", "lib",
    ]),
    // Cyan
    ("Data", 198.0, &[
        "json", "db", "sqlite", "log", "csv", "xml", "plist", "yaml", "yml", "i64", "idb",
        "parquet", "npy",
    ]),
    // Violet
    ("Documents", 270.0, &[
        "pdf", "txt", "md", "html", "docx", "epub", "rtf", "pages", "xlsx", "pptx", "key",
        "doc", "xls", "ppt",
    ]),
    // Rose
    ("No extension", 342.0, &["(no ext)"]),
];

/// Category for extensions not in any list (yellow-green); shade picked by hash.
const OTHER: &str = "Other";
const OTHER_HUE: f32 = 90.0;

/// Shade variants: (hue offset, saturation, lightness). Variants differ mostly in
/// tone; hue offsets stay within +/-8 so shades don't drift into the neighbouring
/// category's 36-degree band. Lightness is capped so the treemap's lighting
/// doesn't wash light shades out to white.
const SHADES: [(f32, f32, f32); 9] = [
    (0.0, 0.75, 0.50),
    (0.0, 0.75, 0.64),
    (0.0, 0.75, 0.36),
    (0.0, 0.40, 0.50),
    (8.0, 0.75, 0.50),
    (-8.0, 0.75, 0.50),
    (0.0, 0.40, 0.64),
    (8.0, 0.75, 0.64),
    (-8.0, 0.75, 0.36),
];

/// Category name and stable color for a file extension, independent of scan contents.
pub fn classify(ext: &str) -> (&'static str, Color32) {
    let lower = ext.to_ascii_lowercase();
    for &(name, hue, exts) in CATEGORIES {
        if let Some(i) = exts.iter().position(|&e| e == lower) {
            let (dh, s, l) = SHADES[i % SHADES.len()];
            return (name, hsl(hue + dh, s, l));
        }
    }
    // FNV-1a: fixed across runs and Rust versions, unlike std's hasher.
    let mut h: u32 = 0x811c_9dc5;
    for b in lower.bytes() {
        h = (h ^ b as u32).wrapping_mul(0x0100_0193);
    }
    let (dh, s, l) = SHADES[h as usize % SHADES.len()];
    (OTHER, hsl(OTHER_HUE + dh, s, l))
}

fn hsl(h: f32, s: f32, l: f32) -> Color32 {
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let hp = h.rem_euclid(360.0) / 60.0;
    let x = c * (1.0 - (hp % 2.0 - 1.0).abs());
    let (r, g, b) = match hp as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = l - c / 2.0;
    let to_u8 = |v: f32| ((v + m) * 255.0).round() as u8;
    Color32::from_rgb(to_u8(r), to_u8(g), to_u8(b))
}

/// Per-scan cache of extension colors, so the treemap avoids the category lookup per leaf.
pub struct ColorMap {
    map: std::collections::HashMap<Box<str>, Color32>,
}

impl ColorMap {
    pub fn from_extensions(extensions: &[(Box<str>, u64)]) -> Self {
        let map = extensions
            .iter()
            .map(|(ext, _)| (ext.clone(), classify(ext).1))
            .collect();
        Self { map }
    }

    /// Treemap base color for an extension; empty extension means a directory.
    pub fn get_treemap(&self, extension: &str) -> Color32 {
        if extension.is_empty() {
            return DIR_COLOR;
        }
        // Extensions only on deleted entries aren't in this scan's map.
        self.map
            .get(extension)
            .copied()
            .unwrap_or_else(|| classify(extension).1)
    }
}
