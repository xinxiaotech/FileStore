//! object 的编码：写入时试着压缩，省得多才存压缩过的；读取时解开。
//!
//! 校验和、大小（`stored_size`）说的都是存下的字节，核对、复制、隔离不用解压。`object.codec` 记着
//! 每个 object 存下的是哪一种，读取只看它，不看现在的设置。

use std::fmt;

use rusqlite::types::{FromSql, FromSqlResult, ValueRef};
use zstd::bulk::{Compressor, Decompressor};

/// 不超过这么大的不试：盘上的文件至少占一个块，压了也不少占。
pub(super) const BLOCK: usize = 4096;
/// 大于这个的先抽几段试，至少两段压得动才整个压：照片、视频开头常有一小段压得动的信息，只看一段会被
/// 它骗过去。
const SAMPLE_OVER: usize = 512 << 10;
const SAMPLES: usize = 8;
const SAMPLE_LEN: usize = 16 << 10;
const SAMPLES_SHRINK: usize = 2;
/// zstd 的档：文字一类的数据上，更快的几档快不了多少，压得差不少。
const LEVEL: i32 = 1;

/// object 存下的字节怎么编码（`object.codec`）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Codec {
    /// 原样。
    None,
    Zstd,
    /// 本程序不认识的：读得到记录、解不开内容。
    Unknown(String),
}

impl Codec {
    pub fn name(&self) -> &str {
        match self {
            Self::None => "none",
            Self::Zstd => "zstd",
            Self::Unknown(name) => name,
        }
    }
}

impl fmt::Display for Codec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl FromSql for Codec {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        Ok(match value.as_str()? {
            "none" => Self::None,
            "zstd" => Self::Zstd,
            other => Self::Unknown(other.into()),
        })
    }
}

/// 试着压缩；不值得压、或者没压成的返回 `None`，照原样存。
pub(super) fn compress(data: &[u8]) -> Option<Vec<u8>> {
    if data.len() <= BLOCK {
        return None;
    }
    let mut c = Compressor::new(LEVEL).ok()?;
    if data.len() > SAMPLE_OVER {
        let mut scratch = Vec::with_capacity(SAMPLE_LEN);
        let step = (data.len() - SAMPLE_LEN) / (SAMPLES - 1);
        let shrinks = |i: &usize| {
            let part = &data[i * step..i * step + SAMPLE_LEN];
            squeeze(&mut c, part, &mut scratch)
        };
        let found = (0..SAMPLES).filter(shrinks).take(SAMPLES_SHRINK).count();
        if found < SAMPLES_SHRINK {
            return None;
        }
    }
    // 压缩数据里带上内容的校验和，解压时顺便核对。
    c.include_checksum(true).ok()?;
    let mut out = Vec::new();
    if !squeeze(&mut c, data, &mut out)
        || out.len().div_ceil(BLOCK) >= data.len().div_ceil(BLOCK)
        // 每份副本都一样，压坏了就再也没有别的来源：先解开比一遍。
        || !decompress(&out, data.len() as u64).is_ok_and(|d| d == data)
    {
        return None;
    }
    out.shrink_to_fit();
    Some(out)
}

/// 压进 `out`，返回省没省下八分之一。放不进 `out` 就是省不下，不再往下压。
fn squeeze(c: &mut Compressor<'_>, data: &[u8], out: &mut Vec<u8>) -> bool {
    let most = data.len() - data.len() / 8;
    out.clear();
    out.reserve_exact(most);
    c.compress_to_buffer(data, out).is_ok_and(|n| n <= most)
}

/// 把存下的字节变回内容，正好 `size` 个字节；做不到时说明原因。存下的字节要先核对过校验和。
pub(super) fn decode(stored: Vec<u8>, codec: &Codec, size: u64) -> Result<Vec<u8>, String> {
    match codec {
        Codec::None if stored.len() as u64 == size => Ok(stored),
        Codec::None => Err(format!("记着 {size} 字节，存下的是 {} 字节", stored.len())),
        Codec::Zstd => decompress(&stored, size),
        Codec::Unknown(name) => Err(format!("不认识它的编码 {name}，可能要更新的版本才能读")),
    }
}

