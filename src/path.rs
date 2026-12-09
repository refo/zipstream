use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use globset::{Glob, GlobSet, GlobSetBuilder};

use crate::error::ZipstreamError;

pub const MAX_WRAPPER_NAME_LEN: usize = 255;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WrapMode {
    Auto,
    Always,
    Never,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StripMode {
    None,
    Count(u32),
    Auto,
}

/// Reject empty names, absolute paths, Windows drive prefixes, NUL bytes, and `..` traversal.
pub fn is_bad_filename(filename: &str) -> bool {
    if filename.is_empty() || filename.starts_with('/') || filename.starts_with('\\') {
        return true;
    }
    if filename.as_bytes().contains(&0) {
        return true;
    }
    let bytes = filename.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return true;
    }
    for part in filename.split(['/', '\\']) {
        if part == ".." {
            return true;
        }
    }
    false
}

/// Replace backslashes with forward slashes and collapse redundant slashes/`.` segments.
/// Preserves whether the entry represents a directory via a trailing `/` if `is_dir` is true.
pub fn normalize_entry_path(filename: &str, is_dir: bool) -> String {
    let mut parts = Vec::new();
    for part in filename.split(['/', '\\']) {
        if part.is_empty() || part == "." {
            continue;
        }
        parts.push(part);
    }
    let mut out = parts.join("/");
    if is_dir && !out.is_empty() {
        out.push('/');
    }
    out
}

/// Strip `n` leading `/` components from a normalized path.
/// Returns `None` if fewer than `n` components exist or nothing remains after stripping.
pub fn strip_components(path: &str, n: u32) -> Option<&str> {
    if n == 0 {
        let trimmed = path.trim_end_matches('/');
        if trimmed.is_empty() {
            return None;
        }
        return Some(path);
    }

    let mut remaining = path;
    for _ in 0..n {
        let idx = remaining.find('/')?;
        remaining = &remaining[idx + 1..];
    }
    if remaining.trim_end_matches('/').is_empty() {
        return None;
    }
    Some(remaining)
}

/// Return the first path component of a normalized path.
pub fn first_component(path: &str) -> &str {
    match path.find('/') {
        Some(idx) => &path[..idx],
        None => path,
    }
}

/// Compute how many leading single-child directories can be collapsed for `--unwrap` / `--strip-components auto`.
///
/// Collapses leading folders only while every remaining entry lies inside a single
/// directory AND at least one descendant exists inside that directory. Stops as soon
/// as a directory contains a file directly or >1 distinct child entry.
pub fn compute_auto_strip_depth(entries: &[(String, bool)]) -> u32 {
    if entries.is_empty() {
        return 0;
    }

    let mut depth: u32 = 0;
    loop {
        let mut single_root: Option<&str> = None;
        let mut has_descendant = false;

        for (path, is_dir) in entries {
            let trimmed = path.trim_end_matches('/');
            if trimmed.is_empty() {
                continue;
            }
            let parts: Vec<&str> = trimmed.split('/').collect();
            if parts.len() <= depth as usize {
                // This is an ancestor directory entry already stripped at a shallower level.
                continue;
            }
            let rest = &parts[depth as usize..];
            if rest.len() == 1 && !*is_dir {
                // A file exists directly at this level — cannot strip this level.
                return depth;
            }
            let head = rest[0];
            match single_root {
                None => single_root = Some(head),
                Some(existing) if existing != head => return depth,
                Some(_) => {}
            }
            if rest.len() > 1 {
                has_descendant = true;
            }
        }

        if single_root.is_some() && has_descendant {
            depth += 1;
        } else {
            return depth;
        }
    }
}

/// Count distinct top-level roots across normalized entries (after stripping).
pub fn has_multiple_roots(paths: &[String]) -> bool {
    let mut roots: HashSet<&str> = HashSet::new();
    for p in paths {
        let trimmed = p.trim_end_matches('/');
        if trimmed.is_empty() {
            continue;
        }
        roots.insert(first_component(trimmed));
        if roots.len() > 1 {
            return true;
        }
    }
    false
}

