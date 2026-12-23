//! rxcursor - fast SVG -> XCursor theme generator.
//!
//! Reads a Bibata-style `x.build.toml` cursor config, renders the referenced
//! SVGs with resvg in parallel, and writes a standard XCursor theme
//! (`cursors/` + `index.theme`) into the output directory.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process;

use rayon::prelude::*;
use resvg::tiny_skia;
use resvg::usvg;
use toml::Value;

const XCURSOR_IMAGE_TYPE: u32 = 0xfffd_0002;
const XCURSOR_FILE_VERSION: u32 = 0x0001_0000;
const XCURSOR_IMAGE_VERSION: u32 = 1;
const XCURSOR_IMAGE_HEADER_LEN: u32 = 36;

const DEFAULT_SIZES: [u32; 14] = [16, 20, 22, 24, 28, 32, 40, 48, 56, 64, 72, 80, 88, 96];
const DEFAULT_HOTSPOT: i64 = 128;
const DEFAULT_DELAY: i64 = 40;
const CANVAS_SIZE: f64 = 256.0;

struct Config {
    sizes: Vec<u32>,
    cursors: Vec<CursorSpec>,
}

struct CursorSpec {
    name: String,
    sources: Vec<PathBuf>,
    x_hotspot: i64,
    y_hotspot: i64,
    delay: i64,
    animated: bool,
    symlinks: Vec<String>,
}

struct BuiltCursor {
    name: String,
    symlinks: Vec<String>,
    data: Vec<u8>,
}

/// Compare names the way the Python generator does: digit runs numerically.
fn natural_cmp(a: &str, b: &str) -> Ordering {
    let mut ai = a.char_indices().peekable();
    let mut bi = b.char_indices().peekable();

    loop {
        let ac = ai.peek().map(|(_, c)| *c);
        let bc = bi.peek().map(|(_, c)| *c);
        match (ac, bc) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(ca), Some(cb)) => {
                if ca.is_ascii_digit() && cb.is_ascii_digit() {
                    let (a_start, _) = ai.peek().copied().unwrap();
                    let (b_start, _) = bi.peek().copied().unwrap();
                    while matches!(ai.peek(), Some((_, c)) if c.is_ascii_digit()) {
                        ai.next();
                    }
                    while matches!(bi.peek(), Some((_, c)) if c.is_ascii_digit()) {
                        bi.next();
                    }
                    let a_end = ai.peek().map(|(i, _)| *i).unwrap_or(a.len());
                    let b_end = bi.peek().map(|(i, _)| *i).unwrap_or(b.len());
                    let a_num: u64 = a[a_start..a_end].parse().unwrap_or(u64::MAX);
                    let b_num: u64 = b[b_start..b_end].parse().unwrap_or(u64::MAX);
                    match a_num.cmp(&b_num) {
                        Ordering::Equal => {}
                        other => return other,
                    }
                } else {
                    ai.next();
                    bi.next();
                    let la = ca.to_ascii_lowercase();
                    let lb = cb.to_ascii_lowercase();
                    match la.cmp(&lb).then(ca.cmp(&cb)) {
                        Ordering::Equal => {}
                        other => return other,
                    }
                }
            }
        }
    }
}

fn natural_path_cmp(a: &Path, b: &Path) -> Ordering {
    let an = a.file_name().and_then(|s| s.to_str()).unwrap_or("");
    let bn = b.file_name().and_then(|s| s.to_str()).unwrap_or("");
    natural_cmp(an, bn).then_with(|| a.cmp(b))
}

fn collect_svg_dir(
    dir: &Path,
    visited: &mut HashSet<PathBuf>,
    out: &mut HashMap<PathBuf, PathBuf>,
) -> io::Result<()> {
    let canon = fs::canonicalize(dir)?;
    if !visited.insert(canon.clone()) {
        return Ok(());
    }

    let mut entries: Vec<PathBuf> = fs::read_dir(&canon)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .collect();
    entries.sort();

    for path in entries {
        let md = fs::metadata(&path)?;
        if md.is_dir() {
            collect_svg_dir(&path, visited, out)?;
        } else if path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("svg"))
            .unwrap_or(false)
        {
            let canon_file = fs::canonicalize(&path)?;
            out.entry(canon_file.clone()).or_insert(canon_file);
        }
    }
    Ok(())
}

