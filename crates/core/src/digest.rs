//! 一组 object 的摘要：给用户看过的是哪些、各要怎么处理，确认时带回来，认得出还是不是那些。

use std::fmt;

use crate::storage::ObjectId;

/// 一组 object（各带一个说明它怎么了的数）的摘要，和先后无关。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Digest(u128);

impl Digest {
    pub(crate) fn add(&mut self, tag: impl Into<u128>, object: ObjectId) {
        // object id 是随机的，打散之后相加：两组不同的 object 碰巧相同的可能可以不计。
        const ODD: u128 = 0x9e37_79b9_7f4a_7c15_f39c_c060_5ced_c835;
        let mut v = u128::from_le_bytes(object.0) ^ tag.into();
        for _ in 0..2 {
            v = v.wrapping_mul(ODD);
            v ^= v >> 67;
        }
        self.0 = self.0.wrapping_add(v);
    }

    /// [`fmt::Display`] 写出来的样子。
    pub fn parse(s: &str) -> Option<Self> {
        let hex = s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit());
        hex.then(|| u128::from_str_radix(s, 16).ok().map(Self))?
    }
}

impl fmt::Display for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:032x}", self.0)
    }
}
