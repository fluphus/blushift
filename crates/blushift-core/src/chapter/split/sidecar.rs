//! Single-track Matroska inputs for mkvmerge. A separate cluster for each
//! packet allows exact nanosecond ticks without overflowing relative timestamps.

use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::Path;

fn vint(value: u64) -> Vec<u8> {
    let len = (1..=8)
        .find(|n| value < (1u64 << (7 * n)) - 1)
        .expect("bounded EBML value");
    let bytes = (value | (1u64 << (7 * len))).to_be_bytes();
    bytes[8 - len..].to_vec()
}

fn bytes(n: u64) -> Vec<u8> {
    n.to_be_bytes()[((n.leading_zeros() / 8) as usize).min(7)..].to_vec()
}

pub(super) fn field(id: u32, data: &[u8]) -> Vec<u8> {
    let mut buf = bytes(u64::from(id));
    buf.extend(vint(data.len() as u64));
    buf.extend_from_slice(data);
    buf
}

pub(super) fn uint(id: u32, value: u64) -> Vec<u8> {
    field(id, &bytes(value))
}

pub(super) struct Sidecar {
    file: BufWriter<File>,
    number: u64,
    count: usize,
}

impl Sidecar {
    pub(super) fn create(path: &Path, number: u64, entry: &[u8]) -> io::Result<Self> {
        let mut file = BufWriter::new(File::create_new(path)?);
        let head = field(
            0x1a45dfa3,
            &[field(0x4282, b"matroska"), uint(0x4287, 4), uint(0x4285, 2)].concat(),
        );
        let info = field(
            0x1549a966,
            &[
                uint(0x2ad7b1, 1),
                field(0x4d80, b"Blushift"),
                field(0x5741, b"Blushift"),
            ]
            .concat(),
        );
        for item in [
            &head[..],
            &[
                0x18, 0x53, 0x80, 0x67, 0x01, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
            ],
            &info,
            &field(0x1654ae6b, &field(0xae, entry)),
        ] {
            file.write_all(item)?;
        }
        Ok(Self {
            file,
            number,
            count: 0,
        })
    }

    pub(super) fn write(
        &mut self,
        start: u64,
        duration: Option<u64>,
        data: &[u8],
        extra: Option<&[u8]>,
    ) -> io::Result<()> {
        self.write_block(start, duration, data, extra, None)
    }

    /// One whole decoder-only TrueHD access unit per BlockGroup. Never
    /// share DiscardPadding with a lace containing audible samples.
    pub(super) fn preroll(
        &mut self,
        start: u64,
        data: &[u8],
        padding: i64,
        reference: Option<i64>,
    ) -> io::Result<()> {
        self.write_block(start, None, data, None, Some((padding, reference)))
    }

    fn write_block(
        &mut self,
        start: u64,
        duration: Option<u64>,
        data: &[u8],
        extra: Option<&[u8]>,
        preroll: Option<(i64, Option<i64>)>,
    ) -> io::Result<()> {
        let mut block = vint(self.number);
        let simple = duration.is_none() && extra.is_none() && preroll.is_none();
        block.extend_from_slice(&[0, 0, if simple { 0x80 } else { 0 }]);
        block.extend_from_slice(data);
        let mut cluster = uint(0xe7, start);
        if simple {
            cluster.extend(field(0xa3, &block));
        } else {
            let mut group = field(0xa1, &block);
            if let Some((padding, reference)) = preroll {
                // Signed nanoseconds. The first AU is the only restart
                // point. Reference the preceding block on all later AUs.
                if let Some(delta) = reference {
                    group.extend(field(0xfb, &delta.to_be_bytes()));
                }
                group.extend(field(0x75a2, &padding.to_be_bytes()));
            }
            if let Some(ns) = duration {
                group.extend(uint(0x9b, ns))
            }
            if let Some(add) = extra {
                group.extend(field(0x75a1, add))
            }
            cluster.extend(field(0xa0, &group));
        }
        self.file.write_all(&field(0x1f43b675, &cluster))?;
        self.count += 1;
        Ok(())
    }

    pub(super) fn finish(mut self) -> io::Result<usize> {
        self.file.flush()?;
        Ok(self.count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn vint_excludes_reserved_all_ones() {
        assert_eq!(vint(126), [0xfe]);
        assert_eq!(vint(127), [0x40, 0x7f]);
        assert_eq!(vint(16383), [0x20, 0x3f, 0xff]);
    }
}