fn all_svgs(root: &Path) -> io::Result<Vec<PathBuf>> {
    let mut visited = HashSet::new();
    let mut found = HashMap::new();
    collect_svg_dir(root, &mut visited, &mut found)?;

    let mut files: Vec<PathBuf> = found.into_values().collect();
    files.sort_by(|a, b| natural_path_cmp(a, b));
    Ok(files)
}

fn svgs_in_dir(dir: &Path) -> io::Result<Vec<PathBuf>> {
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    all_svgs(dir)
}

fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star: Option<usize> = None;
    let mut match_at = 0usize;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            match_at = ti;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            match_at += 1;
            ti = match_at;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn find_sources(
    svg_root: &Path,
    all: &[PathBuf],
    cursor_name: &str,
    pattern: &str,
) -> io::Result<Vec<PathBuf>> {
    let stem = Path::new(pattern)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(pattern);

    if pattern.contains('*') || pattern.contains('?') {
        let frame_dir = svg_root.join(cursor_name);
        let frames = if frame_dir.is_dir() {
            svgs_in_dir(&frame_dir)?
        } else {
            Vec::new()
        };
        if !frames.is_empty() {
            return Ok(frames);
        }

        let glob = format!("{stem}.svg");
        let mut matched: Vec<PathBuf> = all
            .iter()
            .filter(|p| {
                p.file_name()
                    .and_then(|s| s.to_str())
                    .map(|n| glob_match(&glob, n))
                    .unwrap_or(false)
            })
            .cloned()
            .collect();
        matched.sort_by(|a, b| natural_path_cmp(a, b));
        return Ok(matched);
    }

    let expected = format!("{stem}.svg");
    let found = all
        .iter()
        .find(|p| p.file_name().and_then(|s| s.to_str()) == Some(expected.as_str()))
        .cloned();
    Ok(found.into_iter().collect())
}

fn get_i64(table: &toml::map::Map<String, Value>, key: &str) -> Option<i64> {
    table.get(key).and_then(Value::as_integer)
}

