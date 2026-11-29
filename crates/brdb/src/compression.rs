use std::io::Write;

/// Compress the given content using zstd with the specified level.
pub fn compress(content: &[u8], zstd_level: i32) -> Result<Vec<u8>, std::io::Error> {
    let mut compressed = vec![];
    let mut enc = zstd::Encoder::new(&mut compressed, zstd_level)?;
    enc.write_all(content)?;
    enc.do_finish()?;
    Ok(compressed)
}

/// The largest size a blob or a `.brz` index may declare for its content.
///
/// The declared size comes from the file, and decompressing allocates it
/// before a byte is written, so a few bytes could otherwise ask for a
/// terabyte (and zstd can expand a small input to gigabytes). The largest
/// blob in 181 worlds and prefabs, game-made and tool-made, was 32.8 MB (a
/// brick chunk); the game's own largest was 16.4 MB. 256 MiB leaves eight
/// times that.
pub const MAX_UNCOMPRESSED_SIZE: usize = 256 * 1024 * 1024;

/// Decompress `content`, which must expand to exactly `size_uncompressed`
/// bytes, at most [`MAX_UNCOMPRESSED_SIZE`].
///
/// `zstd::bulk` writes into a buffer of `size_uncompressed` bytes and fails
/// rather than grow it, so the output can't exceed the declared size.
pub fn decompress(content: &[u8], size_uncompressed: usize) -> Result<Vec<u8>, std::io::Error> {
    if size_uncompressed > MAX_UNCOMPRESSED_SIZE {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "declared size {size_uncompressed} is over the limit of {MAX_UNCOMPRESSED_SIZE} bytes"
            ),
        ));
    }
    zstd::bulk::decompress(content, size_uncompressed)
}
