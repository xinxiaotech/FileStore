//! 校验和：存下的字节（压缩之后、加密之前）的 BLAKE3，32 字节。对得上的内容就是写入时的内容，不论它是
//! 谁、用什么密钥放在那里的：造不出另一份对得上的。

use rusqlite::ToSql;
use rusqlite::types::{Assign, FromSql, FromSqlResult, ValueRef};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Checksum([u8; 32]);

impl Checksum {
    pub fn of(stored: &[u8]) -> Self {
        Checksum(*blake3::hash(stored).as_bytes())
    }
}

impl ToSql for Checksum {
    fn to_sql(&self, a: Assign) -> rusqlite::Result<()> {
        self.0.to_sql(a)
    }
}

impl FromSql for Checksum {
    fn column_result(v: ValueRef<'_>) -> FromSqlResult<Self> {
        FromSql::column_result(v).map(Checksum)
    }
}
