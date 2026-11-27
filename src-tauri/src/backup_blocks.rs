//! Prototype for comparing fixed-size backup blocks without loading files into memory.
use sha2::{Digest, Sha256};
use std::io::{self, Read};

pub const BLOCK_SIZE: usize = 1024 * 1024;

pub fn block_hashes(mut source: impl Read) -> io::Result<Vec<[u8; 32]>> {
    let mut hashes = Vec::new();
    let mut buffer = vec![0; BLOCK_SIZE];
    loop {
        let mut used = 0;
        while used < buffer.len() {
            match source.read(&mut buffer[used..]) {
                Ok(0) => break,
                Ok(count) => used += count,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
        if used == 0 { break; }
        hashes.push(Sha256::digest(&buffer[..used]).into());
    }
    Ok(hashes)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn small_edit_changes_only_one_block() {
        let original = vec![42_u8; BLOCK_SIZE * 3 + 123];
        let mut edited = original.clone();
        edited[BLOCK_SIZE + 12] ^= 1;
        let before = block_hashes(&original[..]).unwrap();
        let after = block_hashes(&edited[..]).unwrap();
        assert_eq!(before.len(), 4);
        assert_eq!(before.iter().zip(&after).filter(|(a,b)| a != b).count(), 1);
        assert_eq!(after[0], before[0]);
        assert_eq!(after[2..], before[2..]);
    }
}
