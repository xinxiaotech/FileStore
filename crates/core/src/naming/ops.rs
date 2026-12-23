//! 改变目录树的操作：创建、链接、删除、改名、读目录、改属性。

use rusqlite::{Connection, params};

use super::{
    Attr, Ctx, DirEntry, EXEC_MASK, Fs, FsError, Ino, Inode, Kind, MAX_SYMLINK, READ_MASK, ROOT,
    RenameFlags, SetAttr, WRITE_MASK, allowed, check_name, dentry, load, position, require,
};
use crate::clock::Timestamp;
use crate::data::DataError;

fn touch_dir(tx: &Connection, ino: Ino, now: Timestamp) -> Result<(), FsError> {
    tx.execute(
        "UPDATE inode SET mtime=?1, ctime=?1 WHERE ino=?2",
        params![now.0 as i64, ino as i64],
    )?;
    Ok(())
}

fn touch_ctime(tx: &Connection, ino: Ino, now: Timestamp) -> Result<(), FsError> {
    tx.execute(
        "UPDATE inode SET ctime=?1 WHERE ino=?2",
        params![now.0 as i64, ino as i64],
    )?;
    Ok(())
}

fn add_dentry(tx: &Connection, parent: Ino, name: &str, ino: Ino) -> Result<(), FsError> {
    let pos = position::place(tx, parent, name)?;
    tx.execute(
        "INSERT INTO dentry(parent, name, ino, pos) VALUES(?1, ?2, ?3, ?4)",
        params![parent as i64, name, ino as i64, pos],
    )?;
    Ok(())
}

fn add_nlink(tx: &Connection, ino: Ino, delta: i64) -> Result<(), FsError> {
    tx.execute(
        "UPDATE inode SET nlink = nlink + ?1 WHERE ino=?2",
        params![delta, ino as i64],
    )?;
    Ok(())
}

/// 删除 `victim` 时，带粘滞位的目录只允许目录属主、文件属主和超级用户。
fn sticky_ok(ctx: &Ctx, dir: &Inode, victim: &Inode) -> bool {
    ctx.access_checked
        || dir.mode & 0o1000 == 0
        || ctx.uid == 0
        || ctx.uid == dir.uid
        || ctx.uid == victim.uid
}

/// 从 `old` 改成 `new` 最多只是去掉 setuid、setgid 位。
fn only_clears_setid(old: u16, new: u16) -> bool {
    new & !old == 0 && old & !new & !0o6000 == 0
}

fn require_dir(c: &Connection, ino: Ino) -> Result<Inode, FsError> {
    let n = require(c, ino)?;
    if n.kind != Kind::Dir {
        return Err(FsError::NotDir);
    }
    Ok(n)
}

/// `node` 是否在 `ancestor` 的子树里（含它自己）。
fn within(c: &Connection, mut node: Ino, ancestor: Ino) -> Result<bool, FsError> {
    loop {
        if node == ancestor {
            return Ok(true);
        }
        if node == ROOT {
            return Ok(false);
        }
        node = require(c, node)?.parent;
    }
}

