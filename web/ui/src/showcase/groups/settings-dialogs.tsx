import { NoAnswer } from '../../api'
import { serviceAtLogin, serviceUnsupported, snapshotInfo } from '../../fixtures/settings'
import { BackupDialog, FsNameDialog, RootOwnerDialog, SnapshotSettingsDialog, StopDialog } from '../../views/SettingsView'
import type { Account } from '../../model/account'
import type { StoryGroup } from '../groups'
import { noop } from '../shared'

const me: Account = { uid: 1000, gid: 1000, user: 'user', group: 'user' }

export default {
  id: 'settings-dialogs',
  title: '设置 · 对话框',
  order: 190,
  stories: [
    { id: 'dlg-fs-name', title: '给文件系统改名', desc: '名称只用来显示；没改动时不能保存，留空是去掉名字。', bare: true, el: <FsNameDialog name="家里的文件" onCancel={noop} onSave={noop} /> },
    { id: 'dlg-root-owner', title: '修改根目录的 uid:gid', desc: '填用户名也行，下面显示它是谁。', bare: true, el: <RootOwnerDialog now={me} value="media" check={{ uid: 1001, gid: 100, user: 'media', group: 'users' }} onChange={noop} onCancel={noop} onSave={noop} /> },
    { id: 'dlg-root-owner-wrong', title: '修改根目录的 uid:gid：没有这个用户', desc: '不能保存。', bare: true, el: <RootOwnerDialog now={me} value="medai" check={{ error: '这台机器上没有用户 medai' }} onChange={noop} onCancel={noop} onSave={noop} /> },
    { id: 'dlg-snapshot-settings', title: '元数据库快照的设置', desc: '间隔按小时填，可以不定期做；保留份数 1 到 1000；都可以改回内置默认。', bare: true, el: <SnapshotSettingsDialog snapshot={{ ...snapshotInfo, everyBuiltin: false, every: 12 * 3600_000 }} builtin={{ every: 6 * 3600_000, keep: 8 }} onCancel={noop} onSave={noop} /> },
    { id: 'dlg-backup', title: '备份元数据库', desc: '先填好上次备份所在的目录和一个带时间的文件名。', bare: true, el: <BackupDialog host="nas" suggested="/mnt/backup/fs.db.backup-20261005-093000" onCancel={noop} onBackup={noop} /> },
    { id: 'dlg-backup-first', title: '备份元数据库（第一次，目标已存在）', desc: '没有备份过时先填元数据库旁边，并提醒换到别的盘；目标文件已经存在时不覆盖，原因留在对话框里。', bare: true, el: <BackupDialog host="nas" suggested="/home/user/.local/share/filestore/fs.db.backup-20261005-093000" besideDb error="备份失败：/home/user/.local/share/filestore/fs.db.backup-20261005-093000 已存在，不覆盖；换一个文件名" onCancel={noop} onBackup={noop} /> },
    { id: 'dlg-backup-encrypted', title: '备份元数据库（用了加密）', desc: '默认加密，可以选不加密。', bare: true, el: <BackupDialog host="nas" encrypted suggested="/mnt/backup/fs.db.backup-20261005-093000" onCancel={noop} onBackup={noop} /> },
    { id: 'dlg-stop-failed', title: '停止服务：没有收到回应', desc: '原因留在对话框里，可以再试。', bare: true, el: <StopDialog host="nas" mountCount={2} service={{ state: 'not-registered' }} error={new NoAnswer().message} onCancel={noop} onStop={noop} /> },
    { id: 'dlg-stop', title: '停止服务：没有登记自动启动', desc: '说明停止之后什么不能用、不会自己再启动、要到哪台机器上启动。', bare: true, el: <StopDialog host="nas" mountCount={2} service={{ state: 'not-registered' }} onCancel={noop} onStop={noop} /> },
    { id: 'dlg-stop-registered', title: '停止服务：登记了登录后自动启动', desc: '说清不会马上再启动、什么时候会。', bare: true, el: <StopDialog host="nas" mountCount={2} service={serviceAtLogin} onCancel={noop} onStop={noop} /> },
    { id: 'dlg-stop-container', title: '停止服务：在容器里', desc: '会不会再启动由运行它的办法决定。', bare: true, el: <StopDialog host="nas" mountCount={0} service={serviceUnsupported} onCancel={noop} onStop={noop} /> },
  ],
} satisfies StoryGroup
