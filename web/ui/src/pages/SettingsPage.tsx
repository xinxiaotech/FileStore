import { useState } from 'react'
import { errorText, failText } from '../api'
import { setRootOwner } from '../api/account'
import { getEncryption } from '../api/encryption'
import { getFsReserve, setFsReserve, toReserve } from '../api/locations'
import { backupMetadata, getCompression, getService, getSnapshots, registerService, setCompression, setFsName, setSnapshotSettings, stopDaemon, checkMetadata } from '../api/settings'
import { startTask, startedHere } from '../api/tasks'
import { getCheckValidFor, setCheckValidFor } from '../api/waiting'
import { dbCheckText } from '../api/status'
import { takeIntent, useApp } from '../app'
import { notImplemented } from '../components/notImplemented'
import { Overlay } from '../components/Overlay'
import { RootOwner } from '../components/RootOwner'
import { useSubmit } from '../components/useSubmit'
import { size } from '../format'
import { useLoad } from '../hooks'
import type { SettingsData, SettingsDefaults } from '../model/settings'
import { durationMs, durationText, reserveText, toDuration } from '../model/units'
import { navigate } from '../route'
import { BackupDialog, FsNameDialog, SettingsView, SnapshotSettingsDialog, StopDialog } from '../views/SettingsView'

/** 路径所在的目录（带结尾的分隔符）和文件名；Windows 的反斜杠也认。 */
function splitPath(path: string): [string, string] {
  const i = Math.max(path.lastIndexOf('/'), path.lastIndexOf('\\'))
  return [path.slice(0, i + 1), path.slice(i + 1)]
}

/** 时间写成文件名里用的“20261220-153000”（本地时间）。 */
function stamp(ms: number): string {
  const d = new Date(ms)
  const p = (n: number) => String(n).padStart(2, '0')
  return `${d.getFullYear()}${p(d.getMonth() + 1)}${p(d.getDate())}-${p(d.getHours())}${p(d.getMinutes())}${p(d.getSeconds())}`
}

type Open = 'name' | 'owner' | 'backup' | 'stop' | 'snapshot'