/// Compiled `--include` / `--exclude` glob matcher.
#[derive(Debug, Clone)]
pub struct PathFilter {
    include: Option<GlobSet>,
    exclude: Option<GlobSet>,
}

impl PathFilter {
    pub fn new(include_patterns: &[String], exclude_patterns: &[String]) -> Result<Self, ZipstreamError> {
        let include = if include_patterns.is_empty() {
            None
        } else {
            Some(build_globset(include_patterns)?)
        };
        let exclude = if exclude_patterns.is_empty() {
            None
        } else {
            Some(build_globset(exclude_patterns)?)
        };
        Ok(Self { include, exclude })
    }

    pub fn is_empty(&self) -> bool {
        self.include.is_none() && self.exclude.is_none()
    }

    pub fn matches(&self, normalized_path: &str) -> bool {
        let trimmed = normalized_path.trim_end_matches('/');
        if let Some(inc) = &self.include
            && !inc.is_match(trimmed)
            && !inc.is_match(normalized_path)
        {
            return false;
        }
        if let Some(exc) = &self.exclude
            && (exc.is_match(trimmed) || exc.is_match(normalized_path))
        {
            return false;
        }
        true
    }
}

fn build_globset(patterns: &[String]) -> Result<GlobSet, ZipstreamError> {
    let mut builder = GlobSetBuilder::new();
    for pat in patterns {
        let g = Glob::new(pat)
            .map_err(|e| ZipstreamError::Usage(format!("invalid glob pattern '{pat}': {e}")))?;
        builder.add(g);
        // If pattern has no '/', also match files/dirs at any depth (e.g. `*.mkv` matches `a/b/ep1.mkv`)
        if !pat.contains('/') {
            let nested = format!("**/{pat}");
            if let Ok(g2) = Glob::new(&nested) {
                builder.add(g2);
            }
        }
        // If pattern looks like a directory prefix (e.g. `Sample/`), also match everything under it
        if pat.ends_with('/') {
            let under = format!("{pat}**");
            if let Ok(g3) = Glob::new(&under) {
                builder.add(g3);
            }
            if !pat.trim_end_matches('/').contains('/') {
                let nested_under = format!("**/{pat}**");
                if let Ok(g4) = Glob::new(&nested_under) {
                    builder.add(g4);
                }
            }
        }
    }
    builder
        .build()
        .map_err(|e| ZipstreamError::Usage(format!("failed to compile glob patterns: {e}")))
}

/// Resolve a wrapper directory name using the v1 chain:
/// 1. `Content-Disposition` `filename=` (with `.zip`/`.ZIP` stripped)
/// 2. URL path basename (query/fragment removed, `.zip`/`.ZIP` stripped)
/// 3. UTC timestamp fallback `zipstream-YYYYMMDD-HHMMSS`
pub fn resolve_wrapper_name(
    url: &str,
    content_disposition: Option<&str>,
    now_unix_seconds: i64,
) -> String {
    if let Some(cd) = content_disposition {
        let raw = extract_cd_filename(cd);
        if !raw.is_empty() {
            let trimmed = strip_zip_suffix(raw);
            if let Some(sanitized) = sanitize_wrapper_name(trimmed) {
                return sanitized;
            }
        }
    }

    let url_base = url_basename(url);
    if !url_base.is_empty() {
        let trimmed = strip_zip_suffix(url_base);
        if let Some(sanitized) = sanitize_wrapper_name(trimmed) {
            return sanitized;
        }
    }

    format!("zipstream-{}", format_utc_timestamp(now_unix_seconds))
}

pub fn now_unix_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Howard Hinnant's civil-from-days algorithm (UTC, zero timezone-db dependency).
pub fn format_utc_timestamp(unix_seconds: i64) -> String {
    let secs = unix_seconds.max(0);
    let days = secs / 86_400;
    let rem = secs % 86_400;
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;
    let second = rem % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };

    format!("{year:04}{m:02}{d:02}-{hour:02}{minute:02}{second:02}")
}

