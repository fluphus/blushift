//! One TrueHD access unit per Matroska frame. A lace is a block containing
//! several frames, not a single access unit. Never scan for a sync signature
//! inside frame data: a match there can be part of the audio or an extension.

use super::{failure, Block, MS};

pub(super) fn major(data: &[u8]) -> bool {
    data.len() >= 28 && data[4..8] == [0xf8, 0x72, 0x6f, 0xba]
}

/// TrueHD carries 40/80/160 samples per AU at 1x/2x/4x the base rate.
/// The input_timing field is a decoder buffer clock, not a PCM counter.
pub(in crate::chapter::split) fn unit_ns(sync: &[u8]) -> Result<u64, String> {
    if major(sync) {
        match sync[8] >> 4 {
            0..=2 => return Ok(833_333),
            8..=10 => return Ok(907_029),
            _ => {}
        }
    }
    Err(failure("主同步帧的采样率无效"))
}

fn bad_lace() -> String {
    failure("音频合帧长度与 TrueHD 数据不符")
}

fn byte(data: &mut &[u8]) -> Result<u8, String> {
    let (first, rest) = data.split_first().ok_or_else(bad_lace)?;
    *data = rest;
    Ok(*first)
}

fn ebml(data: &mut &[u8], delta: bool) -> Result<i64, String> {
    let first = byte(data)?;
    let n = first.leading_zeros();
    if n > 7 {
        return Err(bad_lace());
    }
    let mut value = i64::from(first & (0x7f >> n));
    for _ in 0..n {
        value = (value << 8) | i64::from(byte(data)?);
    }
    Ok(if delta {
        value - ((1i64 << (7 * n + 6)) - 1)
    } else {
        value
    })
}

impl Block {
    pub(super) fn each(
        &self,
        mut data: &[u8],
        mut visit: impl FnMut(usize, &[u8]) -> Result<(), String>,
    ) -> Result<(), String> {
        let count = usize::from(self.frames);
        if !(1..=256).contains(&count)
            || (self.lacing == 0) != (count == 1)
            || data.len() > 8190 * count + 8192
        {
            return Err(bad_lace());
        }
        let mut lengths = [0u16; 256];
        let mut last = 0i64;
        let mut sum = 0;
        for (index, size) in lengths[..count - 1].iter_mut().enumerate() {
            last = match self.lacing {
                2 => {
                    let mut n = 0i64;
                    loop {
                        let part = byte(&mut data)?;
                        n += i64::from(part);
                        if part < 255 {
                            break;
                        }
                        if n > 8190 {
                            return Err(bad_lace());
                        }
                    }
                    n
                }
                4 if data.len() % count == 0 => (data.len() / count) as i64,
                6 if index == 0 => ebml(&mut data, false)?,
                6 => last + ebml(&mut data, true)?,
                _ => return Err(bad_lace()),
            };
            if !(8..=8190).contains(&last) {
                return Err(bad_lace());
            }
            *size = last as u16;
            sum += last as usize;
        }
        let remaining = data.len().checked_sub(sum).ok_or_else(bad_lace)?;
        lengths[count - 1] = u16::try_from(remaining).map_err(|_| bad_lace())?;
        for (i, &len) in lengths[..count].iter().enumerate() {
            if !(8..=8190).contains(&len) {
                return Err(bad_lace());
            }
            let (unit, rest) = data
                .split_at_checked(usize::from(len))
                .ok_or_else(bad_lace)?;
            if (u16::from_be_bytes([unit[0], unit[1]]) & 0xfff) * 2 != len {
                return Err(bad_lace());
            }
            visit(i, unit)?;
            data = rest;
        }
        Ok(())
    }

    pub(super) fn time(&self, i: usize, step: u64) -> u64 {
        self.start
            .saturating_add((i as u64).saturating_mul(step.min(MS)))
    }
}
