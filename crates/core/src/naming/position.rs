//! 目录项在目录里的位置：读目录按它往下读，读到哪里就是一个位置，不是第几项。
//!
//! 位置由名字的散列决定，在目录里不重复，目录项在它就不变。所以两次读之间删了、建了别的项，
//! 没动过的项既不会漏也不会重复；重启之后、换一次打开接着读也一样。用散列而不是递增的号，
//! 是因为改名覆盖（编辑器保存文件的做法）之后同一个名字还在原处，不会跑到已经读过的那一边；
//! 一边列一边新建时，新的项也不会总排在最后，让列目录的程序永远列不完。

use rusqlite::{Connection, OptionalExtension, params};

use super::{FsError, Ino};

/// 前面的留给 `.` 和 `..`（以及“从头开始”）。
const FIRST: i64 = 3;
/// 位置小于它：在 32 位以内，32 位的程序也读得了。
const LIMIT: i64 = 1 << 31;

/// 从哪个位置开始找空位。
fn start(name: &str) -> i64 {
    // FNV-1a，高低两半叠在一起。
    let h = name.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
    });
    FIRST + ((h ^ (h >> 32)) % (LIMIT - FIRST) as u64) as i64
}

fn next(pos: i64) -> i64 {
    if pos + 1 == LIMIT { FIRST } else { pos + 1 }
}

/// 找一个没有被占的：同一个目录里位置不重复由这里保证（在写事务里调用），索引只管快。
/// `parent` 里名字是 `name` 的新目录项放在哪个位置。
pub(super) fn place(c: &Connection, parent: Ino, name: &str) -> Result<i64, FsError> {
    let mut taken = c.prepare_cached("SELECT 1 FROM dentry WHERE parent=?1 AND pos=?2")?;
    let mut pos = start(name);
    while taken
        .query_row(params![parent as i64, pos], |_| Ok(()))
        .optional()?
        .is_some()
    {
        pos = next(pos);
    }
    Ok(pos)
}

/// 给没有位置的旧元数据库里的全部目录项算出位置。
pub(crate) fn place_all(c: &Connection) -> rusqlite::Result<()> {
    let mut read = c.prepare("SELECT parent, name FROM dentry ORDER BY parent, name")?;
    let all = read
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<Vec<(i64, String)>, _>>()?;
    let mut write = c.prepare("UPDATE dentry SET pos=?1 WHERE parent=?2 AND name=?3")?;
    let mut current = None;
    let mut taken = std::collections::HashSet::new();
    for (parent, name) in all {
        if current != Some(parent) {
            current = Some(parent);
            taken.clear();
        }
        let mut pos = start(&name);
        while !taken.insert(pos) {
            pos = next(pos);
        }
        write.execute(params![pos, parent, name])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 两个散列相同的名字。
    fn colliding() -> (String, String) {
        let mut seen = std::collections::HashMap::new();
        for i in 0.. {
            let name = format!("n{i}");
            if let Some(old) = seen.insert(start(&name), name.clone()) {
                return (old, name);
            }
        }
        unreachable!()
    }

    #[test]
    fn colliding_names_get_different_positions_whether_new_or_upgraded() {
        let (a, b) = colliding();
        let table = "CREATE TABLE dentry(parent INTEGER, name TEXT, ino INTEGER, pos INTEGER,
                     PRIMARY KEY(parent, name)) WITHOUT ROWID;";
        let positions = |c: &Connection| -> Vec<i64> {
            c.prepare("SELECT pos FROM dentry WHERE parent=1 ORDER BY pos")
                .unwrap()
                .query_map([], |r| r.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };
        let insert = "INSERT INTO dentry VALUES(?1, ?2, 5, ?3)";
        let new = Connection::open_in_memory().unwrap();
        new.execute_batch(table).unwrap();
        let old = Connection::open_in_memory().unwrap();
        old.execute_batch(table).unwrap();
        for (parent, name) in [(1, &a), (1, &b), (2, &a)] {
            let pos = place(&new, parent as Ino, name).unwrap();
            new.execute(insert, params![parent, name, pos]).unwrap();
            old.execute(insert, params![parent, name, 0]).unwrap();
        }
        place_all(&old).unwrap();
        assert_eq!(positions(&new), [start(&a), next(start(&a))]);
        assert_eq!(positions(&old), positions(&new));
        assert_eq!(next(LIMIT - 1), FIRST);
    }
}
