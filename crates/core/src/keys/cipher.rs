//! 密钥本身，和用它加密、认证：只有一种算法，XChaCha20-Poly1305（`chacha20poly1305`，RustCrypto 的
//! 纯 Rust 实现）。随机数 24 字节，每次从操作系统取，不用担心重复。
//!
//! 加密过的写法都是：随机数、密文、16 字节的认证码。

use std::fmt;

use chacha20poly1305::aead::{AeadInOut, KeyInit};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use sha2::{Digest, Sha256};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::storage::ObjectId;
use crate::util::random16;

/// 算法的名字，和密钥记在一起。
pub(crate) const ALGORITHM: &str = "xchacha20poly1305";
pub(super) const NONCE: usize = 24;
pub(super) const TAG: usize = 16;
/// 加密之后比内容多出的字节。
pub(super) const SEALED: usize = NONCE + TAG;

/// 密钥的编号。数据密钥的是随机的，主密钥的由它自己算出来（[`Secret::master_id`]）。
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct KeyId(pub [u8; 16]);

impl KeyId {
    /// 没有加密。
    pub const PLAIN: KeyId = KeyId([0; 16]);

    pub fn random() -> Self {
        loop {
            let id = KeyId(random16());
            if !id.is_plain() {
                return id;
            }
        }
    }

    pub fn is_plain(self) -> bool {
        self == Self::PLAIN
    }

    pub fn parse(s: &str) -> Option<Self> {
        crate::util::parse_hex16(s).map(Self)
    }

    /// 用这把密钥加密的 `object` 在存储位置上的 id：两个编号逐位异或，没有加密的就是 object id。
    /// 换一把密钥重写时新旧两份名字不同，能同时存在。
    pub fn stored_name(self, object: ObjectId) -> ObjectId {
        let mut out = object.0;
        for (o, k) in out.iter_mut().zip(self.0) {
            *o ^= k;
        }
        ObjectId(out)
    }

    /// 给人看的编号：前 8 个十六进制字符。
    pub fn short(self) -> String {
        self.to_string()[..8].to_string()
    }
}

impl fmt::Display for KeyId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&crate::util::hex(&self.0))
    }
}

impl fmt::Debug for KeyId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "KeyId({self})")
    }
}

/// 一把密钥的 256 位。丢弃时从内存里抹掉；打印不出来。
#[derive(Clone)]
pub struct Secret(pub(super) [u8; 32]);

impl Drop for Secret {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl ZeroizeOnDrop for Secret {}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(…)")
    }
}

/// 认证没有通过：密钥不对，或者内容、旁边写着的东西改过。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NotAuthentic;

impl Secret {
    pub fn random() -> Self {
        let mut s = Secret([0; 32]);
        getrandom::fill(&mut s.0).expect("系统随机数不可用");
        s
    }

    /// 主密钥的编号：带固定前缀的 SHA-256 的前 16 字节。密钥是随机的 256 位，公开它不泄露什么。
    pub fn master_id(&self) -> KeyId {
        let mut h = Sha256::new();
        h.update(b"filestore master key id 1\0");
        h.update(self.0);
        let digest = h.finalize();
        KeyId(digest[..16].try_into().expect("SHA-256 有 32 字节"))
    }

    /// 测试要在存下的东西里找它。
    #[cfg(test)]
    pub(crate) fn bytes(&self) -> [u8; 32] {
        self.0
    }

    pub(super) fn cipher(&self) -> XChaCha20Poly1305 {
        XChaCha20Poly1305::new(&self.0.into())
    }

    /// 加密一小段内容，`context` 一起认证：打开时要给一样的。
    pub(crate) fn seal(&self, context: &[u8], plain: &[u8]) -> Vec<u8> {
        let nonce = random_nonce();
        let mut out = Vec::with_capacity(SEALED + plain.len());
        out.extend_from_slice(&nonce);
        out.extend_from_slice(plain);
        let tag = self
            .cipher()
            .encrypt_inout_detached(&nonce, context, (&mut out[NONCE..]).into())
            .expect("一小段内容不会超过算法的上限");
        out.extend_from_slice(&tag);
        out
    }