export function SettingsPage() {
  const { status: s, now, notify, reload } = useApp()
  // 从概览点“立即备份”过来的：直接打开备份的对话框。
  const [open, setOpen] = useState<Open | undefined>(() => (takeIntent('backup') ? 'backup' : undefined))
  const [busy, setBusy] = useState(false)
  const encryption = useLoad(getEncryption, []).data
  const sent = useSubmit()
  const davAddress = `${location.origin}/dav/`
  const show = (o?: Open) => {
    sent.reset()
    setOpen(o)
  }

  /** 对话框里发一个请求：成了就关掉并报告；不成把原因留在对话框里。换了对话框之后才到的结果，只在页面顶部报告。 */
  const run = (request: () => Promise<unknown>, done: string, failed: string) => {
    if (sent.sending.current) return
    sent.submit(request(), failed, (_, shown) => {
      if (shown) show(undefined)
      notify('ok', done)
      reload()
    })
  }

  // 整个文件系统的设置里保留空间、核对有效期和压缩接上了后端；判定离线的阈值、离线时通知，以及多机访问的节点都还没有，不给，视图标“未实现”。
  const fsReserve = useLoad(getFsReserve, [])
  const checkValidFor = useLoad(getCheckValidFor, [])
  const compression = useLoad(getCompression, [])
  const saved: SettingsDefaults | undefined = fsReserve.data && checkValidFor.data && compression.data && {
    reserve: fsReserve.data.setting && toReserve(fsReserve.data.setting),
    checkValidFor: toDuration(checkValidFor.data.ms),
    compression: compression.data.on,
  }
  // 正在改的整个文件系统的设置；没改过时跟着保存着的值。
  const [editing, setEditing] = useState<SettingsDefaults>()
  const [saveError, setSaveError] = useState<string>()
  const defaults = editing ?? saved
  const saveDefaults = async () => {
    if (busy || !defaults || !saved) return
    setBusy(true)
    setSaveError(undefined)
    const { reserve: r, checkValidFor: w } = defaults
    const done: string[] = []
    try {
      if (JSON.stringify(r) !== JSON.stringify(saved.reserve)) {
        await setFsReserve(r)
        done.push(r == null ? '整个文件系统的保留空间改回内置默认。' : `整个文件系统的保留空间设为${reserveText(r) === '不保留' ? '不保留' : ` ${reserveText(r)}`}。`)
      }
      const ms = durationMs(w)
      if (ms != null && ms !== durationMs(saved.checkValidFor)) {
        await setCheckValidFor(ms)
        done.push(ms === 0 ? '核对有效期设为 0：删副本前每次都把别的副本重读一遍。' : `核对有效期设为 ${durationText(w)}。`)
      }
      if (defaults.compression !== saved.compression) {
        await setCompression(defaults.compression)
        done.push(defaults.compression ? '以后写入的数据先试着压缩。' : '以后写入的数据不压缩，已经压缩的照样读得出来。')
      }
      if (done.length > 0) notify('ok', done.join(''))
      await Promise.all([fsReserve.reload(), checkValidFor.reload(), compression.reload()])
      // 保存期间又改过的留着。
      setEditing((cur) => (cur === defaults ? undefined : cur))
      reload()
    } catch (e) {
      setSaveError(`${done.length > 0 ? `前面的已经保存：${done.join('')}其余` : ''}${failText('没有保存', e)}`)
      // 有的已经保存了，或者不知道保存了没有：读出现在的。
      void Promise.all([fsReserve.reload(), checkValidFor.reload(), compression.reload()])
    } finally {
      setBusy(false)
    }
  }
  // 元数据库快照：在这一页时隔几秒刷新一次，看得到正在做和做完的结果。
  const snapshots = useLoad(getSnapshots, [], 5000)
  const snapshotNow = () => {
    if (busy) return
    setBusy(true)
    startTask('snapshot')
      .then(
        (r) => {
          startedHere.add(r.id)
          notify('ok', r.queued ? '元数据库快照排在正在做的那一次后面。' : '开始做元数据库快照，结果在这里和任务页查看。')
          void snapshots.reload()
        },
        (e: unknown) => notify('bad', failText('没能开始元数据库快照', e)),
      )
      .finally(() => setBusy(false))
  }
  const service = useLoad(getService, [])
  const [registering, setRegistering] = useState(false)
  const [registerError, setRegisterError] = useState<string>()
  const register = () => {
    if (registering) return
    setRegistering(true)
    setRegisterError(undefined)
    registerService()
      .then(
        () => notify('ok', '已登记，从下次登录起自动启动。'),
        (e: unknown) => setRegisterError(failText('没有登记', e)),
      )
      .then(() => service.reload())
      .finally(() => setRegistering(false))
  }
  const data: SettingsData = {
    fs: {
      name: s.name,
      rootOwner: s.rootOwner,
      tileSize: s.tileSize == null ? '—' : size(s.tileSize),
      version: s.schemaVersion,
      createdAt: s.createdAt,
    },
    metadata: {
      path: s.dbPath,
      size: s.dbBytes,
      integrity: dbCheckText(s.dbCheck, now),
      backup: s.backup,
    },
    snapshot: snapshots.data ? snapshots.data.info : snapshots.error ? { error: snapshots.error } : undefined,
    access: { listen: s.listen, auth: s.auth, webdav: s.webdav ? davAddress : null },
    service: service.data ?? (service.error ? { state: 'unknown', reason: service.error } : undefined),
    defaults: saved,
    defaultsError: fsReserve.error ?? checkValidFor.error ?? compression.error,
    builtinReserve: fsReserve.data && toReserve(fsReserve.data.builtin),
  }

  // 先填的备份路径：上次备份所在的目录；没有备份过就先填元数据库旁边，并提醒换到别的盘。
  const [dbDir, dbFile] = splitPath(s.dbPath)
  const lastDir = s.backup.target ? splitPath(s.backup.target)[0] : undefined
  const suggested = `${lastDir ?? dbDir}${dbFile}.backup-${stamp(now)}`

  const verify = () => {
    if (busy) return
    setBusy(true)
    checkMetadata()
      .then(
        (r) => notify(r.ok ? 'ok' : 'bad', r.ok ? '元数据库完好。' : `元数据库有问题：${r.message}。请尽快恢复：停止服务，把它连同旁边的 -wal、-shm 文件挪开留着，再用命令行 filestore metadata snapshot restore 从存储位置里的快照恢复，或者用 filestore metadata restore 从备份恢复。`),
        (e: unknown) => notify('bad', `检查元数据库失败：${errorText(e)}`),
      )
      .finally(() => {
        setBusy(false)
        reload()
      })
  }

  const onMachine = '在运行服务的机器上用命令行 '
  return (
    <>
      <SettingsView
        data={data}
        now={now}
        onRename={() => show('name')}
        onRootOwner={() => show('owner')}
        onBackup={() => show('backup')}
        onVerify={verify}
        onRestore={() => notImplemented('在网页上从备份恢复', { reason: '恢复是把备份校验后写成一个新的元数据库文件，服务要改用它启动。', alternative: `${onMachine}filestore --db <新的元数据库路径> metadata restore <备份文件>（新路径上不能已有文件），再用它启动服务。` })}
        onSetAuth={() => notImplemented(s.auth ? '在网页上修改登录' : '在网页上设置登录', { reason: '登录由启动服务时的环境变量决定，不保存在元数据库里。', alternative: '设置环境变量 FILESTORE_AUTH=用户名:密码 后重新启动服务。' })}
        onStop={() => (s.canStop ? show('stop') : notImplemented('在网页上停止这个进程', { alternative: '在运行服务的终端里按 Ctrl-C（或给进程发 SIGINT）：它会先卸载全部挂载，再退出。' }))}
        onRegister={register}
        registering={registering}
        registerError={registerError}
        onOpenAccess={() => navigate('mounts')}
        onSnapshotNow={snapshotNow}
        onSnapshotSettings={() => show('snapshot')}
        defaults={defaults}
        onDefaults={(d) => {
          setSaveError(undefined)
          setEditing(d)
        }}
        saveError={saveError}
        onSave={() => void saveDefaults()}
      />
      {open && (
        <Overlay onClose={() => show(undefined)}>
          {open === 'name' && (
            <FsNameDialog name={s.name} busy={sent.busy} error={sent.error} onCancel={() => show(undefined)} onSave={(name) => run(() => setFsName(name), name ? `文件系统的名称改成了“${name}”。` : '已去掉文件系统的名称。', '改名失败')} />
          )}
          {open === 'owner' && s.rootOwner && (
            <RootOwner now={s.rootOwner} windows={s.platform === 'windows'} busy={sent.busy} error={sent.error} onCancel={() => show(undefined)} onSave={(owner) => run(() => setRootOwner(owner), '根目录的 uid:gid 已经改好。', '没有改')} />
          )}
          {open === 'backup' && (
            <BackupDialog host={s.host} suggested={suggested} besideDb={!lastDir} busy={sent.busy} error={sent.error} onCancel={() => show(undefined)} encrypted={encryption?.snapshotsEncrypted} onBackup={(path, plain) => run(() => backupMetadata(path, plain), `元数据库已备份到 ${path}。`, '备份失败')} />
          )}
          {open === 'snapshot' && snapshots.data && (
            <SnapshotSettingsDialog
              snapshot={snapshots.data.info}
              builtin={snapshots.data.builtin}
              busy={sent.busy}
              error={sent.error}
              onCancel={() => show(undefined)}
              onSave={(v) => run(() => setSnapshotSettings(v).then(() => snapshots.reload()), '元数据库快照的设置已保存。', '保存失败')}
            />
          )}
          {open === 'stop' && (
            <StopDialog host={s.host} mountCount={s.mountCount} service={data.service} busy={sent.busy} error={sent.error} onCancel={() => show(undefined)} onStop={() => run(stopDaemon, '服务正在停止。', '停止失败')} />
          )}
        </Overlay>
      )}
    </>
  )
}