fn parse_config(config_path: &Path, svg_root: &Path) -> Result<Config, String> {
    let text = fs::read_to_string(config_path)
        .map_err(|e| format!("failed to read config {}: {e}", config_path.display()))?;
    let doc: Value = toml::from_str(&text).map_err(|e| format!("failed to parse config: {e}"))?;
    let cursors_table = doc
        .get("cursors")
        .and_then(Value::as_table)
        .ok_or_else(|| "config has no [cursors] table".to_string())?;

    let fallback = cursors_table
        .get("fallback_settings")
        .and_then(Value::as_table);

    let sizes: Vec<u32> = fallback
        .and_then(|f| f.get("x11_sizes"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_integer)
                .filter(|n| *n > 0 && *n <= 0x7fff)
                .map(|n| n as u32)
                .collect()
        })
        .filter(|v: &Vec<u32>| !v.is_empty())
        .unwrap_or_else(|| DEFAULT_SIZES.to_vec());

    let default_x_hotspot = fallback.and_then(|f| get_i64(f, "x_hotspot")).unwrap_or(DEFAULT_HOTSPOT);
    let default_y_hotspot = fallback.and_then(|f| get_i64(f, "y_hotspot")).unwrap_or(DEFAULT_HOTSPOT);
    let default_delay = fallback.and_then(|f| get_i64(f, "x11_delay")).unwrap_or(DEFAULT_DELAY);

    let all = all_svgs(svg_root).map_err(|e| format!("failed to walk SVG dir: {e}"))?;

    let mut cursors = Vec::new();
    let mut missing = Vec::new();

    for (key, entry) in cursors_table {
        if key == "fallback_settings" {
            continue;
        }
        let Some(table) = entry.as_table() else {
            continue;
        };
        let Some(pattern) = table.get("png").and_then(Value::as_str) else {
            continue;
        };

        let cursor_name = table
            .get("x11_name")
            .and_then(Value::as_str)
            .unwrap_or(key);

        if !cursor_name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
            || cursor_name.is_empty()
        {
            return Err(format!("unsupported cursor name: {cursor_name}"));
        }

        let sources = find_sources(svg_root, &all, cursor_name, pattern)
            .map_err(|e| format!("failed to find SVGs for {cursor_name}: {e}"))?;

        if sources.is_empty() {
            missing.push(format!("{cursor_name}: {pattern}"));
            continue;
        }

        let animated = pattern.contains('*') || pattern.contains('?') || sources.len() > 1;
        let symlinks = table
            .get("x11_symlinks")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect::<Vec<String>>()
            })
            .unwrap_or_default();

        for alias in &symlinks {
            if alias.is_empty()
                || !alias
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
            {
                return Err(format!("unsupported symlink name: {alias}"));
            }
        }

        cursors.push(CursorSpec {
            name: cursor_name.to_string(),
            sources,
            x_hotspot: get_i64(table, "x_hotspot").unwrap_or(default_x_hotspot),
            y_hotspot: get_i64(table, "y_hotspot").unwrap_or(default_y_hotspot),
            delay: get_i64(table, "x11_delay").unwrap_or(default_delay),
            animated,
            symlinks,
        });
    }

    if !missing.is_empty() {
        return Err(format!(
            "missing SVGs for {} cursors:\n  {}",
            missing.len(),
            missing.join("\n  ")
        ));
    }

    cursors.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(Config { sizes, cursors })
}

struct FrameImage {
    nominal: u32,
    width: u32,
    height: u32,
    xhot: u32,
    yhot: u32,
    delay: u32,
    pixels: Vec<u32>,
}

fn render_cursor(spec: &CursorSpec, sizes: &[u32]) -> Result<BuiltCursor, String> {
    let mut frames: Vec<FrameImage> = Vec::with_capacity(spec.sources.len() * sizes.len());

    for source in &spec.sources {
        let svg_data = fs::read_to_string(source)
            .map_err(|e| format!("failed to read {}: {e}", source.display()))?;
        let tree = usvg::Tree::from_str(
            &svg_data,
            &usvg::Options::default(),
            &usvg::Resolvers::default(),
        )
        .map_err(|e| format!("failed to parse {}: {e}", source.display()))?;
        let svg_w = tree.size().width() as f64;
        let svg_h = tree.size().height() as f64;
        if svg_w <= 0.0 || svg_h <= 0.0 {
            return Err(format!("invalid SVG size in {}", source.display()));
        }

        for &size in sizes {
            let mut pixmap = tiny_skia::Pixmap::new(size, size)
                .ok_or_else(|| format!("invalid pixmap size {size}"))?;
            let sx = size as f32 / svg_w as f32;
            let sy = size as f32 / svg_h as f32;
            resvg::render(
                &tree,
                tiny_skia::Transform::from_scale(sx, sy),
                &mut pixmap.as_mut(),
            );

            let scale = size as f64 / CANVAS_SIZE;
            let xhot = ((spec.x_hotspot as f64 * scale).round() as i64).clamp(0, size as i64 - 1);
            let yhot = ((spec.y_hotspot as f64 * scale).round() as i64).clamp(0, size as i64 - 1);
            let delay = if spec.animated {
                spec.delay.clamp(0, i64::from(u32::MAX)) as u32
            } else {
                0
            };

            let data = pixmap.data();
            let mut pixels = Vec::with_capacity((size * size) as usize);
            for px in data.chunks_exact(4) {
                let (r, g, b, a) = (px[0] as u32, px[1] as u32, px[2] as u32, px[3] as u32);
                pixels.push((a << 24) | (r << 16) | (g << 8) | b);
            }

            frames.push(FrameImage {
                nominal: size,
                width: size,
                height: size,
                xhot: xhot as u32,
                yhot: yhot as u32,
                delay,
                pixels,
            });
        }
    }

    // Size-major order keeps animation frames for each nominal size adjacent.
    let mut ordered: Vec<(usize, FrameImage)> = frames.into_iter().enumerate().collect();
    ordered.sort_by_key(|(idx, img)| (img.nominal, *idx));

    let data = encode_xcursor(ordered.iter().map(|(_, img)| img))
        .map_err(|e| format!("failed to encode {}: {e}", spec.name))?;

    Ok(BuiltCursor {
        name: spec.name.clone(),
        symlinks: spec.symlinks.clone(),
        data,
    })
}

