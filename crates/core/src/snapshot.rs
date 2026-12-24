//! 元数据库快照：把元数据库的一致拷贝放进存储位置的快照区，元数据库丢失时从那里恢复。
//!
//! - 取：[`take`] 在使用中取一份快照（见 [`Meta::snapshot_to`]），放到所有能接收新数据的存储位置，
//!   读回核对，再清理这个存储位置上更早的快照（只留最新的 [`keep`] 份）。它是一种后台任务
//!   （[`crate::tasks::Kind::Snapshot`]），常驻进程按 [`every`] 定期做，也可以手动做。
//! - 名字：`fs-<文件系统 id>-<序号>-<UTC 时间到毫秒>-<大小>-<CRC32>.<样子>`（[`SnapshotName`]），不要
//!   元数据库也能认出属于哪个文件系统、怎样核对。新旧按序号比（每取一份加一，记在元数据库里），
//!   不按时间：时钟可能不准。样子（[`Form`]）是 `db.zst`（压缩过的）、
//!   `db.zst.enc`（压缩之后加密的，有存储位置启用了加密时放到哪里都是它）。大小和 CRC32 说的是存下的
//!   字节。
//! - 恢复：[`scan`] 和 [`recover`] 只用存储位置的实例，不需要元数据库。

mod name;
mod recover;
mod state;

pub use name::{Form, SnapshotName, format_time, readable_time};
pub use recover::{
    Found, RecoverError, Recovered, Source, Unlock, check_backup, is_encrypted_backup, later_than,
    recover, restore_backup, scan,
};
pub use state::{
    BUILTIN_EVERY, BUILTIN_KEEP, Every, MAX_KEEP, MIN_EVERY_MS, NETWORK_EVERY_MS, RETRY_MS,
    SnapshotReport, due_at, every, keep, last, next_at, set_every, set_keep,
};
pub(crate) use state::{
    EncryptedBackups, Placed, all_placed, ask_soon, encrypted_backups, raise_seq, taking_with,
    wants_replacing,
};

use std::io::Write;
use std::path::Path;

use crate::data::{DataError, DataLayer};
use crate::keys::stream::Sealer;
use crate::keys::{KeyId, LockedKey, Secret};
use crate::meta::Meta;
use crate::placement::{DesiredState, LocationInfo, ObservedState};
use crate::recovery::{self, TempFile};
use crate::snapshot::state::{
    SOON_KEY, TAKING_KEY, next_seq, note_backup, note_placed, placed, record, replacing_leaked,
};
use crate::storage::{ObjectStore, StorageError};

/// 压缩的档次：比 object 用的多省一些，快照不在写入的路上。
const ZSTD_LEVEL: i32 = 3;

/// 这一份取的时间，和序号一样取之前写进去：名字没有认证，恢复时拿它们和名字对。
const TAKEN_KEY: &str = "snapshot_taken";

/// 一边写一边算 CRC32 和字节数的输出。
struct Summer {
    hasher: crc32fast::Hasher,
    len: u64,
}

impl Write for Summer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.hasher.update(buf);
        self.len += buf.len() as u64;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// 文件的（大小，CRC32）。
fn sum_file(path: &Path) -> std::io::Result<(u64, u32)> {
    let mut f = std::fs::File::open(path)?;
    let mut s = Summer {
        hasher: crc32fast::Hasher::new(),
        len: 0,
    };
    std::io::copy(&mut f, &mut s)?;
    Ok((s.len, s.hasher.finalize()))
}

