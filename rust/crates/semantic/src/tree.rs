use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::Path;

use crate::discovery::is_ignored_dir;

const MAX_FILES_PER_FOLDER: usize = 25;
/// Skip reading giant files (e.g. 200 MB Figma JSON dumps) when counting lines in `workspace tree`.
const MAX_LINE_COUNT_BYTES: u64 = 2 * 1024 * 1024;

/// Renders a compact, progressive workspace tree in <20ms without launching any compiler.
pub fn render_tree(anchor_root: &Path, target: Option<&Path>, depth: usize) -> String {
    let start_dir = target.filter(|p| p.is_dir()).unwrap_or(anchor_root);
    let mut out = String::new();
    append_folder(&mut out, start_dir, depth, 0);
    out.trim_end().to_string()
}

fn append_folder(out: &mut String, dir: &Path, depth: usize, indent: usize) {
    let pad = "  ".repeat(indent);
    let name = dir
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| dir.display().to_string());
    out.push_str(&format!("{pad}{name}/\n"));
    if depth == 0 {
        return;
    }

    let entries = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) => {
            out.push_str(&format!("{pad}  ! {e}\n"));
            return;
        }
    };

    let mut dirs = Vec::new();
    let mut plain_files = Vec::new();
    let mut assets: BTreeMap<String, usize> = BTreeMap::new();
    let mut lockfiles = 0usize;

    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        let fname = entry.file_name().to_string_lossy().to_string();
        if ft.is_dir() {
            if !is_ignored_dir(&fname) {
                dirs.push((fname, entry.path()));
            }
            continue;
        }
        if is_noise_file(&fname) {
            continue;
        }
        if is_lockfile(&fname) {
            lockfiles += 1;
            continue;
        }
        if let Some(asset_ext) = asset_extension(&fname) {
            *assets.entry(asset_ext).or_insert(0) += 1;
            continue;
        }
        plain_files.push((fname, entry.path()));
    }

    if !assets.is_empty() {
        let folded: Vec<String> = assets
            .iter()
            .map(|(ext, count)| format!("{count} {ext}"))
            .collect();
        out.push_str(&format!("{pad}  [{}]\n", folded.join(", ")));
    }
    if lockfiles > 0 {
        out.push_str(&format!("{pad}  [lockfile] ({lockfiles} files)\n"));
    }

    plain_files.sort_by_key(|a| a.0.to_ascii_lowercase());
    for (fname, path) in plain_files.iter().take(MAX_FILES_PER_FOLDER) {
        if is_code_file(fname) {
            match fast_count_lines(path) {
                LineCount::Lines(lines) => {
                    let warn = if lines > 800 {
                        " [OVERSIZED]"
                    } else if lines > 400 {
                        " [large]"
                    } else {
                        ""
                    };
                    out.push_str(&format!("{pad}  {fname} ({lines} lines{warn})\n"));
                }
                LineCount::OversizedBytes(bytes) => {
                    let mb = bytes as f64 / (1024.0 * 1024.0);
                    out.push_str(&format!("{pad}  {fname} ({mb:.1} MB [OVERSIZED])\n"));
                }
            }
        } else {
            out.push_str(&format!("{pad}  {fname}\n"));
        }
    }
    if plain_files.len() > MAX_FILES_PER_FOLDER {
        let rem = plain_files.len() - MAX_FILES_PER_FOLDER;
        out.push_str(&format!(
            "{pad}  ... (+{rem} more files; narrow target)\n"
        ));
    }

    dirs.sort_by_key(|a| a.0.to_ascii_lowercase());
    for (_, child_path) in dirs {
        append_folder(out, &child_path, depth - 1, indent + 1);
    }
}

fn is_noise_file(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    matches!(lower.as_str(), "thumbs.db" | ".ds_store" | "desktop.ini")
        || lower.ends_with(".log")
        || lower.ends_with(".map")
        || lower.ends_with(".tmp")
        || lower.ends_with(".suo")
        || lower.ends_with(".user")
}

fn is_lockfile(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "package-lock.json" | "pnpm-lock.yaml" | "yarn.lock"
    )
}

fn asset_extension(name: &str) -> Option<String> {
    let ext = Path::new(name)
        .extension()?
        .to_string_lossy()
        .to_ascii_lowercase();
    if matches!(
        ext.as_str(),
        "rfa" | "dwg" | "rvt" | "png" | "jpg" | "jpeg" | "svg" | "ico" | "woff2" | "ttf" | "mkv" | "mp4"
    ) {
        Some(format!(".{ext}"))
    } else {
        None
    }
}

fn is_code_file(name: &str) -> bool {
    let Some(ext) = Path::new(name).extension() else {
        return false;
    };
    matches!(
        ext.to_string_lossy().to_ascii_lowercase().as_str(),
        "rs" | "cs" | "ts" | "tsx" | "js" | "jsx" | "xaml" | "axaml" | "html" | "css" | "json" | "toml"
    )
}

enum LineCount {
    Lines(usize),
    OversizedBytes(u64),
}

fn fast_count_lines(path: &Path) -> LineCount {
    let Ok(meta) = fs::metadata(path) else {
        return LineCount::Lines(0);
    };
    if meta.len() > MAX_LINE_COUNT_BYTES {
        return LineCount::OversizedBytes(meta.len());
    }
    let Ok(mut f) = File::open(path) else {
        return LineCount::Lines(0);
    };
    let mut buf = [0u8; 4096];
    let mut newlines = 0usize;
    let mut total_bytes = 0usize;
    while let Ok(n) = f.read(&mut buf) {
        if n == 0 {
            break;
        }
        total_bytes += n;
        newlines += buf[..n].iter().filter(|&&b| b == b'\n').count();
    }
    if total_bytes == 0 {
        LineCount::Lines(0)
    } else {
        LineCount::Lines(newlines + 1)
    }
}
