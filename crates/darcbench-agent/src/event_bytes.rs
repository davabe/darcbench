//! Lossless storage of a growing event log. The byte sequence on disk and
//! the independent canonical digest are both part of the wire contract.
//! Seal only between cycles so the codec stays out of measured work.

use std::io::{self, Write};

use flate2::{Compress, Compression, Decompress, FlushCompress, FlushDecompress, Status};

mod order;

const BLOCK: usize = 256 * 1024;

#[derive(Debug)]
enum Block {
    Plain(Box<[u8]>),
    Zlib(Box<[u8]>),
}

#[derive(Debug, Default)]
pub(crate) struct EventBytes {
    blocks: Vec<Block>,
    tail: Vec<u8>,
    encoder: order::Encoder,
}

impl EventBytes {
    /// Always charge the original, uncompressed length against the run's
    /// memory and disk allowances. Every sealed block represents BLOCK bytes.
    pub(crate) fn len(&self) -> u64 {
        (self.blocks.len() as u64)
            .saturating_mul(BLOCK as u64)
            .saturating_add(self.tail.len() as u64)
    }

    /// Append the transport encoding and return the DCJ/1 input for this line.
    /// Commit the line only when both representations are available.
    pub(crate) fn append_line(
        &mut self,
        value: &impl serde::Serialize,
    ) -> Result<std::borrow::Cow<'_, [u8]>, darcbench_report::canonical::CanonicalError> {
        let start = self.tail.len();
        let canonical = self
            .encoder
            .encode(&mut self.tail, value)
            .inspect_err(|_| {
                self.tail.truncate(start);
            })?;
        self.tail.push(b'\n');
        Ok(canonical)
    }

    /// Bytes may split a UTF-8 character or a line. Only the concatenated
    /// stream is interpreted as NDJSON. No files are opened during a run.
    pub(crate) fn seal(&mut self) {
        if self.tail.len() < BLOCK {
            return;
        }

        // Bound the destination even for high-entropy input. Compression is
        // optional, so keep a plain copy on expansion or any encoder error.
        let mut encoded = vec![0; BLOCK * 7 / 8];
        let mut encoder = Compress::new(Compression::fast(), true);
        let (chunks, rest) = self.tail.as_chunks::<BLOCK>();
        for bytes in chunks {
            encoder.reset();
            let block = match encoder.compress(bytes, &mut encoded, FlushCompress::Finish) {
                Ok(Status::StreamEnd) if encoder.total_in() == BLOCK as u64 => {
                    Block::Zlib(encoded[..encoder.total_out() as usize].into())
                }
                _ => Block::Plain(bytes.as_slice().into()),
            };
            self.blocks.push(block);
        }
        if self.tail.capacity() > 2 * BLOCK {
            self.tail = rest.to_vec();
        } else {
            // Reuse the allocation for the next observations.
            let sealed = self.tail.len() - rest.len();
            self.tail.drain(..sealed);
        }
    }

    /// Restore one block at a time. Reject corruption before publishing
    /// any artifact. A failed commit leaves all blocks available for recovery.
    pub(crate) fn write_to(&self, mut dest: impl Write) -> io::Result<()> {
        let mut scratch = Vec::new();
        for block in &self.blocks {
            match block {
                Block::Plain(bytes) => dest.write_all(bytes)?,
                Block::Zlib(bytes) => {
                    scratch.resize(BLOCK, 0);
                    let mut decoder = Decompress::new(true);
                    let result = decoder.decompress(bytes, &mut scratch, FlushDecompress::Finish);
                    if !matches!(result, Ok(Status::StreamEnd))
                        || decoder.total_in() != bytes.len() as u64
                        || decoder.total_out() != BLOCK as u64
                    {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "incomplete or damaged event log block",
                        ));
                    }
                    dest.write_all(&scratch)?;
                }
            }
        }
        dest.write_all(&self.tail)
    }

    #[cfg(test)]
    pub(crate) fn retained_bytes(&self) -> usize {
        self.tail.capacity()
            + self.encoder.retained_bytes()
            + self.blocks.capacity() * std::mem::size_of::<Block>()
            + self
                .blocks
                .iter()
                .map(|block| match block {
                    Block::Plain(bytes) | Block::Zlib(bytes) => bytes.len(),
                })
                .sum::<usize>()
    }

    #[cfg(test)]
    #[allow(clippy::unwrap_used)]
    pub(crate) fn restored(&self) -> Vec<u8> {
        let mut bytes = Vec::new();
        self.write_to(&mut bytes).unwrap();
        bytes
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn sparse_seals_and_partial_lines_preserve_every_byte() {
        let mut log = EventBytes::default();
        // After the opening quote and the x's, "ñ" crosses the first block.
        let text = format!("{}ñ{}", "x".repeat(BLOCK - 2), "y".repeat(BLOCK * 2));
        log.append_line(&text).unwrap();
        let mut expected = serde_json::to_vec(&text).unwrap();
        expected.push(b'\n');
        log.seal();
        log.seal();
        assert_eq!(log.len(), expected.len() as u64);
        assert_eq!(log.blocks.len(), 3);
        assert!(log.retained_bytes() < BLOCK);
        assert_eq!(log.restored(), expected);

        let bad = std::collections::BTreeMap::from([((1, 2), 1)]);
        assert!(log.append_line(&bad).is_err());
        log.append_line(&42).unwrap();
        expected.extend_from_slice(b"42\n");
        assert_eq!(log.restored(), expected);
        assert_eq!(log.len(), expected.len() as u64);
    }

    #[test]
    fn incompressible_blocks_fall_back_to_raw_and_can_mix_with_zlib() {
        let mut seed = 23u32;
        let mut bytes = vec![0; 3 * BLOCK + 15];
        for b in &mut bytes[BLOCK..2 * BLOCK] {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            *b = seed as u8;
        }
        let mut log = EventBytes::default();
        for chunk in bytes.chunks(BLOCK / 3) {
            log.tail.extend_from_slice(chunk);
            log.seal();
        }
        assert!(matches!(
            log.blocks.as_slice(),
            [Block::Zlib(_), Block::Plain(_), Block::Zlib(_)]
        ));
        assert_eq!(log.len(), bytes.len() as u64);
        let mut short = [0; 64];
        assert!(log.write_to(&mut short[..]).is_err());
        assert_eq!(log.restored(), bytes);
    }

    #[test]
    fn corruption_or_incomplete_input_cannot_produce_a_valid_log() {
        for mode in 0..3 {
            let mut log = EventBytes::default();
            log.tail.resize(BLOCK, 7);
            log.seal();
            assert_eq!(log.len(), BLOCK as u64);
            if let Block::Zlib(bytes) = &mut log.blocks[0] {
                match mode {
                    0 => bytes[5] ^= 0x80,
                    1 => *bytes = bytes[..bytes.len() - 1].into(),
                    _ => *bytes = [bytes.as_ref(), &[0]].concat().into(),
                }
            }
            assert_eq!(
                log.write_to(io::sink()).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
    }
}