    /// 打开 [`Self::seal`] 加密的。
    pub(crate) fn open(
        &self,
        context: &[u8],
        sealed: &[u8],
    ) -> Result<Zeroizing<Vec<u8>>, NotAuthentic> {
        if sealed.len() < SEALED {
            return Err(NotAuthentic);
        }
        let (nonce, rest) = sealed.split_at(NONCE);
        let (text, tag) = rest.split_at(rest.len() - TAG);
        let mut out = Zeroizing::new(text.to_vec());
        self.cipher()
            .decrypt_inout_detached(
                &nonce_of(nonce),
                context,
                out.as_mut_slice().into(),
                tag.try_into().map_err(|_| NotAuthentic)?,
            )
            .map_err(|_| NotAuthentic)?;
        Ok(out)
    }

    /// 打开锁着的一把密钥。
    pub(super) fn open_secret(
        &self,
        context: &[u8],
        sealed: &[u8],
    ) -> Result<Secret, NotAuthentic> {
        let plain = self.open(context, sealed)?;
        Ok(Secret(
            plain.as_slice().try_into().map_err(|_| NotAuthentic)?,
        ))
    }
}

pub(super) fn random_nonce() -> XNonce {
    let mut n = XNonce::default();
    getrandom::fill(&mut n).expect("系统随机数不可用");
    n
}

pub(super) fn nonce_of(bytes: &[u8]) -> XNonce {
    bytes.try_into().expect("调用方给的正好是一个随机数的长度")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    /// 草案 draft-irtf-cfrg-xchacha 附录 A.3.1 的例子：用的确实是 XChaCha20-Poly1305。
    #[test]
    fn the_algorithm_matches_the_published_vector() {
        let key: Vec<u8> = (0x80..=0x9f).collect();
        let nonce: Vec<u8> = (0x40..=0x57).collect();
        let aad = unhex("50515253c0c1c2c3c4c5c6c7");
        let plain = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.";
        let expected = unhex(
            "bd6d179d3e83d43b9576579493c0e939572a1700252bfaccbed2902c21396cbb\
             731c7f1b0b4aa6440bf3a82f4eda7e39ae64c6708c54c216cb96b72e1213b452\
             2f8c9ba40db5d945b11b69b982c1bb9e3f3fac2bc369488f76b2383565d3fff9\
             21f9664c97637da9768812f615c68b13b52e",
        );
        let tag = unhex("c0875924c1c7987947deafd8780acf49");
        let secret = Secret(key.try_into().unwrap());
        let sealed = [nonce, expected, tag].concat();
        assert_eq!(&secret.open(&aad, &sealed).unwrap()[..], plain);
        // 加密自己取随机数，所以只能反过来核对：打得开就是同一种算法。
        let again = secret.seal(&aad, plain);
        assert_eq!(&secret.open(&aad, &again).unwrap()[..], plain);
        assert_ne!(again, secret.seal(&aad, plain), "每次的随机数不同");
    }

    #[test]
    fn anything_changed_does_not_open() {
        let s = Secret::random();
        let sealed = s.seal(b"context", b"secret text");
        assert_eq!(sealed.len(), 11 + SEALED);
        assert!(s.open(b"other", &sealed).is_err());
        assert!(Secret::random().open(b"context", &sealed).is_err());
        for i in 0..sealed.len() {
            let mut bad = sealed.clone();
            bad[i] ^= 1;
            assert!(s.open(b"context", &bad).is_err(), "第 {i} 个字节");
            assert!(s.open(b"context", &sealed[..i]).is_err());
        }
    }

    #[test]
    fn stored_names_differ_by_key_and_can_be_taken_back() {
        let object = ObjectId(random16());
        let (a, b) = (KeyId::random(), KeyId::random());
        assert_eq!(KeyId::PLAIN.stored_name(object), object);
        assert_ne!(a.stored_name(object), b.stored_name(object));
        assert_eq!(a.stored_name(a.stored_name(object)), object);
    }

    #[test]
    fn a_secret_is_never_printed() {
        let s = Secret([7; 32]);
        assert_eq!(format!("{s:?}"), "Secret(…)");
        // 编号的写法不能变：抄下来的主密钥靠它认出是哪一把。
        assert_eq!(
            s.master_id().to_string(),
            "b980915b4dc44f8d9678054514fbc8a2"
        );
    }
}
