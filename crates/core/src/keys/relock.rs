//! 元数据库里锁着的密钥改用另一把主密钥锁。

use super::cipher::{KeyId, Secret};
use super::{
    Holds, KeyError, LockedKey, current_master, data_keys, fs_bytes, old_masters,
    put_current_master, put_data_key, put_old_master,
};
use crate::meta::Meta;
use crate::storage::LocationId;
use crate::util::now_ms;

/// 用当前的主密钥重新锁一遍元数据库里还是旧主密钥锁着的（数据密钥和旧主密钥）。锁着它的主密钥现在没有
/// 的先不动：那个存储位置接入时从它的密钥文件换过来，或者等用户导入。
pub(crate) fn relock(meta: &Meta) -> Result<(), KeyError> {
    match meta.with(|c| current_master(c))? {
        Some(current) => relock_what(meta, current, false, |k| meta.master(k.locked_by).is_ok()),
        None => Ok(()),
    }
}

/// 让 `to` 成为当前的主密钥：全部数据密钥和旧的主密钥（包括原来当前的那把）改用它锁着。先全部打得开、
/// 重新锁好，再在一个事务里换过去。`leaked` 时现在的全部密钥也在这个事务里标成泄露了的。调用方拿着
/// [`super::Keys::change`]。
pub(crate) fn relock_to(meta: &Meta, to: KeyId, leaked: bool) -> Result<(), KeyError> {
    relock_what(meta, to, leaked, |k| meta.master(k.locked_by).is_ok())
}

fn relock_what(
    meta: &Meta,
    to: KeyId,
    leaked: bool,
    only: impl Fn(&LockedKey) -> bool,
) -> Result<(), KeyError> {
    let fs = fs_bytes(meta)?;
    #[allow(clippy::type_complexity)]
    let (current, data, old): (_, Vec<(LocationId, LockedKey)>, Vec<LockedKey>) =
        meta.with(|c| {
            let mut st =
                c.prepare("SELECT DISTINCT location_id FROM data_key WHERE locked_by<>?1")?;
            let mut stale = Vec::new();
            let rows = st.query_map([to.0.as_slice()], |r| r.get::<_, Vec<u8>>(0))?;
            for loc in rows {
                let loc = LocationId(crate::data::to16(loc?)?);
                let keys = data_keys(c, loc)?.into_iter();
                stale.extend(keys.filter(|k| k.locked_by != to).map(|k| (loc, k)));
            }
            let mut old = old_masters(c)?;
            old.retain(|k| k.locked_by != to);
            Ok((super::current(c)?, stale, old))
        })?;
    let (mut data, mut old) = (data, old);
    data.retain(|(_, k)| only(k));
    old.retain(|k| only(k));
    let changed = current.is_none_or(|(id, _)| id != to);
    if !changed && data.is_empty() && old.is_empty() {
        return Ok(());
    }
    let holder = meta.master(to)?;
    let lock = |holds, id, secret: &Secret, at| {
        LockedKey::lock(fs, holds, (id, secret, at), (to, &holder))
    };
    let again = |holds, k: &LockedKey| -> Result<LockedKey, KeyError> {
        let master = meta.master(k.locked_by)?;
        let secret = match k.is_given_up() {
            // 找回来了。
            true => master,
            false => k.open(fs, holds, &master).map_err(|_| {
                KeyError::Damaged(format!("锁着的密钥（编号 {}）坏了", k.id.short()))
            })?,
        };
        Ok(LockedKey {
            leaked: k.leaked,
            ..lock(holds, k.id, &secret, k.created_at_ms)
        })
    };
    let mut new_data = Vec::new();
    for (loc, k) in &data {
        new_data.push((*loc, again(Holds::Data(*loc), k)?));
    }
    let mut new_old = Vec::new();
    for k in old.iter().filter(|k| k.id != to) {
        new_old.push(again(Holds::Master, k)?);
    }
    if let Some((id, at)) = current.filter(|_| changed) {
        new_old.push(lock(Holds::Master, id, &meta.master(id)?, at));
    }
    meta.with(|c| {
        let tx = c.transaction()?;
        for (loc, k) in &new_data {
            put_data_key(&tx, *loc, k)?;
            // 它的密钥文件里还是以前锁的，写了新的才算换好。
            tx.execute(
                "UPDATE location SET key_file_master=NULL WHERE location_id=?1",
                [loc.0.as_slice()],
            )?;
        }
        for k in &new_old {
            put_old_master(&tx, k)?;
        }
        if changed {
            put_current_master(&tx, to, now_ms())?;
        }
        if leaked {
            // 没有能重新锁的，泄露了的那把也打不开。
            for table in ["data_key", "master_key"] {
                let sql = format!("UPDATE {table} SET leaked=1 WHERE locked_by=?1");
                tx.execute(&sql, [to.0.as_slice()])?;
            }
            crate::encryption::begin_leak(&tx)?;
        }
        tx.commit()?;
        Ok(())
    })?;
    Ok(())
}