fn decompress(stored: &[u8], size: u64) -> Result<Vec<u8>, String> {
    // 正好是一帧，后面没有多余的：解压时空的、可以跳过的帧会被当作没有。
    let frame = zstd::zstd_safe::find_frame_compressed_size(stored);
    if frame.is_ok_and(|n| n != stored.len()) {
        return Err("压缩数据后面有多余的内容".into());
    }
    // 先看压缩数据自己写着的大小，对得上才按它分配内存。
    let written = zstd::zstd_safe::get_frame_content_size(stored)
        .ok()
        .flatten();
    if written != Some(size) {
        return Err(match written {
            Some(n) => format!("记着 {size} 字节，压缩数据里写着 {n} 字节"),
            None => "不是压缩数据".into(),
        });
    }
    let out = Decompressor::new()
        .and_then(|mut d| d.decompress(stored, size as usize))
        .map_err(|e| format!("解压出错：{e}"))?;
    if out.len() as u64 != size {
        return Err(format!("记着 {size} 字节，解压出来 {} 字节", out.len()));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn random(n: usize) -> Vec<u8> {
        let mut x = n as u64 | 1;
        (0..n)
            .map(|_| {
                x = x.wrapping_mul(0x5851_F42D_4C95_7F2D).wrapping_add(11);
                (x >> 56) as u8
            })
            .collect()
    }

    fn text(n: usize) -> Vec<u8> {
        let mut s = String::new();
        let mut i = 0u32;
        while s.len() < n {
            i += 1;
            s += &format!("第 {i} 行：{} 的平方是 {}\n", i, i.wrapping_mul(i));
        }
        s.into_bytes()[..n].to_vec()
    }

    #[test]
    fn whatever_is_stored_decodes_to_what_was_given() {
        let sizes = [
            0,
            1,
            100,
            4095,
            4096,
            4097,
            5000,
            8192,
            8193,
            65_536,
            524_287,
            524_288,
            524_289,
            1_000_003,
            8 << 20,
        ];
        for n in sizes {
            let mut half = text(n);
            let at = n / 2;
            half[at..].copy_from_slice(&random(n - at));
            for (kind, data) in [
                ("零", vec![0; n]),
                ("文字", text(n)),
                ("随机", random(n)),
                ("一半随机", half),
            ] {
                let Some(packed) = compress(&data) else {
                    assert!(
                        n <= 4096 || kind == "随机" || (kind == "一半随机" && n <= 8192),
                        "{kind} {n} 字节没有压缩"
                    );
                    continue;
                };
                assert!(n > 4096 && kind != "随机", "{kind} {n}");
                assert!(packed.len() <= n - n / 8, "{kind} {n}");
                assert!(packed.len().div_ceil(4096) < n.div_ceil(4096), "{kind} {n}");
                assert_eq!(packed.len(), packed.capacity(), "多占着内存");
                assert_eq!(decode(packed, &Codec::Zstd, n as u64).unwrap(), data);
            }
        }
        assert!(compress(&vec![0; 4097]).is_some());
    }

    /// 大的先抽样：只有开头压得动的不试；省下的不到八分之一的照原样存。
    #[test]
    fn samples_decide_for_large_objects_and_little_gain_is_not_worth_it() {
        let mut data = random(1 << 20);
        assert_eq!(compress(&data), None);
        data[..200_000].fill(7);
        assert!(compress(&data).is_some());
        let mut data = random(1 << 20);
        data[..140_000].fill(7);
        assert_eq!(compress(&data), None);
        let mut data = random(1 << 20);
        data[(1 << 20) - 100_000..].fill(7);
        assert_eq!(compress(&data), None);
        // 不抽样的大小也一样。
        let mut data = random(80_000);
        data[..9_000].fill(7);
        assert_eq!(compress(&data), None);
        data[..12_000].fill(7);
        assert!(compress(&data).is_some());
    }

    #[test]
    fn stored_bytes_that_do_not_fit_the_record_are_an_error_never_data() {
        let data = text(20_000);
        let good = compress(&data).unwrap();
        let zstd = |stored: &[u8], size| decode(stored.to_vec(), &Codec::Zstd, size);
        assert!(zstd(&good, 20_000).is_ok());
        // 记录里的大小不对：不按它分配内存（u64::MAX 分配不了，会直接崩溃）。
        for size in [0, 19_999, 20_001, 1 << 50, u64::MAX] {
            assert!(zstd(&good, size).is_err(), "{size}");
        }
        for n in 0..good.len() {
            assert!(zstd(&good[..n], 20_000).is_err(), "截断到 {n}");
        }
        // 空的一帧、可以跳过的一帧，解压时本来会当作没有。
        let empty = zstd::bulk::compress(b"", 1).unwrap();
        let skippable = b"\x50\x2a\x4d\x18\x03\0\0\0abc";
        for tail in [b"\0", &b"garbage garbage"[..], &good, &empty, skippable] {
            assert!(zstd(&[&good, tail].concat(), 20_000).is_err());
            assert!(zstd(&[tail, &good].concat(), 20_000).is_err());
        }
        for i in 0..good.len() {
            let mut bad = good.clone();
            bad[i] ^= 1 << (i % 8);
            // 改了也解得出来的只有不影响内容的位。
            assert!(zstd(&bad, 20_000).is_ok_and(|d| d == data) || zstd(&bad, 20_000).is_err());
        }
        assert!(zstd(&data, 20_000).is_err());
        assert!(decode(data.clone(), &Codec::None, 19_999).is_err());
        let unknown = Codec::Unknown("lz4".into());
        let e = decode(good, &unknown, 20_000).unwrap_err();
        assert!(e.contains("lz4"), "{e}");
    }
}
