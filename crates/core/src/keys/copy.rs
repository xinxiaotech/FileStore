//! 一份加密的副本：开头 48 字节，后面是加密的内容和认证码（见加密设计的“一份加密的副本”）。

use chacha20poly1305::XChaCha20Poly1305;
use chacha20poly1305::aead::AeadInOut;

use super::cipher::{KeyId, NONCE, NotAuthentic, Secret, TAG, nonce_of, random_nonce};
use crate::storage::{LocationId, ObjectId};

const MAGIC: &[u8; 7] = b"FSCOPY\0";
const VERSION: u8 = 1;
/// 随机数之前、一起认证的部分。
const CLEAR: usize = 24;
const HEAD: usize = CLEAR + NONCE;
/// 加密的副本比内容多出的字节。
pub const COPY_OVERHEAD: usize = HEAD + TAG;

impl KeyId {
    /// 用它写的一份副本比 object 存下的字节多出多少：没有加密的不多。
    pub fn copy_overhead(self) -> u64 {
        match self.is_plain() {
            true => 0,
            false => COPY_OVERHEAD as u64,
        }
    }
}

/// 打开了的数据密钥：一个存储位置上的一把。
pub struct DataKey {
    pub(crate) id: KeyId,
    pub(crate) location: LocationId,
    cipher: XChaCha20Poly1305,
}

impl std::fmt::Debug for DataKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "DataKey({})", self.id)
    }
}

impl DataKey {
    pub(crate) fn new(id: KeyId, location: LocationId, secret: &Secret) -> Self {
        Self {
            id,
            location,
            cipher: secret.cipher(),
        }
    }

    /// 一起认证的：开头的明文部分、是哪个 object、在哪个存储位置。
    fn context(&self, clear: &[u8], object: ObjectId) -> [u8; CLEAR + 32] {
        let mut out = [0; CLEAR + 32];
        out[..CLEAR].copy_from_slice(clear);
        out[CLEAR..CLEAR + 16].copy_from_slice(&object.0);
        out[CLEAR + 16..].copy_from_slice(&self.location.0);
        out
    }

    /// 把 `object` 的内容加密成一份副本。
    pub(crate) fn seal(&self, object: ObjectId, data: &[u8]) -> Vec<u8> {
        self.seal_with(object, data, &random_nonce())
    }

    fn seal_with(
        &self,
        object: ObjectId,
        data: &[u8],
        nonce: &chacha20poly1305::XNonce,
    ) -> Vec<u8> {
        let mut out = Vec::with_capacity(COPY_OVERHEAD + data.len());
        out.extend_from_slice(MAGIC);
        out.push(VERSION);
        out.extend_from_slice(&self.id.0);
        let context = self.context(&out, object);
        out.extend_from_slice(nonce);
        out.extend_from_slice(data);
        let tag = self
            .cipher
            .encrypt_inout_detached(nonce, &context, (&mut out[HEAD..]).into())
            .expect("一个 object 不会超过算法的上限");
        out.extend_from_slice(&tag);
        out
    }

    /// 解开一份副本。开头不对、内容改过、是别的 object 或别的存储位置的都打不开：这份副本坏了。
    pub(crate) fn open(
        &self,
        object: ObjectId,
        mut copy: Vec<u8>,
    ) -> Result<Vec<u8>, NotAuthentic> {
        if copy.len() < COPY_OVERHEAD
            || copy[..7] != MAGIC[..]
            || copy[7] != VERSION
            || copy[8..CLEAR] != self.id.0
        {
            return Err(NotAuthentic);
        }
        let context = self.context(&copy[..CLEAR], object);
        let nonce = nonce_of(&copy[CLEAR..HEAD]);
        let end = copy.len() - TAG;
        let tag = copy[end..].try_into().map_err(|_| NotAuthentic)?;
        self.cipher
            .decrypt_inout_detached(&nonce, &context, (&mut copy[HEAD..end]).into(), &tag)
            .map_err(|_| NotAuthentic)?;
        // 不另外分配：把内容挪到开头。
        copy.truncate(end);
        copy.drain(..HEAD);
        Ok(copy)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::hex;

    fn key() -> DataKey {
        DataKey::new(KeyId([3; 16]), LocationId([5; 16]), &Secret([9; 32]))
    }

    /// 格式定下来就不能变：以前写的要读得回来。
    #[test]
    fn the_format_of_an_encrypted_copy_is_fixed() {
        let k = key();
        let object = ObjectId([1; 16]);
        let copy = k.seal_with(object, b"hello", &nonce_of(&[7; 24]));
        assert_eq!(
            hex(&copy),
            "4653434f5059000103030303030303030303030303030303070707070707070707070707070707070707070707070707603cfe28e0408bc8e9e9c666fca760400dca618c2b"
        );
        assert_eq!(copy.len(), 5 + COPY_OVERHEAD);
        assert_eq!(k.open(object, copy).unwrap(), b"hello");
    }

    #[test]
    fn every_changed_byte_and_every_swap_is_noticed() {
        let k = key();
        let object = ObjectId([1; 16]);
        let copy = k.seal(object, b"some content");
        for i in 0..copy.len() {
            let mut bad = copy.clone();
            bad[i] ^= 0x10;
            assert!(k.open(object, bad).is_err(), "第 {i} 个字节");
            assert!(k.open(object, copy[..i].to_vec()).is_err());
        }
        let mut longer = copy.clone();
        longer.push(0);
        assert!(k.open(object, longer).is_err());
        // 别的 object 的、别的存储位置的、密钥不对的、编号对而密钥不对的。
        assert!(k.open(ObjectId([2; 16]), copy.clone()).is_err());
        for other in [
            DataKey::new(k.id, LocationId([6; 16]), &Secret([9; 32])),
            DataKey::new(k.id, k.location, &Secret([8; 32])),
            DataKey::new(KeyId([4; 16]), k.location, &Secret([9; 32])),
        ] {
            assert!(other.open(object, copy.clone()).is_err());
        }
        assert_eq!(k.open(object, copy).unwrap(), b"some content");
        // 空的也有认证。
        let empty = k.seal(object, b"");
        assert_eq!(empty.len(), COPY_OVERHEAD);
        assert!(k.open(object, empty).unwrap().is_empty());
    }

    #[test]
    fn the_same_content_never_looks_the_same_twice() {
        let k = key();
        let object = ObjectId([1; 16]);
        assert_ne!(k.seal(object, b"x"), k.seal(object, b"x"));
    }
}