/// 从 `root` 往下能不能走到 `node`：普通文件只要有一个名字在 `root` 下面就算。
fn reachable(c: &Connection, node: &Inode, root: Ino) -> Result<bool, FsError> {
    if root == ROOT {
        return Ok(true);
    }
    if node.kind == Kind::Dir {
        return within(c, node.ino, root);
    }
    let mut stmt = c.prepare("SELECT parent FROM dentry WHERE ino=?1")?;
    let mut rows = stmt.query(params![node.ino as i64])?;
    while let Some(r) = rows.next()? {
        if within(c, r.get::<_, i64>(0)? as u64, root)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn is_empty_dir(c: &Connection, ino: Ino) -> Result<bool, FsError> {
    let any = c.query_row(
        "SELECT 1 FROM dentry WHERE parent=?1 LIMIT 1",
        params![ino as i64],
        |_| Ok(()),
    );
    match any {
        Ok(()) => Ok(false),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(true),
        Err(e) => Err(e.into()),
    }
}

/// 改名覆盖一个普通文件：被覆盖的文件的标签（连同来源）留给改过来的文件；改过来的文件自己的
/// 非规则标签同一个键以它为准。它的规则标签一般不留（多半是按临时名字算出的，例如编辑器先写
/// 临时文件再改名覆盖原文件）；`upload` 为真时（正在上传的临时文件改名为上传完的名字，规则标签
/// 是按这个名字算的）留下被覆盖的文件没有的键。返回改过来的文件的 blob（标签变了，要重新规划）。
fn carry_tags(
    tx: &Connection,
    src: &Inode,
    dst: &Inode,
    upload: bool,
) -> Result<Option<crate::data::BlobId>, FsError> {
    let before = super::tags::tags_of(tx, src.ino)?;
    if upload {
        tx.execute(
            "DELETE FROM file_tag WHERE ino=?1 AND by_rule=1
             AND key IN (SELECT key FROM file_tag WHERE ino=?2)",
            params![src.ino as i64, dst.ino as i64],
        )?;
    } else {
        tx.execute(
            "DELETE FROM file_tag WHERE ino=?1 AND by_rule=1",
            params![src.ino as i64],
        )?;
    }
    tx.execute(
        "INSERT OR IGNORE INTO file_tag(ino, key, value, source_name, entry, note, at, by_rule, rule_id)
         SELECT ?1, key, value, source_name, entry, note, at, by_rule, rule_id
         FROM file_tag WHERE ino=?2",
        params![src.ino as i64, dst.ino as i64],
    )?;
    let after = super::tags::tags_of(tx, src.ino)?;
    Ok((before != after).then_some(src.blob).flatten())
}

impl Fs {
    pub fn lookup(&self, ctx: &Ctx, parent: Ino, name: &str) -> Result<Attr, FsError> {
        let node = self.read_conn(|c| {
            let dir = require_dir(c, parent)?;
            if !allowed(ctx, &dir, EXEC_MASK) {
                return Err(FsError::Access);
            }
            match name {
                "." => Ok(dir),
                ".." => require(c, if parent == ROOT { ROOT } else { dir.parent }),
                _ => {
                    if name.len() > super::MAX_NAME {
                        return Err(FsError::NameTooLong);
                    }
                    let ino = dentry(c, parent, name)?.ok_or(FsError::NotFound)?;
                    require(c, ino)
                }
            }
        })?;
        self.attr_of(&node)
    }

    /// 按编号找回一个 inode，不经过名字：给把挂载导出给别的机器的服务用，它重启后手里只有编号。
    /// 不检查权限（调用方自己查），但只找得到 `root` 这个目录以下的：编号是客户端给的，猜一个编号
    /// 不能读到没有挂载出来的文件。已经删除的（包括还有程序开着的）是 [`FsError::NotFound`]。
    pub fn by_number(&self, root: Ino, ino: Ino) -> Result<Attr, FsError> {
        let node = self.read_conn(|c| {
            let node = require(c, ino)?;
            if node.nlink == 0 || !reachable(c, &node, root)? {
                return Err(FsError::NotFound);
            }
            Ok(node)
        })?;
        self.attr_of(&node)
    }

    /// 按编号找一个目录的上一级，规则同 [`Fs::by_number`]；`root` 的上一级是它自己。
    pub fn parent_by_number(&self, root: Ino, ino: Ino) -> Result<Attr, FsError> {
        let dir = self.by_number(root, ino)?;
        if dir.kind != Kind::Dir {
            return Err(FsError::NotDir);
        }
        if ino == root {
            return Ok(dir);
        }
        self.by_number(root, self.parent_of_dir(ino)?)
    }

    #[allow(clippy::too_many_arguments)]
    fn create_node(
        &self,
        ctx: &Ctx,
        parent: Ino,
        name: &str,
        kind: Kind,
        mode: u16,
        umask: u16,
        target: Option<&str>,
        rdev: u32,
        rules_name: Option<&str>,
    ) -> Result<Attr, FsError> {
        check_name(name)?;
        let now = self.now();
        let mut registered = None;
        let result = self.txn(|tx| {
            let dir = require_dir(tx, parent)?;
            if !allowed(ctx, &dir, WRITE_MASK | EXEC_MASK) {
                return Err(FsError::Access);
            }
            if dir.nlink == 0 {
                return Err(FsError::NotFound);
            }
            if dentry(tx, parent, name)?.is_some() {
                return Err(FsError::Exists);
            }
            // blob 和引用它的 inode 在同一次提交里创建，失败时一起回滚。
            let blob = if kind == Kind::File {
                Some(self.data.create_in(tx)?)
            } else {
                None
            };
            let setgid = dir.mode & 0o2000 != 0;
            let (owner_uid, owner_gid) = ctx.owner.unwrap_or((ctx.uid, ctx.gid));
            let gid = if setgid { dir.gid } else { owner_gid };
            let mut mode = if kind == Kind::Symlink { 0o777 } else { mode & !umask & 0o7777 };
            if kind == Kind::Dir && setgid {
                mode |= 0o2000;
            }
            let nlink = if kind == Kind::Dir { 2 } else { 1 };
            tx.execute(
                "INSERT INTO inode(kind, mode, uid, gid, atime, mtime, ctime, nlink, parent, blob_id, target, rdev)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?5, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    kind.code(),
                    mode as i64,
                    owner_uid as i64,
                    gid as i64,
                    now.0 as i64,
                    nlink,
                    if kind == Kind::Dir { parent as i64 } else { 0 },
                    blob.map(|b| b.0.to_vec()),
                    target,
                    rdev as i64
                ],
            )?;
            let ino = tx.last_insert_rowid() as u64;
            add_dentry(tx, parent, name, ino)?;
            if kind == Kind::Dir {
                add_nlink(tx, parent, 1)?;
            }
            // 新建的普通文件按所在目录的新文件规则打标签，和文件在同一次提交里。
            if let Some(rules_name) = rules_name {
                super::rules::tag_new_file(tx, ino, parent, rules_name, now)?;
            }
            touch_dir(tx, parent, now)?;
            let node = require(tx, ino)?;
            // 按别的名字算规则的是正在上传的临时文件：记下最终的名字。
            if let Some(final_name) = rules_name.filter(|r| *r != name) {
                self.uploads
                    .lock()
                    .unwrap()
                    .insert(ino, (parent, final_name.to_string()));
                registered = Some(ino);
            }
            Ok(node)
        });
        if let (Err(_), Some(ino)) = (&result, registered) {
            self.uploads.lock().unwrap().remove(&ino);
        }
        let node = result?;
        self.changed(ctx, &[parent]);
        self.attr_of(&node)
    }

    /// 创建特殊文件（管道、套接字、字符设备、块设备）。设备文件需要超级用户。
    #[allow(clippy::too_many_arguments)]
    /// 目录的上一级（根的上一级是它自己）；不检查权限。
    pub fn parent_of_dir(&self, ino: Ino) -> Result<Ino, FsError> {
        self.read_conn(|c| {
            let n = require(c, ino)?;
            Ok(if ino == ROOT { ROOT } else { n.parent })
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn mknod(
        &self,
        ctx: &Ctx,
        parent: Ino,
        name: &str,
        kind: Kind,
        mode: u16,
        umask: u16,
        rdev: u32,
    ) -> Result<Attr, FsError> {
        match kind {
            Kind::Fifo | Kind::Socket => {}
            Kind::CharDev | Kind::BlockDev if ctx.uid == 0 || ctx.access_checked => {}
            Kind::CharDev | Kind::BlockDev => return Err(FsError::Perm),
            _ => return Err(FsError::Invalid),
        }
        self.create_node(ctx, parent, name, kind, mode, umask, None, rdev, None)
    }

    pub fn mkdir(
        &self,
        ctx: &Ctx,
        parent: Ino,
        name: &str,
        mode: u16,
        umask: u16,
    ) -> Result<Attr, FsError> {
        self.create_node(ctx, parent, name, Kind::Dir, mode, umask, None, 0, None)
    }

    /// 创建普通文件，按所在目录的新文件规则打标签。创建之后需要读写时再调用 `open`。
    pub fn create(
        &self,
        ctx: &Ctx,
        parent: Ino,
        name: &str,
        mode: u16,
        umask: u16,
    ) -> Result<Attr, FsError> {
        self.create_node(
            ctx,
            parent,
            name,
            Kind::File,
            mode,
            umask,
            None,
            0,
            Some(name),
        )
    }

    /// 创建一个之后要改名为 `final_name` 的临时文件（网页上传、WebDAV 写入先写临时名，写完
    /// 再改名）：新文件规则按最终的名字算。改名时覆盖了原文件的，按改名覆盖的规则留下原文件
    /// 的标签（见 [`Fs::rename`]）。
    pub fn create_as(
        &self,
        ctx: &Ctx,
        parent: Ino,
        name: &str,
        final_name: &str,
        mode: u16,
        umask: u16,
    ) -> Result<Attr, FsError> {
        check_name(final_name)?;
        self.create_node(
            ctx,
            parent,
            name,
            Kind::File,
            mode,
            umask,
            None,
            0,
            Some(final_name),
        )
    }

    pub fn symlink(
        &self,
        ctx: &Ctx,
        parent: Ino,
        name: &str,
        target: &str,
    ) -> Result<Attr, FsError> {
        if target.is_empty() {
            return Err(FsError::Invalid);
        }
        if target.len() > MAX_SYMLINK {
            return Err(FsError::NameTooLong);
        }
        self.create_node(
            ctx,
            parent,
            name,
            Kind::Symlink,
            0o777,
            0,
            Some(target),
            0,
            None,
        )
    }

    pub fn readlink(&self, ino: Ino) -> Result<String, FsError> {
        let node = self.read_conn(|c| require(c, ino))?;
        match (node.kind, node.target) {
            (Kind::Symlink, Some(t)) => Ok(t),
            _ => Err(FsError::Invalid),
        }
    }

    /// 给已有的非目录再加一个名字。
    pub fn link(&self, ctx: &Ctx, ino: Ino, parent: Ino, name: &str) -> Result<Attr, FsError> {
        check_name(name)?;
        let now = self.now();
        let node = self.txn(|tx| {
            let node = require(tx, ino)?;
            if node.kind == Kind::Dir {
                return Err(FsError::Perm);
            }
            // 链接数已经是 0 的（等着最后一个句柄关闭的孤儿）不能复活。
            if node.nlink == 0 {
                return Err(FsError::NotFound);
            }
            let dir = require_dir(tx, parent)?;
            if !allowed(ctx, &dir, WRITE_MASK | EXEC_MASK) {
                return Err(FsError::Access);
            }
            if dentry(tx, parent, name)?.is_some() {
                return Err(FsError::Exists);
            }
            add_dentry(tx, parent, name, ino)?;
            add_nlink(tx, ino, 1)?;
            touch_ctime(tx, ino, now)?;
            touch_dir(tx, parent, now)?;
            require(tx, ino)
        })?;
        self.changed(ctx, &[parent, ino]);
        self.attr_of(&node)
    }

    pub fn unlink(&self, ctx: &Ctx, parent: Ino, name: &str) -> Result<(), FsError> {
        check_name(name)?;
        let now = self.now();
        let ino = self.txn(|tx| {
            let dir = require_dir(tx, parent)?;
            if !allowed(ctx, &dir, WRITE_MASK | EXEC_MASK) {
                return Err(FsError::Access);
            }
            let ino = dentry(tx, parent, name)?.ok_or(FsError::NotFound)?;
            let node = require(tx, ino)?;
            if node.kind == Kind::Dir {
                return Err(FsError::IsDir);
            }
            if !sticky_ok(ctx, &dir, &node) {
                return Err(FsError::Perm);
            }
            tx.execute(
                "DELETE FROM dentry WHERE parent=?1 AND name=?2",
                params![parent as i64, name],
            )?;
            add_nlink(tx, ino, -1)?;
            touch_ctime(tx, ino, now)?;
            touch_dir(tx, parent, now)?;
            self.uploads.lock().unwrap().remove(&ino);
            Ok(ino)
        })?;
        self.changed(ctx, &[parent, ino]);
        self.maybe_purge(ino)
    }

    pub fn rmdir(&self, ctx: &Ctx, parent: Ino, name: &str) -> Result<(), FsError> {
        check_name(name)?;
        let now = self.now();
        let ino = self.txn(|tx| {
            let dir = require_dir(tx, parent)?;
            if !allowed(ctx, &dir, WRITE_MASK | EXEC_MASK) {
                return Err(FsError::Access);
            }
            let ino = dentry(tx, parent, name)?.ok_or(FsError::NotFound)?;
            let node = require(tx, ino)?;
            if node.kind != Kind::Dir {
                return Err(FsError::NotDir);
            }
            if !sticky_ok(ctx, &dir, &node) {
                return Err(FsError::Perm);
            }
            if !is_empty_dir(tx, ino)? {
                return Err(FsError::NotEmpty);
            }
            // 目录上的新文件规则不随目录删除，变成失效的规则。
            super::rules::orphan(tx, ino, now)?;
            tx.execute(
                "DELETE FROM dentry WHERE parent=?1 AND name=?2",
                params![parent as i64, name],
            )?;
            tx.execute("UPDATE inode SET nlink=0 WHERE ino=?1", params![ino as i64])?;
            add_nlink(tx, parent, -1)?;
            touch_dir(tx, parent, now)?;
            Ok(ino)
        })?;
        self.changed(ctx, &[parent, ino]);
        self.maybe_purge(ino)
    }

    pub fn rename(
        &self,
        ctx: &Ctx,
        src_parent: Ino,
        src_name: &str,
        dst_parent: Ino,
        dst_name: &str,
        flags: RenameFlags,
    ) -> Result<(), FsError> {
        check_name(src_name)?;
        check_name(dst_name)?;
        if flags.no_replace && flags.exchange {
            return Err(FsError::Invalid);
        }
        // 覆盖已存在的目标之前，先把源文件的数据刷出去，避免崩溃后目标变成空文件。
        if !flags.exchange && !flags.no_replace {
            let blob = self.read_conn(|c| {
                let Some(s) = dentry(c, src_parent, src_name)? else {
                    return Ok(None);
                };
                if dentry(c, dst_parent, dst_name)?.is_none() {
                    return Ok(None);
                }
                Ok(load(c, s)?.and_then(|n| n.blob))
            })?;
            if let Some(b) = blob {
                match self.data.flush(b) {
                    Ok(()) | Err(DataError::BlobNotFound) => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
        let now = self.now();
        let mut touched = vec![src_parent, dst_parent];
        let (removed, carried) = self.txn(|tx| {
            let sp = require_dir(tx, src_parent)?;
            let dp = require_dir(tx, dst_parent)?;
            for d in [&sp, &dp] {
                if !allowed(ctx, d, WRITE_MASK | EXEC_MASK) {
                    return Err(FsError::Access);
                }
            }
            let src_ino = dentry(tx, src_parent, src_name)?.ok_or(FsError::NotFound)?;
            let src = require(tx, src_ino)?;
            if src_parent == dst_parent && src_name == dst_name {
                return Ok((None, None));
            }
            if !sticky_ok(ctx, &sp, &src) {
                return Err(FsError::Perm);
            }
            let dst = match dentry(tx, dst_parent, dst_name)? {
                Some(i) => Some(require(tx, i)?),
                None => None,
            };
            touched.push(src.ino);
            touched.extend(dst.as_ref().map(|d| d.ino));
            if flags.exchange {
                let dst = dst.ok_or(FsError::NotFound)?;
                if !sticky_ok(ctx, &dp, &dst) {
                    return Err(FsError::Perm);
                }
                if src.kind == Kind::Dir && within(tx, dst_parent, src.ino)? {
                    return Err(FsError::Invalid);
                }
                if dst.kind == Kind::Dir && within(tx, src_parent, dst.ino)? {
                    return Err(FsError::Invalid);
                }
                tx.execute(
                    "UPDATE dentry SET ino=?1 WHERE parent=?2 AND name=?3",
                    params![dst.ino as i64, src_parent as i64, src_name],
                )?;
                tx.execute(
                    "UPDATE dentry SET ino=?1 WHERE parent=?2 AND name=?3",
                    params![src.ino as i64, dst_parent as i64, dst_name],
                )?;
                if src.kind == Kind::Dir {
                    tx.execute(
                        "UPDATE inode SET parent=?1 WHERE ino=?2",
                        params![dst_parent as i64, src.ino as i64],
                    )?;
                    add_nlink(tx, src_parent, -1)?;
                    add_nlink(tx, dst_parent, 1)?;
                }
                if dst.kind == Kind::Dir {
                    tx.execute(
                        "UPDATE inode SET parent=?1 WHERE ino=?2",
                        params![src_parent as i64, dst.ino as i64],
                    )?;
                    add_nlink(tx, dst_parent, -1)?;
                    add_nlink(tx, src_parent, 1)?;
                }
                touch_ctime(tx, src.ino, now)?;
                touch_ctime(tx, dst.ino, now)?;
                touch_dir(tx, src_parent, now)?;
                touch_dir(tx, dst_parent, now)?;
                let mut uploads = self.uploads.lock().unwrap();
                uploads.remove(&src.ino);
                uploads.remove(&dst.ino);
                return Ok((None, None));
            }
            if src.kind == Kind::Dir && within(tx, dst_parent, src.ino)? {
                return Err(FsError::Invalid);
            }
            let mut removed = None;
            let mut carried = None;
            if let Some(d) = dst {
                if flags.no_replace {
                    return Err(FsError::Exists);
                }
                // 两个名字指向同一个 inode：什么都不做。
                if d.ino == src.ino {
                    return Ok((None, None));
                }
                if !sticky_ok(ctx, &dp, &d) {
                    return Err(FsError::Perm);
                }
                match (src.kind == Kind::Dir, d.kind == Kind::Dir) {
                    (true, false) => return Err(FsError::NotDir),
                    (false, true) => return Err(FsError::IsDir),
                    (true, true) if !is_empty_dir(tx, d.ino)? => return Err(FsError::NotEmpty),
                    _ => {}
                }
                if d.kind == Kind::Dir {
                    super::rules::orphan(tx, d.ino, now)?;
                }
                if src.kind == Kind::File && d.kind == Kind::File {
                    let upload = self.uploads.lock().unwrap().get(&src.ino)
                        == Some(&(dst_parent, dst_name.to_string()));
                    carried = carry_tags(tx, &src, &d, upload)?;
                }
                tx.execute(
                    "DELETE FROM dentry WHERE parent=?1 AND name=?2",
                    params![dst_parent as i64, dst_name],
                )?;
                if d.kind == Kind::Dir {
                    tx.execute(
                        "UPDATE inode SET nlink=0 WHERE ino=?1",
                        params![d.ino as i64],
                    )?;
                    add_nlink(tx, dst_parent, -1)?;
                } else {
                    add_nlink(tx, d.ino, -1)?;
                    touch_ctime(tx, d.ino, now)?;
                }
                removed = Some(d.ino);
            }
            let pos = position::place(tx, dst_parent, dst_name)?;
            tx.execute(
                "UPDATE dentry SET parent=?1, name=?2, pos=?3 WHERE parent=?4 AND name=?5",
                params![
                    dst_parent as i64,
                    dst_name,
                    pos,
                    src_parent as i64,
                    src_name
                ],
            )?;
            if src.kind == Kind::Dir {
                tx.execute(
                    "UPDATE inode SET parent=?1 WHERE ino=?2",
                    params![dst_parent as i64, src.ino as i64],
                )?;
                add_nlink(tx, src_parent, -1)?;
                add_nlink(tx, dst_parent, 1)?;
            }
            touch_ctime(tx, src.ino, now)?;
            touch_dir(tx, src_parent, now)?;
            touch_dir(tx, dst_parent, now)?;
            // 改了名的临时文件不再算正在上传。
            self.uploads.lock().unwrap().remove(&src.ino);
            Ok((removed, carried))
        })?;
        self.changed(ctx, &touched);
        if let Some(blob) = carried {
            self.data.invalidate(&[blob]);
        }
        if let Some(ino) = removed {
            self.maybe_purge(ino)?;
        }
        Ok(())
    }

    /// 读目录：按名字排序，返回名字大于 `after` 的最多 `limit` 项（不含 `.` 和 `..`）。
    pub fn readdir(
        &self,
        ctx: &Ctx,
        ino: Ino,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<DirEntry>, FsError> {
        self.entries(
            ctx,
            ino,
            "d.name > ?2 ORDER BY d.name",
            &after.unwrap_or(""),
            limit,
        )
    }

    /// 读目录：按位置排序，返回位置大于 `after` 的最多 `limit` 项（不含 `.` 和 `..`）。从头读给 0，
    /// 接着读给上一项的位置。没动过的目录项位置不变，所以两次读之间目录里别的项变了，也不会漏掉
    /// 或重复它们。
    pub fn readdir_from(
        &self,
        ctx: &Ctx,
        ino: Ino,
        after: u64,
        limit: usize,
    ) -> Result<Vec<DirEntry>, FsError> {
        let after = i64::try_from(after).unwrap_or(i64::MAX);
        self.entries(ctx, ino, "d.pos > ?2 ORDER BY d.pos", &after, limit)
    }

    fn entries(
        &self,
        ctx: &Ctx,
        ino: Ino,
        which: &str,
        after: &dyn rusqlite::ToSql,
        limit: usize,
    ) -> Result<Vec<DirEntry>, FsError> {
        self.read_conn(|c| {
            let dir = require_dir(c, ino)?;
            if !allowed(ctx, &dir, READ_MASK) {
                return Err(FsError::Access);
            }
            let mut stmt = c.prepare(&format!(
                "SELECT d.name, d.ino, i.kind, d.pos FROM dentry d JOIN inode i ON i.ino = d.ino
                 WHERE d.parent=?1 AND {which} LIMIT ?3"
            ))?;
            let rows = stmt.query_map(params![ino as i64, after, limit as i64], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })?;
            let mut v = Vec::new();
            for row in rows {
                let (name, ino, kind, pos) = row?;
                v.push(DirEntry {
                    name,
                    ino: ino as u64,
                    kind: Kind::from_code(kind)?,
                    pos: pos as u64,
                });
            }
            Ok(v)
        })
    }

    /// 改属性。调用方已经查过权限时（[`Ctx::access_checked`]）也再对一遍属主：改权限位、属主、属组和
    /// 把时间设成某个值，只有超级用户和现在的属主可以。
    pub fn setattr(&self, ctx: &Ctx, ino: Ino, set: &SetAttr) -> Result<Attr, FsError> {
        let now = self.now();
        let (node, truncate) = self.txn(|tx| {
            let node = require(tx, ino)?;
            // 是不是属主总按现在的记录看：调用方（内核）查过，但按的是它记着的属主，经已经打开的
            // 文件改属性时它不会重新来取，记着的可能早就过时了。
            let owner = ctx.uid == 0 || ctx.uid == node.uid;
            // 别的（能改给谁、改成哪个组）调用方查过的就算数。
            let privileged = ctx.uid == 0 || ctx.access_checked;
            if ctx.access_checked && !owner && (set.uid.is_some() || set.gid.is_some()) {
                return Err(FsError::Perm);
            }
            if let Some(mode) = set.mode {
                // 有写权限的人写入或截断时，内核顺带清掉这两位，不是用户在改权限。
                let kernel_clears = ctx.access_checked && only_clears_setid(node.mode, mode);
                if !owner && !kernel_clears {
                    return Err(FsError::Perm);
                }
                tx.execute(
                    "UPDATE inode SET mode=?1 WHERE ino=?2",
                    params![(mode & 0o7777) as i64, ino as i64],
                )?;
            }
            if set.uid.is_some_and(|u| u != node.uid) && !privileged {
                return Err(FsError::Perm);
            }
            if let Some(g) = set.gid
                && g != node.gid
                && !privileged
                && !(owner && ctx.in_group(g))
            {
                return Err(FsError::Perm);
            }
            if set.uid.is_some() || set.gid.is_some() {
                tx.execute(
                    "UPDATE inode SET uid=?1, gid=?2 WHERE ino=?3",
                    params![
                        set.uid.unwrap_or(node.uid) as i64,
                        set.gid.unwrap_or(node.gid) as i64,
                        ino as i64
                    ],
                )?;
                if node.kind != Kind::Dir && ctx.uid != 0 {
                    tx.execute(
                        "UPDATE inode SET mode = mode & ?1 WHERE ino=?2",
                        params![!0o6000i64 & 0o7777, ino as i64],
                    )?;
                }
            }
            if set.atime.is_some() || set.mtime.is_some() {
                if !owner {
                    if set.times_now && allowed(ctx, &node, WRITE_MASK) {
                        // 没有所有权，但有写权限：只允许设成现在。
                    } else if set.times_now {
                        return Err(FsError::Access);
                    } else {
                        return Err(FsError::Perm);
                    }
                }
                if let Some(t) = set.atime {
                    tx.execute(
                        "UPDATE inode SET atime=?1 WHERE ino=?2",
                        params![t.0 as i64, ino as i64],
                    )?;
                }
                if let Some(t) = set.mtime {
                    tx.execute(
                        "UPDATE inode SET mtime=?1 WHERE ino=?2",
                        params![t.0 as i64, ino as i64],
                    )?;
                }
            }
            let mut truncate = None;
            if let Some(size) = set.size {
                match node.kind {
                    Kind::Dir => return Err(FsError::IsDir),
                    Kind::Symlink | Kind::Fifo | Kind::Socket | Kind::CharDev | Kind::BlockDev => {
                        return Err(FsError::Invalid);
                    }
                    Kind::File => {}
                }
                if !set.opened_for_write && !allowed(ctx, &node, WRITE_MASK) {
                    return Err(FsError::Access);
                }
                truncate = node.blob.map(|b| (b, size));
                tx.execute(
                    "UPDATE inode SET mtime=?1 WHERE ino=?2",
                    params![now.0 as i64, ino as i64],
                )?;
            }
            touch_ctime(tx, ino, now)?;
            Ok((require(tx, ino)?, truncate))
        })?;
        let truncated = truncate.map_or(Ok(()), |(blob, size)| self.data.truncate(blob, size));
        if let Some(t) = set.mtime
            && let Some(s) = self.open.lock().unwrap().get_mut(&ino)
        {
            s.retime(t);
        }
        self.changed(ctx, &[ino]);
        truncated?;
        self.attr_of(&node)
    }
}
