//! Fonts of the installed system, for the characters the brand's fonts do
//! not have: other scripts and emoji in an Agent Page. A font file is looked
//! for the first time a character needs one, and only read, never copied.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub const SYSTEM_FONTS: &str = "/usr/share/fonts";

/// What the search may cost.
const MAX_ENTRIES: usize = 5000;
const MAX_DEPTH: usize = 4;
const MAX_MISSES: usize = 64;

pub struct SystemFonts {
    dir: PathBuf,
    files: Option<Vec<PathBuf>>,
    /// Families already loaded, with the face that is used.
    loaded: Vec<(String, fontdb::ID)>,
    known: HashMap<(char, &'static str), Option<String>>,
    misses: usize,
}

/// Whether `c` starts a picture character.
pub fn is_emoji(c: char) -> bool {
    matches!(u32::from(c), 0x1F000..=0x1FBFF)
}

fn is_han(c: char) -> bool {
    matches!(u32::from(c), 0x2E80..=0x2FDF | 0x3000..=0x9FFF | 0xAC00..=0xD7AF | 0xF900..=0xFAFF | 0xFF00..=0xFFEF | 0x20000..=0x3FFFF)
}

/// The name a pan-CJK font gives the shapes of a language.
pub fn han_shapes(lang: Option<&str>, text: &str) -> &'static str {
    let lang = lang.unwrap_or("").to_ascii_lowercase();
    if lang.starts_with("ko") {
        "KR"
    } else if ["zh-tw", "zh-hant"].iter().any(|l| lang.starts_with(l)) {
        "TC"
    } else if lang.starts_with("zh-hk") {
        "HK"
    } else if lang.starts_with("zh") {
        "SC"
    } else if lang.starts_with("ja")
        || !text
            .chars()
            .any(|c| matches!(u32::from(c), 0xAC00..=0xD7AF))
    {
        "JP"
    } else {
        "KR"
    }
}

fn has(db: &fontdb::Database, id: fontdb::ID, c: char) -> bool {
    db.with_face_data(id, |data, index| {
        ttf_parser::Face::parse(data, index)
            .ok()
            .and_then(|f| f.glyph_index(c))
            .is_some_and(|g| g.0 != 0)
    })
    .unwrap_or(false)
}

impl SystemFonts {
    pub fn new(dir: &Path) -> SystemFonts {
        SystemFonts {
            dir: dir.to_path_buf(),
            files: None,
            loaded: Vec::new(),
            known: HashMap::new(),
            misses: 0,
        }
    }

    /// Whether a face came from here.
    pub fn is_loaded(&self, id: fontdb::ID) -> bool {
        self.loaded.iter().any(|(_, loaded)| *loaded == id)
    }

    /// The family that has `c`, loaded into `db`. `None`: the system has none.
    pub fn family(
        &mut self,
        db: &mut fontdb::Database,
        c: char,
        shapes: &'static str,
    ) -> Option<String> {
        let shapes = if is_han(c) { shapes } else { "" };
        if let Some(known) = self.known.get(&(c, shapes)) {
            return known.clone();
        }
        let found = self.find(db, c, shapes);
        if self.known.len() > 4096 {
            self.known.clear();
        }
        self.known.insert((c, shapes), found.clone());
        found
    }

    fn find(&mut self, db: &mut fontdb::Database, c: char, shapes: &str) -> Option<String> {
        let fits =
            |name: &str| shapes.is_empty() || !name.contains("CJK") || name.ends_with(shapes);
        let emoji = is_emoji(c);
        if let Some((name, _)) = self
            .loaded
            .iter()
            .find(|(name, id)| fits(name) && (!emoji || name.contains("Emoji")) && has(db, *id, c))
        {
            return Some(name.clone());
        }
        if self.misses >= MAX_MISSES {
            return None;
        }
        if self.files.is_none() {
            let mut files = Vec::new();
            let mut left = MAX_ENTRIES;
            list(&self.dir, 0, &mut left, &mut files);
            files.sort();
            self.files = Some(files);
        }
        let mut order: Vec<(u32, &PathBuf)> = self
            .files
            .iter()
            .flatten()
            .map(|p| (rank(p, emoji), p))
            .collect();
        order.sort();
        for (_, path) in order {
            let mut one = fontdb::Database::new();
            if one.load_font_file(path).is_err() {
                continue;
            }
            let mut faces: Vec<(bool, u32, String)> = one
                .faces()
                .filter(|f| has(&one, f.id, c))
                .filter_map(|f| {
                    let name = f.families.first()?.0.clone();
                    let plain = f.style == fontdb::Style::Normal && !name.contains("Mono");
                    Some((!(fits(&name) && plain), f.index, name))
                })
                .collect();
            faces.sort();
            let Some((_, index, name)) = faces.into_iter().next() else {
                continue;
            };
            let ids = db.load_font_source(fontdb::Source::File(path.clone()));
            let mut used = None;
            for id in ids {
                if db.face(id).is_some_and(|f| f.index == index) {
                    used = Some(id);
                } else {
                    db.remove_face(id);
                }
            }
            self.loaded.push((name.clone(), used?));
            return Some(name);
        }
        self.misses += 1;
        None
    }
}

/// Which file to try first: the common fonts of our systems, plain weights.
fn rank(path: &Path, emoji: bool) -> u32 {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let mut rank = 0;
    if name.contains("emoji") != emoji {
        rank += 8;
    }
    if !["noto", "droid", "dejavu", "free"]
        .iter()
        .any(|n| name.starts_with(n))
    {
        rank += 4;
    }
    if [
        "bold", "italic", "oblique", "light", "thin", "black", "mono", "medium",
    ]
    .iter()
    .any(|w| name.contains(w))
    {
        rank += 2;
    }
    if name.contains("serif") {
        rank += 1;
    }
    rank
}

fn list(dir: &Path, depth: usize, left: &mut usize, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        if *left == 0 {
            return;
        }
        *left -= 1;
        if path.is_dir() {
            if depth < MAX_DEPTH {
                list(&path, depth + 1, left, out);
            }
        } else if path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
            matches!(
                e.to_ascii_lowercase().as_str(),
                "ttf" | "otf" | "ttc" | "otc"
            )
        }) {
            out.push(path);
        }
    }
}
