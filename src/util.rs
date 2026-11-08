//! Small helpers shared by every layer: content hashes, path checks, atomic writes, zip reads.
//!
//! Content hashes are written as `sha256:<64 lowercase hex>` everywhere (inventories, manifests, store
//! and blob names), so they are self-describing and can be checked with [`is_content_hash`].
use anyhow::{anyhow, Context, Result};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// `sha256:<hex>` of `b`.
pub fn content_hash(b: &[u8]) -> String {
    format!("sha256:{}", hex(&Sha256::digest(b)))
}

/// SHA-256 of everything `r` yields, plus the byte count.
pub fn content_hash_reader(mut r: impl Read) -> Result<(u64, String)> {
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut n = 0u64;
    loop {
        let k = r.read(&mut buf)?;
        if k == 0 {
            break;
        }
        h.update(&buf[..k]);
        n += k as u64;
    }
    Ok((n, format!("sha256:{}", hex(&h.finalize()))))
}

/// The hex part of a content hash (used as file name in the store and the blob directory).
pub fn hash_hex(h: &str) -> &str {
    h.trim_start_matches("sha256:")
}

/// `sha256:` + 64 lowercase hex digits. Hashes become file names and URL paths, so anything else is
/// rejected before use.
pub fn is_content_hash(h: &str) -> bool {
    h.strip_prefix("sha256:").is_some_and(|x| x.len() == 64 && x.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
}

/// A relative path with `/` separators that stays inside the directory it is joined to, and that every
/// client filesystem stores under exactly this name: no characters or names Windows rejects or rewrites
/// (`<>:"|?*\`, control characters, trailing dots or spaces, device names such as `CON` or `nul.lua`).
pub fn is_safe_rel_path(p: &str) -> bool {
    !p.is_empty() && !p.starts_with('/') && p.split('/').all(is_portable_component)
}

fn is_portable_component(c: &str) -> bool {
    if c.is_empty() || c == "." || c == ".." || c.ends_with(['.', ' ']) {
        return false;
    }
    if c.chars().any(|ch| ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*' | '\\')) {
        return false;
    }
    // device names, with any extension ("nul.lua" is the device too)
    let stem = c.split('.').next().unwrap_or("").trim_end().to_ascii_lowercase();
    let numbered = |p: &str| stem.strip_prefix(p).is_some_and(|n| n.chars().count() == 1 && n.chars().all(|d| d.is_ascii_digit() || "¹²³".contains(d)));
    !(matches!(stem.as_str(), "con" | "prn" | "aux" | "nul" | "conin$" | "conout$") || numbered("com") || numbered("lpt"))
}

/// The name under which a case-insensitive filesystem (NTFS, APFS by default) stores `p`: two paths
/// with the same key are the same file there.
pub fn path_collision_key(p: &str) -> String {
    p.to_lowercase()
}

/// Write via a temporary file in the same directory and rename, so readers and crashes never see a
/// partial file under the final name. Temporary names start with `.` and end with `.tmp`.
pub fn write_atomic(p: &Path, data: &[u8]) -> Result<()> {
    static N: AtomicUsize = AtomicUsize::new(0);
    let name = p.file_name().ok_or_else(|| anyhow!("{}: no file name", p.display()))?.to_string_lossy();
    let tmp = p.with_file_name(format!(".{name}.{}.{}.tmp", std::process::id(), N.fetch_add(1, Relaxed)));
    std::fs::write(&tmp, data).with_context(|| tmp.display().to_string())?;
    std::fs::rename(&tmp, p).with_context(|| p.display().to_string())?;
    Ok(())
}

pub fn read_zip_entry(p: &Path, entry: &str) -> Result<Vec<u8>> {
    let mut z = zip::ZipArchive::new(BufReader::new(File::open(p).with_context(|| p.display().to_string())?))?;
    let mut f = z.by_name(entry).with_context(|| format!("{}::{entry}", p.display()))?;
    let mut v = Vec::with_capacity(f.size() as usize);
    f.read_to_end(&mut v)?;
    Ok(v)
}

pub fn read_zip_idx(p: &Path, idx: u32) -> Result<Vec<u8>> {
    let mut z = zip::ZipArchive::new(BufReader::new(File::open(p).with_context(|| p.display().to_string())?))?;
    let mut f = z.by_index(idx as usize)?;
    let mut v = Vec::with_capacity(f.size() as usize);
    f.read_to_end(&mut v)?;
    Ok(v)
}

/// A loose file (`entry` = None) or an entry of the archive `file`, relative to `root`.
pub fn read_file_or_entry(root: &Path, file: &str, entry: Option<&str>) -> Result<Vec<u8>> {
    let p = root.join(file);
    match entry {
        Some(e) => read_zip_entry(&p, e),
        None => std::fs::read(&p).with_context(|| p.display().to_string()),
    }
}

/// `s` with control characters (except newline and tab) escaped, for terminals and logs: messages can
/// carry text from a repository or mirror (error bodies, object keys), which must not be able to send
/// escape sequences to the user's terminal.
pub fn printable(s: &str) -> std::borrow::Cow<'_, str> {
    if !s.chars().any(|c| c.is_control() && c != '\n' && c != '\t') {
        return s.into();
    }
    s.chars().map(|c| if c.is_control() && c != '\n' && c != '\t' { c.escape_unicode().to_string() } else { c.to_string() }).collect::<String>().into()
}

/// `file` or `file::entry`, for messages.
pub fn describe_loc(file: &str, entry: Option<&str>) -> String {
    match entry {
        Some(e) => format!("{file}::{e}"),
        None => file.to_string(),
    }
}

pub fn mb(b: u64) -> f64 {
    b as f64 / 1048576.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_hashes() {
        let h = content_hash(b"abc");
        assert_eq!(h, "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert!(is_content_hash(&h));
        assert_eq!(content_hash_reader(&b"abc"[..]).unwrap(), (3, h.clone()));
        assert_eq!(hash_hex(&h).len(), 64);
        assert!(!is_content_hash("sha256:../../etc/passwd"));
        assert!(!is_content_hash(&h.to_uppercase()));
        assert!(!is_content_hash(&h[..70]));
    }

    #[test]
    fn safe_paths() {
        assert!(is_safe_rel_path("lua/ui/game.lua"));
        for bad in ["", "/etc/passwd", "../x", "a/../../x", "a//b", "./a", "c:/x", "a\\..\\b", "a/", "lua/x.", "lua /x", "a/CON", "nul.lua", "x/com1.txt", "lpt9", "aux .lua", "a?b", "a\u{1}b", "file:stream"] {
            assert!(!is_safe_rel_path(bad), "{bad:?}");
        }
        for ok in ["console.lua", "lua/aux_file.lua", "com10.lua", "a.b.c", "units/uel0001/uel0001_unit.bp"] {
            assert!(is_safe_rel_path(ok), "{ok:?}");
        }
        assert_eq!(path_collision_key("Lua/A.lua"), path_collision_key("lua/a.lua"));
    }

    #[test]
    fn printable_escapes_terminal_controls() {
        assert_eq!(printable("ok\nline\ttab"), "ok\nline\ttab");
        assert_eq!(printable("a\u{1b}[2Jb\rc\u{9b}"), "a\\u{1b}[2Jb\\u{d}c\\u{9b}");
    }

    #[test]
    fn atomic_write_replaces_and_leaves_no_temp() {
        let d = std::env::temp_dir().join(format!("faf-deltaforge-util-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("f.json");
        write_atomic(&p, b"one").unwrap();
        write_atomic(&p, b"two").unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"two");
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 1);
        std::fs::remove_dir_all(&d).unwrap();
    }
}