pub fn strip_zip_suffix(name: &str) -> &str {
    if name.len() >= 4 && name[name.len() - 4..].eq_ignore_ascii_case(".zip") {
        &name[..name.len() - 4]
    } else {
        name
    }
}

pub fn url_basename(url: &str) -> &str {
    let s = url.split('#').next().unwrap_or(url);
    let s = s.split('?').next().unwrap_or(s);
    match s.rfind('/') {
        Some(i) => &s[i + 1..],
        None => s,
    }
}

/// Small RFC 6266 parser for `filename=value` and `filename="value"`.
/// Ignores `filename*=` forms.
pub fn extract_cd_filename(header: &str) -> &str {
    let lower = header.to_ascii_lowercase();
    let needle = "filename=";
    let mut search_from = 0;
    while let Some(rel_idx) = lower[search_from..].find(needle) {
        let idx = search_from + rel_idx;
        if idx > 0 && header.as_bytes()[idx - 1] == b'*' {
            search_from = idx + needle.len();
            continue;
        }
        let rest = &header[idx + needle.len()..];
        if rest.is_empty() {
            return "";
        }
        if let Some(quoted) = rest.strip_prefix('"') {
            return match quoted.find('"') {
                Some(end) => &quoted[..end],
                None => "",
            };
        }
        let end = rest.find([';', ' ', '\t']).unwrap_or(rest.len());
        return &rest[..end];
    }
    ""
}