fn put_u32(buf: &mut Vec<u8>, value: u32) {
    buf.extend_from_slice(&value.to_le_bytes());
}

fn encode_xcursor<'a>(
    images: impl ExactSizeIterator<Item = &'a FrameImage>,
) -> io::Result<Vec<u8>> {
    let count = images.len();
    if count == 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "no images"));
    }

    let header_size = 16u32;
    let mut toc = Vec::with_capacity(count * 12);
    let mut chunks = Vec::new();
    let mut offset = header_size + (count as u32) * 12;

    for img in images {
        put_u32(&mut toc, XCURSOR_IMAGE_TYPE);
        put_u32(&mut toc, img.nominal);
        put_u32(&mut toc, offset);

        put_u32(&mut chunks, XCURSOR_IMAGE_HEADER_LEN);
        put_u32(&mut chunks, XCURSOR_IMAGE_TYPE);
        put_u32(&mut chunks, img.nominal);
        put_u32(&mut chunks, XCURSOR_IMAGE_VERSION);
        put_u32(&mut chunks, img.width);
        put_u32(&mut chunks, img.height);
        put_u32(&mut chunks, img.xhot);
        put_u32(&mut chunks, img.yhot);
        put_u32(&mut chunks, img.delay);
        for &pixel in &img.pixels {
            put_u32(&mut chunks, pixel);
        }

        offset = offset
            .checked_add(XCURSOR_IMAGE_HEADER_LEN + img.width * img.height * 4)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "xcursor too large"))?;
    }

    let total = header_size as usize + toc.len() + chunks.len();
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(b"Xcur");
    put_u32(&mut out, header_size);
    put_u32(&mut out, XCURSOR_FILE_VERSION);
    put_u32(&mut out, count as u32);
    out.extend_from_slice(&toc);
    out.extend_from_slice(&chunks);
    Ok(out)
}

fn parse_args() -> Result<(PathBuf, PathBuf, String, PathBuf), String> {
    let args: Vec<String> = env::args().collect();
    let mut svg_dir = None;
    let mut config = None;
    let mut name = None;
    let mut output = None;
    let mut i = 1;

    while i < args.len() {
        let arg = &args[i];
        let value = |i: &mut usize| -> Result<String, String> {
            *i += 1;
            args.get(*i)
                .cloned()
                .ok_or_else(|| format!("missing value for {arg}"))
        };
        match arg.as_str() {
            "--svg-dir" => svg_dir = Some(PathBuf::from(value(&mut i)?)),
            "--config" => config = Some(PathBuf::from(value(&mut i)?)),
            "--name" => name = Some(value(&mut i)?),
            "--output" => output = Some(PathBuf::from(value(&mut i)?)),
            "--help" | "-h" => {
                println!(
                    "Usage: rxcursor --svg-dir <dir> --config <x.build.toml> --name <theme> --output <dir>"
                );
                process::exit(0);
            }
            other => return Err(format!("unknown argument: {other}")),
        }
        i += 1;
    }

    Ok((
        svg_dir.ok_or_else(|| "--svg-dir is required".to_string())?,
        config.ok_or_else(|| "--config is required".to_string())?,
        name.ok_or_else(|| "--name is required".to_string())?,
        output.ok_or_else(|| "--output is required".to_string())?,
    ))
}

