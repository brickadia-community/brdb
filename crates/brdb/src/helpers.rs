use std::io::Read;

pub fn remove_underscores(s: &str) -> String {
    s.chars().filter(|x| x != &'_').collect()
}

/// The most elements reserved up front for a count read from a file.
///
/// A count is only a claim until its elements have been read: reserving it
/// whole would let a few bytes ask for gigabytes (`u32::MAX` elements), and
/// the allocation would abort the process. Past this many, the collection
/// grows as elements are actually read, so its size follows the input.
pub(crate) const MAX_PREALLOC: usize = 4096;

/// Room to reserve for `count` elements read from a file.
pub(crate) fn capacity_for(count: usize) -> usize {
    count.min(MAX_PREALLOC)
}

/// Read exactly `len` bytes. The buffer grows with the bytes that arrive,
/// instead of being allocated at `len` first, so a length that claims more
/// than the input holds fails at its end without allocating the claim.
pub(crate) fn read_bytes(r: &mut impl Read, len: usize) -> std::io::Result<Vec<u8>> {
    let mut buf = Vec::with_capacity(capacity_for(len));
    r.by_ref().take(len as u64).read_to_end(&mut buf)?;
    if buf.len() != len {
        return Err(std::io::ErrorKind::UnexpectedEof.into());
    }
    Ok(buf)
}