/// 一份取好的快照里有意义的内容的摘要：和上一份比，看有没有改动。不算恢复之后没有用处的，和只是做了
/// 一遍维护就会变的：任务记录、后台事件、待删除表、副本的核对时间和到期时间、快照自己的记录。
fn content_digest(path: &Path) -> Result<String, DataError> {
    use sha2::{Digest, Sha256};
    let c =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut h = Sha256::new();
    // 升级过结构的算有改动。
    let version = crate::meta::version_of(&c)?;
    h.update(version.to_le_bytes());
    let tables: Vec<String> = c
        .prepare(
            "SELECT name FROM sqlite_master WHERE type='table'
               AND name NOT IN ('task_record', 'event', 'reclaim_queue') AND name NOT LIKE 'sqlite_%'
             ORDER BY name",
        )?
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    for table in tables {
        let columns: Vec<String> = c
            .prepare("SELECT name FROM pragma_table_info(?1) ORDER BY cid")?
            .query_map([&table], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .filter(|n| table != "replica" || !matches!(n.as_str(), "verified_at" | "expire_at"))
            .collect();
        let only = match table.as_str() {
            "param" => {
                r"WHERE key NOT LIKE 'snapshot\_%' ESCAPE '\' AND key NOT LIKE '%last%check%'
                 AND key NOT IN ('reconcile_requested')"
            }
            _ => "",
        };
        h.update(format!("\0{table}\0{}\0", columns.join(",")));
        let mut st = c.prepare(&format!(
            "SELECT {} FROM {table} {only}",
            columns.join(", ")
        ))?;
        let mut rows = st.query([])?;
        while let Some(r) = rows.next()? {
            for i in 0..columns.len() {
                use rusqlite::types::ValueRef;
                match r.get_ref(i)? {
                    ValueRef::Null => h.update([0]),
                    ValueRef::Integer(v) => {
                        h.update([1]);
                        h.update(v.to_le_bytes());
                    }
                    ValueRef::Real(v) => {
                        h.update([2]);
                        h.update(v.to_le_bytes());
                    }
                    ValueRef::Text(v) | ValueRef::Blob(v) => {
                        h.update([3]);
                        h.update((v.len() as u64).to_le_bytes());
                        h.update(v);
                    }
                }
            }
        }
    }
    Ok(crate::util::hex(&h.finalize()[..16]))
}

/// 用来加密快照和备份的：文件系统 id、当前的主密钥、锁着的旧主密钥。
struct Lock {
    fs: [u8; 16],
    master: (KeyId, Secret),
    old: Vec<LockedKey>,
}

/// 有存储位置启用了加密时，放出去的都要加密：取出要用的主密钥。没有主密钥时报错，不能退回不加密的。
fn lock_for(meta: &Meta) -> Result<Option<Lock>, DataError> {
    let (used, current, old) = meta.with(|c| {
        Ok((
            crate::keys::in_use(c)?,
            crate::keys::current_master(c)?,
            crate::keys::old_masters(c)?,
        ))
    })?;
    let Some(id) = current.filter(|_| used) else {
        return Ok(None);
    };
    let secret = meta.master(id).map_err(|e| {
        DataError::NotNow(match e {
            crate::keys::KeyError::NoMaster(id) => format!(
                "元数据库快照和备份要用主密钥加密，这台机器上没有它（编号 {}）：先导入它的备份（key import，或者网页的“加密”页）",
                id.short()
            ),
            e => format!("元数据库快照和备份要用主密钥加密，但是{e}"),
        })
    })?;
    Ok(Some(Lock {
        fs: crate::keys::fs_bytes(meta)?,
        master: (id, secret),
        old,
    }))
}

/// 把 `src`（一份完整的数据库文件）压缩、按 `lock` 加密，写成新文件 `dest`（只有本人能读写），落盘。
fn pack(src: &Path, dest: &Path, lock: Option<&Lock>) -> std::io::Result<()> {
    let mut from = std::fs::File::open(src)?;
    let out = std::io::BufWriter::with_capacity(1 << 18, crate::meta::new_private_file(dest)?);
    let compress = |from: &mut std::fs::File, out: &mut dyn Write| -> std::io::Result<()> {
        let mut z = zstd::stream::write::Encoder::new(out, ZSTD_LEVEL)?;
        z.include_checksum(true)?;
        std::io::copy(from, &mut z)?;
        z.finish()?;
        Ok(())
    };
    let out = match lock {
        Some(l) => {
            let mut sealer = Sealer::new(out, l.fs, (l.master.0, &l.master.1), &l.old)?;
            compress(&mut from, &mut sealer)?;
            sealer.finish()?
        }
        None => {
            let mut out = out;
            compress(&mut from, &mut out)?;
            out
        }
    };
    out.into_inner().map_err(|e| e.into_error())?.sync_all()
}

/// 把元数据库的一份备份写成 `dest`（不能已存在）。有存储位置启用了加密、又没有要求 `plain` 时是加密的
/// （和加密的快照一样的格式），否则是原样的数据库文件。返回是不是加密的。
pub fn backup(meta: &Meta, dest: &Path, plain: bool) -> Result<bool, DataError> {
    let lock = if plain { None } else { lock_for(meta)? };
    let Some(lock) = lock else {
        meta.backup_to(dest)?;
        return Ok(false);
    };
    if dest.symlink_metadata().is_ok() {
        return Err(DataError::Meta(format!(
            "{} 已存在，不覆盖",
            dest.display()
        )));
    }
    // 没有加密的拷贝只留在元数据库旁边，用完就删，不到用户指定的地方去。
    let tmp = temp_file(meta);
    meta.backup_to(&tmp.0)?;
    let at = |e: std::io::Error| DataError::Meta(format!("{}：{e}", dest.display()));
    let written = pack(&tmp.0, dest, Some(&lock))
        .and_then(|()| crate::storage::local::sync_dir(dir_of(dest)));
    if let Err(e) = written {
        if e.kind() != std::io::ErrorKind::AlreadyExists {
            let _ = std::fs::remove_file(dest);
        }
        return Err(at(e));
    }
    // 换主密钥之后靠它说清旧主密钥还有什么用得上；备份已经做成，记不下不算失败。
    let _ = note_backup(meta, lock.master.0, dest);
    Ok(true)
}

/// 文件所在的目录。
fn dir_of(path: &Path) -> &Path {
    path.parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

/// 取快照的临时文件：放在元数据库旁边（同一个盘，取快照不跨盘）；内存里的元数据库、所在的目录
/// 也不在了的，放在系统的
/// 临时目录。
fn temp_file(meta: &Meta) -> TempFile {
    match meta.path() {
        Some(p) if dir_of(p).is_dir() => TempFile::beside(p, recovery::SNAPSHOT),
        _ => TempFile::beside(&std::env::temp_dir().join("filestore"), recovery::SNAPSHOT),
    }
}

/// 取一份快照，放到所有能接收新数据的存储位置，读回核对，再清理各存储位置上更早的快照。
/// 每处理一个存储位置之前调用 `progress(已处理的个数, 总数)`，返回假时停下（已经放好的留着）。
/// 结果记进元数据库。一份也没放成时返回错误（结果照样记下；还没有存储位置时不记：不是做了没成，
/// 记下会推迟添加之后的第一次）。
///
/// 先看有没有存储位置能放、元数据库所在的盘放不放得下临时文件，再取：没有地方放时不白取一份。
///
/// 上一份之后元数据库没有改动、它又还在的存储位置不再放。
pub fn take(
    layer: &DataLayer,
    progress: &mut dyn FnMut(usize, usize) -> bool,
) -> Result<SnapshotReport, DataError> {
    take_with(layer, false, progress)
}

/// 同 [`take`]；`scheduled` 是定期做的：经过网络的存储位置一天最多放一次（[`NETWORK_EVERY_MS`]）。
pub fn take_with(
    layer: &DataLayer,
    scheduled: bool,
    progress: &mut dyn FnMut(usize, usize) -> bool,
) -> Result<SnapshotReport, DataError> {
    let meta = layer.meta();
    let mut report = SnapshotReport {
        at_ms: crate::util::now_ms(),
        ..Default::default()
    };
    let fail = |mut report: SnapshotReport, e: DataError| {
        report.error = Some(e.to_string());
        record(meta, &report);
        Err(e.told("没有取成：", ""))
    };
    let mut locations = layer.location_view();
    if locations.is_empty() {
        return Err(DataError::NotNow(
            "还没有存储位置，没有地方放：先添加存储位置".into(),
        ));
    }
    locations.sort_by(|a, b| a.name.cmp(&b.name));
    let fs_id = match meta.fs_id() {
        Ok(id) => id,
        Err(e) => return fail(report, e),
    };
    let keep = keep(meta)?.value;
    let total = locations.len();
    let refused: Vec<Option<String>> = locations.iter().map(|l| cannot_take(layer, l, 0)).collect();
    if refused.iter().all(Option::is_some) {
        for (l, why) in locations.iter().zip(refused) {
            report
                .skipped
                .push((l.name.clone(), why.unwrap_or_default()));
        }
        record(meta, &report);
        return Err(DataError::NotNow(report.failure()));
    }
    if !progress(0, total) {
        report.cancelled = true;
        record(meta, &report);
        return Ok(report);
    }
    if let Err(e) = room_for_copy(meta) {
        return fail(report, DataError::NotNow(e));
    }
    // 尽快做一次的请求：做着的时候又来的留着。
    let asked = meta.get_param(SOON_KEY)?.is_some();
    if asked {
        meta.put_param(SOON_KEY, None)?;
    }
    let ask_again = |r: &SnapshotReport| {
        if asked && (!r.ok() || r.cancelled) {
            let _ = meta.with(|c| ask_soon(c));
        }
    };
    let fail = |report: SnapshotReport, e: DataError| {
        ask_again(&SnapshotReport::default());
        fail(report, e)
    };
    // 要加密而没有主密钥时一份也不放：不能退回不加密的。
    // 先记下用哪一把再取它：这之后换主密钥的看得到记的，这之前换的这里拿到的就是新的。
    let lock = loop {
        let now = meta.with(|c| crate::keys::current_master(c))?;
        meta.put_param(TAKING_KEY, now.map(|m| m.to_string()).as_deref())?;
        match lock_for(meta) {
            Ok(l) if l.as_ref().is_none_or(|l| Some(l.master.0) == now) => break l,
            Ok(_) => {}
            Err(e) => return fail(report, e),
        }
    };
    let master = lock.as_ref().map(|l| l.master.0);
    // 先记下序号再取：快照里的序号就是它自己的，从它恢复之后接着往下排。
    let seq = match next_seq(meta) {
        Ok(n) => n,
        Err(e) => return fail(report, e),
    };
    if let Err(e) = meta.put_param(TAKEN_KEY, Some(&report.at_ms.to_string())) {
        return fail(report, e);
    }
    let tmp = temp_file(meta);
    if let Err(e) = meta.snapshot_to(&tmp.0) {
        return fail(report, e);
    }
    let digest = match content_digest(&tmp.0) {
        Ok(d) => d,
        Err(e) => return fail(report, e),
    };
    let packed = temp_file(meta);
    if let Err(e) = pack(&tmp.0, &packed.0, lock.as_ref()) {
        return fail(
            report,
            DataError::NotNow(format!("压缩取好的快照时出错：{e}")),
        );
    }
    drop(tmp);
    let (size, crc) = match sum_file(&packed.0) {
        Ok(v) => v,
        Err(e) => return fail(report, DataError::NotNow(format!("读不出取好的快照：{e}"))),
    };
    let name = SnapshotName {
        fs_id: fs_id.clone(),
        seq,
        at_ms: report.at_ms,
        size,
        crc,
        form: match &lock {
            Some(_) => Form::Encrypted,
            None => Form::Compressed,
        },
    };
    report.name = name.format();
    report.size = size;
    for (i, l) in locations.iter().enumerate() {
        if !progress(i, total) {
            report.cancelled = true;
            break;
        }
        let skip = cannot_take(layer, l, size);
        if let Some(why) = skip {
            report.skipped.push((l.name.clone(), why));
            continue;
        }
        let Some(store) = layer.store_of(l.id) else {
            report.skipped.push((l.name.clone(), "没有接入".into()));
            continue;
        };
        // 上一份还在、是现在这样存的：没有改动就不用再放；定期做的，网络上的隔够一天再放。
        // 怀疑主密钥泄露之后还没有换完的，总要再放。
        let last = match replacing_leaked(meta, l.id)? {
            true => None,
            false => placed(meta, l.id)?,
        };
        if let Some(p) = last.filter(|p| p.master == master) {
            let same = p.digest == digest;
            let recent = scheduled
                && store.network()
                && p.at_ms <= report.at_ms
                && report.at_ms - p.at_ms < NETWORK_EVERY_MS;
            let there = (same || recent)
                && store
                    .list_snapshots()
                    .is_ok_and(|names| names.contains(&p.name));
            if there {
                // 上次没有删掉的，再删一次。
                if p.leftover
                    && let Some(kept) = SnapshotName::parse(&p.name)
                {
                    let done = prune(store.as_ref(), &kept, keep, false);
                    report.pruned += done.removed;
                    let leftover = done.failed;
                    note_placed(meta, l.id, &Placed { leftover, ..p })?;
                }
                match same {
                    true => report.unchanged.push(l.name.clone()),
                    false => report.recent.push(l.name.clone()),
                }
                continue;
            }
        }
        match place(store.as_ref(), &packed.0, &report.name, size, crc) {
            Ok(()) => {
                report.written.push(l.name.clone());
                let mut now = Placed {
                    digest: digest.clone(),
                    at_ms: report.at_ms,
                    master,
                    name: report.name.clone(),
                    leftover: true,
                };
                note_placed(meta, l.id, &now)?;
                let leaked = replacing_leaked(meta, l.id)?;
                let done = prune(store.as_ref(), &name, keep, leaked);
                now.leftover = done.failed || leaked && !only_this_left(store.as_ref(), &name);
                note_placed(meta, l.id, &now)?;
                report.pruned += done.removed;
                if done.newer > 0 {
                    report.newer.push((l.name.clone(), done.newer));
                }
            }
            Err(StorageError::Unsupported) => {
                let none = Placed {
                    digest: "-".into(),
                    at_ms: report.at_ms,
                    master,
                    name: "-".into(),
                    leftover: false,
                };
                note_placed(meta, l.id, &none)?;
                report
                    .skipped
                    .push((l.name.clone(), "驱动没有快照区".into()));
            }
            Err(e) => report.failed.push((l.name.clone(), e.to_string())),
        }
    }
    if !report.cancelled {
        progress(total, total);
    }
    record(meta, &report);
    ask_again(&report);
    if report.ok() || report.cancelled {
        Ok(report)
    } else {
        Err(DataError::NotNow(report.failure()))
    }
}

/// 有没有地方可放快照：待启用的不算，只有它们时不到时候就去做（总会失败）。
pub fn wanted(view: &dyn crate::placement::Locations) -> bool {
    let locations = view.locations();
    locations.iter().any(|l| l.desired != DesiredState::Pending)
}

/// 这个存储位置不能放 `size` 字节的快照的原因；能放是 `None`。
fn cannot_take(layer: &DataLayer, l: &LocationInfo, size: u64) -> Option<String> {
    let why = match (l.desired, l.observed) {
        (DesiredState::Enabled, ObservedState::Online) if layer.store_of(l.id).is_none() => {
            "没有接入"
        }
        (DesiredState::Enabled, ObservedState::Online) => match l.free {
            Some(free) if free <= l.reserve.saturating_add(size) => {
                if l.reserve > 0 {
                    "放下快照之后可用空间会不高于保留空间"
                } else {
                    "空间不够"
                }
            }
            _ => return None,
        },
        (DesiredState::Enabled, _) => "离线，或正在确认是不是离线",
        (desired, _) => desired.label(),
    };
    Some(why.into())
}

/// 取快照的临时拷贝之外至少再留出的空间：拷贝大小的百分之几，和这么多字节，取大的。初值，是推测。
const MARGIN_PERCENT: u64 = 5;
const MARGIN_MIN: u64 = 64 * 1024 * 1024;

/// 放一份 `size` 字节的临时拷贝，盘上至少要有多少可用空间。
fn needed_for_copy(size: u64) -> u64 {
    size.saturating_add((size / 100 * MARGIN_PERCENT).max(MARGIN_MIN))
}

/// 元数据库所在的盘放不放得下取快照的临时文件。只看实际的可用空间：这份拷贝很快就删，可以用这个盘上
/// 存储位置的保留空间，否则盘满到保留空间之后哪里都得不到新的快照。查不出来时当作放得下。
fn room_for_copy(meta: &Meta) -> Result<(), String> {
    let Some(path) = meta.path() else {
        return Ok(());
    };
    let disk = crate::storage::local::disk_free(dir_of(path));
    let (Ok(free), Ok(size)) = (disk, meta.size()) else {
        return Ok(());
    };
    let needed = needed_for_copy(size);
    if free >= needed {
        return Ok(());
    }
    let text = crate::reserve::size_text;
    Err(format!(
        "元数据库所在的盘空间不够：取快照要先在它旁边放一份临时的拷贝（约 {}），加上余量要有 {} 可用，现在只有 {}",
        text(size),
        text(needed),
        text(free),
    ))
}

/// 把快照放进一个存储位置的快照区并读回核对；核对不对就删掉它。
fn place(
    store: &dyn ObjectStore,
    file: &Path,
    name: &str,
    size: u64,
    crc: u32,
) -> Result<(), StorageError> {
    let mut f = std::fs::File::open(file).map_err(|e| StorageError::Transient(e.to_string()))?;
    store.put_snapshot(name, &mut f, size)?;
    let mut s = Summer {
        hasher: crc32fast::Hasher::new(),
        len: 0,
    };
    let read = store.get_snapshot(name, &mut s);
    let good = read.is_ok() && s.len == size && s.hasher.finalize() == crc;
    if !good {
        let _ = store.delete_snapshot(name);
        return Err(match read {
            Err(e) => StorageError::Transient(format!("读回核对时出错：{e}")),
            Ok(_) => StorageError::Transient("读回核对，大小或校验和不对".into()),
        });
    }
    Ok(())
}

/// 清理一个存储位置上这个文件系统更早的快照：连刚放好的 `just` 在内留最新的 `keep` 份，
/// `just` 本身不删。序号比它大的不删、也不占份数：它们取自恢复之前，里面可能有现在没有的改动。
/// 别的文件系统的、名字读不懂的文件不动。
///
/// `just` 是加密的时，更早的没有加密的全部删掉，不管留几份：里面有全部文件名。`only` 时更早的一份也不
/// 留（怀疑主密钥泄露了）。
fn prune(store: &dyn ObjectStore, just: &SnapshotName, keep: usize, only: bool) -> Pruned {
    let Ok(names) = store.list_snapshots() else {
        return Pruned {
            failed: true,
            ..Default::default()
        };
    };
    let ours = names
        .into_iter()
        .filter_map(|n| SnapshotName::parse(&n).map(|s| (s.order(), n, s)))
        .filter(|(_, _, s)| s.fs_id == just.fs_id && s != just);
    let (newer, mut others): (Vec<_>, Vec<_>) = ours.partition(|(_, _, s)| s.seq > just.seq);
    // 新的在前；一样新的按名字，结果是确定的。
    others.sort_by(|a, b| (b.0, &b.1).cmp(&(a.0, &a.1)));
    let open = |s: &SnapshotName| just.form == Form::Encrypted && s.form != Form::Encrypted;
    let (gone, others): (Vec<_>, Vec<_>) =
        others.into_iter().partition(|(_, _, s)| only || open(s));
    let mut done = Pruned {
        newer: newer.len(),
        ..Default::default()
    };
    for (_, n, _) in gone
        .into_iter()
        .chain(others.into_iter().skip(keep.saturating_sub(1)))
    {
        match store.delete_snapshot(&n) {
            Ok(()) => done.removed += 1,
            Err(StorageError::NotFound) => {}
            Err(_) => done.failed = true,
        }
    }
    done
}

/// [`prune`] 的结果。
#[derive(Default)]
struct Pruned {
    removed: usize,
    /// 序号更大、没有动的份数。
    newer: usize,
    /// 有该删的没有删掉。
    failed: bool,
}

/// 这个存储位置上这个文件系统的快照只剩 `just`。
fn only_this_left(store: &dyn ObjectStore, just: &SnapshotName) -> bool {
    store.list_snapshots().is_ok_and(|names| {
        let mut ours = names
            .iter()
            .filter_map(|n| SnapshotName::parse(n))
            .filter(|s| s.fs_id == just.fs_id);
        ours.all(|s| s == *just)
    })
}

/// 一个存储位置上这个文件系统的快照。
#[derive(Clone, Debug)]
pub struct LocationSnapshots {
    pub location: String,
    /// 新的在前；读不出时是原因。
    pub snapshots: Result<Vec<SnapshotName>, String>,
}

/// 列出各个已接入的存储位置上这个文件系统的快照。
pub fn list(layer: &DataLayer) -> Result<Vec<LocationSnapshots>, DataError> {
    let fs_id = layer.meta().fs_id()?;
    let mut locations = layer.location_view();
    locations.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(locations
        .into_iter()
        .map(|l| LocationSnapshots {
            snapshots: match layer.store_of(l.id) {
                None => Err("没有接入".into()),
                Some(s) => match s.list_snapshots() {
                    Ok(names) => {
                        let mut v: Vec<SnapshotName> = names
                            .iter()
                            .filter_map(|n| SnapshotName::parse(n))
                            .filter(|s| s.fs_id == fs_id)
                            .collect();
                        v.sort_by_key(|a| std::cmp::Reverse(a.order()));
                        Ok(v)
                    }
                    Err(StorageError::Unsupported) => Err("驱动没有快照区".into()),
                    Err(e) => Err(e.to_string()),
                },
            },
            location: l.name,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_temporary_copy_needs_its_size_and_a_small_margin() {
        const MIB: u64 = 1024 * 1024;
        assert_eq!(needed_for_copy(0), 64 * MIB);
        assert_eq!(needed_for_copy(100 * MIB), 164 * MIB);
        assert_eq!(needed_for_copy(100 * 1024 * MIB), 105 * 1024 * MIB);
        assert_eq!(needed_for_copy(u64::MAX), u64::MAX);
    }
}