fn run() -> Result<(), String> {
    let (svg_dir, config_path, name, output) = parse_args()?;
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
    {
        return Err("theme name contains unsupported characters".to_string());
    }

    let svg_root = fs::canonicalize(&svg_dir)
        .map_err(|e| format!("invalid svg dir {}: {e}", svg_dir.display()))?;
    let output = {
        let o = if output.is_absolute() {
            output
        } else {
            env::current_dir()
                .map_err(|e| format!("failed to get cwd: {e}"))?
                .join(output)
        };
        o
    };

    let cfg = parse_config(&config_path, &svg_root)?;
    println!(
        "Rendering {} cursors at {} size(s) with rxcursor...",
        cfg.cursors.len(),
        cfg.sizes.len()
    );

    let built: Vec<BuiltCursor> = cfg
        .cursors
        .par_iter()
        .map(|spec| render_cursor(spec, &cfg.sizes))
        .collect::<Result<Vec<_>, _>>()?;

    fs::create_dir_all(&output)
        .map_err(|e| format!("failed to create output {}: {e}", output.display()))?;

    let parent = output
        .parent()
        .ok_or_else(|| "output has no parent directory".to_string())?
        .to_path_buf();

    let pid = process::id();
    let stage = parent.join(format!(".{}.xcursor-stage-{pid}", name));
    let backup = parent.join(format!(".{}.xcursor-backup-{pid}", name));
    let _ = fs::remove_dir_all(&stage);
    let _ = fs::remove_dir_all(&backup);

    let result = (|| -> Result<(), String> {
        let cursors_dir = stage.join("cursors");
        fs::create_dir_all(&cursors_dir)
            .map_err(|e| format!("failed to create {}: {e}", cursors_dir.display()))?;

        for cursor in &built {
            fs::write(cursors_dir.join(&cursor.name), &cursor.data)
                .map_err(|e| format!("failed to write {}: {e}", cursor.name))?;
            #[cfg(unix)]
            for alias in &cursor.symlinks {
                std::os::unix::fs::symlink(&cursor.name, cursors_dir.join(alias))
                    .map_err(|e| format!("failed to create symlink {}: {e}", alias))?;
            }
        }

        let index = format!(
            "[Icon Theme]\nName={name}\nComment=Matugen-generated Bibata cursor theme\nInherits=Adwaita\n"
        );
        fs::write(stage.join("index.theme"), index)
            .map_err(|e| format!("failed to write index.theme: {e}"))?;

        let live_cursors = output.join("cursors");
        let had_old = live_cursors.exists();
        if had_old {
            fs::rename(&live_cursors, &backup)
                .map_err(|e| format!("failed to move old cursors aside: {e}"))?;
        }

        if let Err(e) = fs::rename(&cursors_dir, &live_cursors) {
            if had_old {
                let _ = fs::rename(&backup, &live_cursors);
            }
            return Err(format!("failed to install cursors directory: {e}"));
        }

        let index_live = output.join("index.theme");
        let index_stage = stage.join("index.theme");
        if index_live.exists() {
            let _ = fs::remove_file(&index_live);
        }
        fs::rename(&index_stage, &index_live)
            .map_err(|e| format!("failed to install index.theme: {e}"))?;

        let _ = fs::remove_dir_all(&backup);
        Ok(())
    })();

    let _ = fs::remove_dir_all(&stage);
    let _ = fs::remove_dir_all(&backup);
    result?;

    println!("Installed XCursor theme: {}", output.display());
    println!("  {} cursor file(s)", built.len());
    Ok(())
}

fn main() {
    if let Err(e) = run() {
        eprintln!("rxcursor: {e}");
        process::exit(1);
    }
}