/// Sanitize a wrapper directory candidate.
pub fn sanitize_wrapper_name(name: &str) -> Option<String> {
    let mut out = String::with_capacity(name.len().min(MAX_WRAPPER_NAME_LEN));
    for ch in name.chars() {
        let mapped = match ch {
            '/' | '\\' | '\0' => Some('-'),
            c if (c as u32) < 0x20 || c == '\x7f' => None,
            c => Some(c),
        };
        if let Some(c) = mapped {
            if out.len() + c.len_utf8() > MAX_WRAPPER_NAME_LEN {
                break;
            }
            out.push(c);
        }
    }

    let trimmed = out.trim_matches(|c| c == ' ' || c == '\t' || c == '.');
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Create a wrapper directory under `parent` using `base`, suffixing `-1`..`-99` on collision.
pub fn allocate_wrapper_dir(parent: &Path, base: &str) -> Result<String, ZipstreamError> {
    let candidate_path = parent.join(base);
    match fs::create_dir(&candidate_path) {
        Ok(()) => return Ok(base.to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(ZipstreamError::Io(e)),
    }

    for i in 1..=99u32 {
        let suffix = format!("-{i}");
        let max_base = MAX_WRAPPER_NAME_LEN.saturating_sub(suffix.len());
        let mut trunc = base;
        while trunc.len() > max_base {
            let mut end = max_base;
            while !trunc.is_char_boundary(end) {
                end -= 1;
            }
            trunc = &trunc[..end];
        }
        let name = format!("{trunc}{suffix}");
        match fs::create_dir(parent.join(&name)) {
            Ok(()) => return Ok(name),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(ZipstreamError::Io(e)),
        }
    }

    Err(ZipstreamError::Io(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not allocate wrapper directory name (too many collisions)",
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bad_filename_checks() {
        assert!(is_bad_filename(""));
        assert!(is_bad_filename("/etc/passwd"));
        assert!(is_bad_filename("\\windows\\system32"));
        assert!(is_bad_filename("../secret"));
        assert!(is_bad_filename("a/b/../../c"));
        assert!(is_bad_filename("a\\..\\b"));
        assert!(is_bad_filename("C:foo"));
        assert!(is_bad_filename("bad\0name"));
        assert!(!is_bad_filename("dir/file..txt"));
        assert!(!is_bad_filename("a/b/c.mkv"));
    }

    #[test]
    fn sanitize_wrapper_replaces_and_trims() {
        assert_eq!(sanitize_wrapper_name("hello/world").as_deref(), Some("hello-world"));
        assert_eq!(sanitize_wrapper_name("a\\b").as_deref(), Some("a-b"));
        assert_eq!(sanitize_wrapper_name("x\x01y\x7fz").as_deref(), Some("xyz"));
        assert_eq!(sanitize_wrapper_name("  .name.  ").as_deref(), Some("name"));
        assert_eq!(sanitize_wrapper_name(""), None);
        assert_eq!(sanitize_wrapper_name("   "), None);
        assert_eq!(sanitize_wrapper_name("...."), None);

        let long = "a".repeat(512);
        assert_eq!(sanitize_wrapper_name(&long).unwrap().len(), MAX_WRAPPER_NAME_LEN);
    }

    #[test]
    fn utc_timestamp_matches_v1() {
        assert_eq!(format_utc_timestamp(1776789022), "20260421-163022");
    }

    #[test]
    fn wrapper_name_resolution_tiers() {
        assert_eq!(
            resolve_wrapper_name(
                "https://s66.put.io/zipstream/29796857.zip?oauth_token=ABC",
                Some("attachment; filename=\"Movie.Title.2024.zip\""),
                0
            ),
            "Movie.Title.2024"
        );
        assert_eq!(
            resolve_wrapper_name("https://example.com/path/cool-data.zip?x=1", None, 0),
            "cool-data"
        );
        assert_eq!(
            resolve_wrapper_name("https://example.com/", None, 1776789022),
            "zipstream-20260421-163022"
        );
    }

    #[test]
    fn cd_filename_extraction() {
        assert_eq!(
            extract_cd_filename("attachment; filename=\"movie.zip\""),
            "movie.zip"
        );
        assert_eq!(extract_cd_filename("attachment; filename=movie.zip"), "movie.zip");
        assert_eq!(extract_cd_filename("attachment; filename=\"a b.zip\""), "a b.zip");
        assert_eq!(extract_cd_filename("inline"), "");
        assert_eq!(extract_cd_filename("attachment; filename*=UTF-8''movie.zip"), "");
    }

    #[test]
    fn auto_strip_depth_cases() {
        // Nested single-child directories -> collapse both
        let e1 = vec![
            ("a/".into(), true),
            ("a/b/".into(), true),
            ("a/b/1.mkv".into(), false),
            ("a/b/2.mkv".into(), false),
        ];
        assert_eq!(compute_auto_strip_depth(&e1), 2);

        // Single outer wrapper, two season folders -> strip only outer wrapper
        let e2 = vec![
            ("Show/".into(), true),
            ("Show/Season 1/E01.mkv".into(), false),
            ("Show/Season 2/E01.mkv".into(), false),
        ];
        assert_eq!(compute_auto_strip_depth(&e2), 1);

        // Single file at root -> strip 0
        let e3 = vec![("movie.mkv".into(), false)];
        assert_eq!(compute_auto_strip_depth(&e3), 0);

        // Single wrapper with single file -> strip 1
        let e4 = vec![("wrap/".into(), true), ("wrap/movie.mkv".into(), false)];
        assert_eq!(compute_auto_strip_depth(&e4), 1);

        // Multi-root archive -> strip 0
        let e5 = vec![("a/1.txt".into(), false), ("b/2.txt".into(), false)];
        assert_eq!(compute_auto_strip_depth(&e5), 0);
    }

    #[test]
    fn allocate_wrapper_collision_suffixes() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir(tmp.path().join("data")).unwrap();
        fs::create_dir(tmp.path().join("data-1")).unwrap();
        let name = allocate_wrapper_dir(tmp.path(), "data").unwrap();
        assert_eq!(name, "data-2");
        assert!(tmp.path().join("data-2").is_dir());
    }

    #[test]
    fn path_filter_globs() {
        let f = PathFilter::new(&["*.mkv".into()], &["Sample/".into()]).unwrap();
        assert!(f.matches("Show/Season 1/ep1.mkv"));
        assert!(!f.matches("Show/Season 1/ep1.nfo"));
        assert!(!f.matches("Show/Sample/ep1.mkv"));
    }
}
