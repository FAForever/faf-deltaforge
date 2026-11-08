//! The patch formats, both directions. Publish encodes, the client decodes, the analyses measure sizes.
//!
//! - zstd with an optional *prefix* (zstd "patch-from"): the prefix is the dictionary the client already
//!   holds (retail sources, previous content). Without prefix it is a plain full-file frame.
//! - bsdiff (qbsdiff): used for the exe, where code moves around and zstd does poorly.
use anyhow::{anyhow, bail, Result};
use zstd::zstd_safe::{CCtx, CParameter, DCtx, DParameter};

/// Window log big enough to reach back over prefix + target (zstd needs the whole prefix in the window).
fn window_log(n: usize) -> u32 {
    (usize::BITS - n.max(1 << 16).leading_zeros() + 1).clamp(17, 31)
}

/// zstd frame of `target`, optionally patched against `prefix`. Verified by decoding it again.
pub fn zstd_encode(target: &[u8], prefix: Option<&[u8]>, level: i32) -> Result<Vec<u8>> {
    let wl = window_log(target.len() + prefix.map_or(0, |p| p.len()));
    // very large inputs: high levels cost minutes for little gain
    let level = if target.len() > (32 << 20) { level.min(9) } else { level };
    let mut c = CCtx::create();
    c.set_parameter(CParameter::CompressionLevel(level)).map_err(|e| anyhow!("zstd: {e}"))?;
    c.set_parameter(CParameter::WindowLog(wl)).map_err(|e| anyhow!("zstd: {e}"))?;
    if let Some(p) = prefix {
        c.ref_prefix(p).map_err(|e| anyhow!("zstd: {e}"))?;
    }
    let mut dst = vec![0u8; zstd::zstd_safe::compress_bound(target.len())];
    let n = c.compress2(&mut dst[..], target).map_err(|e| anyhow!("zstd: {e}"))?;
    dst.truncate(n);
    if zstd_decode(&dst, prefix, target.len())? != target {
        bail!("zstd roundtrip mismatch");
    }
    Ok(dst)
}

/// Size of [`zstd_encode`]'s output (for the analyses).
pub fn zstd_size(target: &[u8], prefix: Option<&[u8]>, level: i32) -> Result<usize> {
    Ok(zstd_encode(target, prefix, level)?.len())
}

/// Decode a frame made by [`zstd_encode`]; `size` is the expected output size (from the manifest).
pub fn zstd_decode(frame: &[u8], prefix: Option<&[u8]>, size: usize) -> Result<Vec<u8>> {
    let mut d = DCtx::create();
    d.set_parameter(DParameter::WindowLogMax(31)).map_err(|e| anyhow!("zstd: {e}"))?;
    if let Some(p) = prefix {
        d.ref_prefix(p).map_err(|e| anyhow!("zstd: {e}"))?;
    }
    let mut out = vec![0u8; size];
    let n = d.decompress(&mut out[..], frame).map_err(|e| anyhow!("zstd: {e}"))?;
    if n != size {
        bail!("zstd output size {n} != {size}");
    }
    Ok(out)
}

pub fn bsdiff_encode(src: &[u8], dst: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    qbsdiff::Bsdiff::new(src, dst).compression_level(9).compare(&mut out)?;
    Ok(out)
}

/// Apply a patch made by [`bsdiff_encode`]; `size` is the expected output size (from the manifest). A
/// patch announcing another size is refused before anything is written, so it cannot make us allocate
/// more than the manifest allows.
pub fn bsdiff_apply(src: &[u8], patch: &[u8], size: usize) -> Result<Vec<u8>> {
    let p = qbsdiff::Bspatch::new(patch)?;
    if p.hint_target_size() != size as u64 {
        bail!("bsdiff patch builds {} bytes, expected {size}", p.hint_target_size());
    }
    let mut o = Vec::with_capacity(size);
    p.apply(src, &mut o)?;
    if o.len() != size {
        bail!("bsdiff output size {} != {size}", o.len());
    }
    Ok(o)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data(seed: u64, n: usize) -> Vec<u8> {
        let mut x = seed;
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 24) as u8
            })
            .collect()
    }

    #[test]
    fn zstd_roundtrip_with_and_without_prefix() {
        let src = data(1, 200_000);
        let mut dst = src.clone();
        dst[1000..1100].copy_from_slice(&data(2, 100));
        let full = zstd_encode(&dst, None, 3).unwrap();
        let patch = zstd_encode(&dst, Some(&src), 3).unwrap();
        assert!(patch.len() < full.len() / 10, "patch {} vs full {}", patch.len(), full.len());
        assert_eq!(zstd_decode(&patch, Some(&src), dst.len()).unwrap(), dst);
        assert_eq!(zstd_decode(&full, None, dst.len()).unwrap(), dst);
        assert!(zstd_decode(&patch, None, dst.len()).is_err() || zstd_decode(&patch, None, dst.len()).unwrap() != dst);
        assert!(zstd_decode(&full, None, dst.len() + 1).is_err(), "wrong size must fail");
    }

    #[test]
    fn bsdiff_roundtrip() {
        let src = data(3, 100_000);
        let mut dst = src.clone();
        dst.splice(5000..5000, data(4, 300));
        let p = bsdiff_encode(&src, &dst).unwrap();
        assert!(p.len() < 5000);
        assert_eq!(bsdiff_apply(&src, &p, dst.len()).unwrap(), dst);
        assert!(bsdiff_apply(&src, &p, dst.len() - 1).is_err(), "a patch for another size is refused");
        // a patch whose header announces a huge target fails before writing anything
        let mut huge = p.clone();
        huge[24..32].copy_from_slice(&(1u64 << 40).to_le_bytes());
        assert!(bsdiff_apply(&src, &huge, dst.len()).unwrap_err().to_string().contains("expected"));
    }
}
