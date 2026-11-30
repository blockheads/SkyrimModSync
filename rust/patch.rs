//! Smaller transfers from the host: a file as the difference from one the friend already has (the
//! Steam version of a downgraded game file), and files compressed on the way.
use crate::Result;
use std::{
    fs::File,
    io::{BufReader, BufWriter, Read, Write},
    path::Path,
};

/// Files over this are sent whole: a patch needs both versions in memory on each side.
pub const LARGEST: u64 = 1 << 30;
const LEVEL: i32 = 3;

/// The window both sides need to see all of `bytes`, as zstd counts it.
fn window(bytes: u64) -> u32 {
    (64 - bytes.max(1).leading_zeros()).clamp(20, 30)
}

/// Writes to `out` what turns `base` into `target`.
pub fn make(base: &Path, target: &Path, out: &Path) -> Result<()> {
    let old = std::fs::read(base)?;
    let size = std::fs::metadata(target)?.len().max(old.len() as u64);
    let mut encoder =
        zstd::stream::Encoder::with_ref_prefix(BufWriter::new(File::create(out)?), LEVEL, &old)?;
    encoder.long_distance_matching(true)?;
    encoder.window_log(window(size))?;
    std::io::copy(&mut File::open(target)?, &mut encoder)?;
    encoder.finish()?.flush()?;
    Ok(())
}

/// `base` with `patch` applied, read by `take` (which checks what it gets).
pub fn apply(
    base: &Path,
    patch: &Path,
    take: impl FnOnce(&mut dyn Read) -> Result<()>,
) -> Result<()> {
    let old = std::fs::read(base)?;
    let mut decoder =
        zstd::stream::Decoder::with_ref_prefix(BufReader::new(File::open(patch)?), &old)?;
    decoder.window_log_max(31)?;
    take(&mut decoder)
}

/// `from` compressed into `out`; its size there.
pub fn compress(from: &Path, out: &Path) -> Result<u64> {
    let mut encoder = zstd::stream::Encoder::new(BufWriter::new(File::create(out)?), 12)?;
    std::io::copy(&mut File::open(from)?, &mut encoder)?;
    encoder.finish()?.flush()?;
    Ok(std::fs::metadata(out)?.len())
}

/// A compressed file, read by `take`.
pub fn decompress(from: &Path, take: impl FnOnce(&mut dyn Read) -> Result<()>) -> Result<()> {
    take(&mut zstd::stream::Decoder::new(File::open(from)?)?)
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_patch_turns_one_version_into_the_other_and_is_small() {
        let dir = tempfile::tempdir().unwrap();
        let (base, target, patch) = (
            dir.path().join("a"),
            dir.path().join("b"),
            dir.path().join("p"),
        );
        // Bytes that do not compress, with small changes scattered through them.
        let mut x = 1u64;
        let mut old: Vec<u8> = (0..3_000_000)
            .map(|_| {
                x = x
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                (x >> 33) as u8
            })
            .collect();
        std::fs::write(&base, &old).unwrap();
        for i in (0..old.len()).step_by(100_000) {
            old[i] ^= 0xff;
        }
        old.splice(1_500_000..1_500_000, [7u8; 1000]);
        std::fs::write(&target, &old).unwrap();
        super::make(&base, &target, &patch).unwrap();
        let size = std::fs::metadata(&patch).unwrap().len();
        assert!(size < 100_000, "{size}");
        let mut got = vec![];
        super::apply(&base, &patch, |r| {
            Ok(r.read_to_end(&mut got).map(|_| ())?)
        })
        .unwrap();
        assert!(got == old);

        let packed = dir.path().join("z");
        std::fs::write(&base, vec![5u8; 1_000_000]).unwrap();
        assert!(super::compress(&base, &packed).unwrap() < 10_000);
        let mut got = vec![];
        super::decompress(&packed, |r| Ok(r.read_to_end(&mut got).map(|_| ())?)).unwrap();
        assert!(got == vec![5u8; 1_000_000]);
    }
}
