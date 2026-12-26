import { date, dateTime, size, span } from '../format'
import { type Account, type AccountCheck, accountIds, accountText } from '../model/account'
import { afterStop, snapshotLevel, type ServiceInfo, type SettingsData, type SettingsDefaults, type SnapshotInfo } from '../model/settings'
import { durationMs, reserveText } from '../model/units'
import { useState } from 'react'
import { Card, Check, Chip, Dialog, DurationField, Field, Kv, Note, OfflineThresholdField, PageHead, Pending, ReserveField } from './parts'
import { RootOwnerField } from './RootOwnerField'

export interface SettingsViewProps {
  data: SettingsData
  now: number
  /** 给文件系统起名或改名。 */
  onRename: () => void
  /** 改根目录的 uid:gid。 */
  onRootOwner: () => void
  onBackup: () => void
  onVerify: () => void
  onRestore: () => void
  onSetAuth: () => void
  onStop: () => void
  /** 把服务登记成登录后自动启动；registering：正在登记，registerError：没有登记成的原因。 */
  onRegister: () => void
  registering?: boolean
  registerError?: string
  /** 到访问方式页：WebDAV 的开关、谁能连、怎么连。 */
  onOpenAccess: () => void
  /** 现在做一份元数据库快照。 */
  onSnapshotNow: () => void
  /** 改快照的间隔和保留份数。 */
  onSnapshotSettings: () => void
  /** 正在编辑的整个文件系统的设置，开始时等于 data.defaults；data.defaults 没有时不用给。 */
  defaults?: SettingsDefaults
  onDefaults: (d: SettingsDefaults) => void
  /** 上次没有保存成的原因，写在“保存”上面；改过的都还在。 */
  saveError?: string
  /** 保存整个文件系统的设置；没有改动时按钮不可点。 */
  onSave: () => void
}

/** 核对有效期最长几天，和服务端的一样。 */
const CONFIRM_MAX_DAYS = 30

export function SettingsView({ data: d, now, onRename, onRootOwner, onBackup, onVerify, onRestore, onSetAuth, onStop, onRegister, registering, registerError, onOpenAccess, onSnapshotNow, onSnapshotSettings, defaults: f, onDefaults, saveError, onSave }: SettingsViewProps) {
  const changed = JSON.stringify(f) !== JSON.stringify(d.defaults)
  const window = f ? durationMs(f.checkValidFor) : 0
  const windowOk = window != null && window >= 0 && window <= CONFIRM_MAX_DAYS * 24 * 3600_000
  const m = d.metadata
  // 有近期的快照时，没有另外备份不算问题。
  const covered = d.snapshot != null && !('error' in d.snapshot) && snapshotLevel(d.snapshot, now) === 'ok'
  const todo = <Pending state="未实现" />
  return (
    <div className="fs">
      <PageHead title="设置" lead="文件系统本身的信息、备份、访问方式和整个文件系统的设置。" />
      <div className="grid2 columns">
        <div className="stack">
          <Card title="文件系统">
            <Kv
              label={110}
              rows={[
                ['名称', <span key="n" className="row" style={{ gap: 8 }}>{d.fs.name || <span className="muted">（没有起名字）</span>}<button type="button" className="btn small" onClick={onRename}>{d.fs.name ? '改名' : '起名'}</button></span>],
                ['根目录', d.fs.rootOwner == null ? '—' : <span key="o" className="row" style={{ gap: 8 }}><span>uid:gid {accountText(d.fs.rootOwner)}</span><button type="button" className="btn small" onClick={onRootOwner}>修改</button></span>],
                ['tile 大小', <span key="t">{d.fs.tileSize} <Chip kind="mute">创建后不能改</Chip></span>],
                ['格式版本', d.fs.version],
                ['创建于', d.fs.createdAt == null ? '—' : date(d.fs.createdAt)],
              ]}
            />
          </Card>
          <Card title="元数据库">
            <div className="stack" style={{ gap: 12 }}>
              <Kv
                label={110}
                rows={[
                  ['路径', <span className="mono" key="p">{m.path}</span>],
                  ['大小', size(m.size)],
                  ['检查元数据库', m.integrity ?? todo],
                  ['备份', !m.backup ? todo : m.backup.last == null ? <Chip kind={covered ? 'mute' : 'bad'} key="b">{covered ? '没有（有近期的快照）' : '从未备份'}</Chip> : <span key="b"><Chip kind={covered ? 'mute' : now - m.backup.last > 3 * 24 * 3600_000 ? 'warn' : 'ok'}>{`${span(now - m.backup.last)}前`}</Chip> {m.backup.target && <span className="muted">→ {m.backup.target}</span>}</span>],
                ]}
              />
              <Note kind="warn">元数据库丢了，文件内容就找不回来。它不在存储位置里。{snapshotNote(d.snapshot)}</Note>
              <div className="row">
                <button type="button" className="btn primary" onClick={onBackup}>立即备份</button>
                <button type="button" className="btn" onClick={onVerify}>检查元数据库</button>
                <button type="button" className="btn" onClick={onRestore}>从备份恢复</button>
              </div>
            </div>
          </Card>
          <SnapshotCard snapshot={d.snapshot} now={now} onNow={onSnapshotNow} onSettings={onSnapshotSettings} />
        </div>
        <div className="stack">
          {f && d.defaults ? (
          <Card title="整个文件系统的设置">
            <div className="stack" style={{ gap: 14 }}>
              <Check
                label="保留空间用内置默认"
                hint={`存储位置自己没设置时用整个文件系统的设置；这里也不设置，就用内置默认${d.builtinReserve ? `（${reserveText(d.builtinReserve)}，初值，待实测）` : ''}：一个小的固定值，不是零。`}
                checked={f.reserve == null}
                onChange={(v) => onDefaults({ ...f, reserve: v ? null : { size: { value: 20, unit: 'GiB' }, percent: null } })}
              />
              {f.reserve != null && (
                <ReserveField label="保留空间（整个文件系统）" value={f.reserve} onChange={(v) => onDefaults({ ...f, reserve: v })} hint="存储位置自己没设置时用它。绝对值和比例都写时取较大者；只用一种就把另一种留空。填 0 表示不保留。" />
              )}
              <DurationField
                label="核对有效期"
                value={f.checkValidFor}
                onChange={(v) => onDefaults({ ...f, checkValidFor: v })}
                hint={`核对过的副本，多久之内不用再读一遍。删一份副本之前要确认别的副本完好：这么久之内核对过的直接算，别的整份读一遍。调长些读得少，但刚坏的可能发现不了；填 0 表示每次都读，网盘上要花流量和时间。默认 1 天，最长 ${CONFIRM_MAX_DAYS} 天。`}
              />
              {!windowOk && <Note kind="bad">{`要填 0 到 ${CONFIRM_MAX_DAYS} 天。`}</Note>}
              <Check
                label="压缩以后写入的数据"
                checked={f.compression}
                onChange={(v) => onDefaults({ ...f, compression: v })}
                hint="省空间，写和读多用一些处理器。省得下八分之一以上才压着存，照片、视频这样压不动的原样存。只管以后写入的：已有的数据不动，开或关都照样读得出来；想把以前写的也压上，在任务页点“整理”（一天之内改过的先不压）。默认开。"
              />
              {f.offlineThreshold ? (
                <OfflineThresholdField value={f.offlineThreshold} onChange={(v) => onDefaults({ ...f, offlineThreshold: v })} hint={<>两个条件都满足才判定离线。短暂错误由驱动自己重试，不算离线。<Pending state="待决定">阈值，以及是否让用户设置</Pending></>} />
              ) : (
                <div className="row" style={{ justifyContent: 'space-between' }}><span>判定离线的阈值</span>{todo}</div>
              )}
              {f.notifyOffline != null ? (
                <Check label="离线时通知我" checked={f.notifyOffline} onChange={(v) => onDefaults({ ...f, notifyOffline: v })} hint={<Pending state="待设计">怎么通知、多久提醒一次</Pending>} />
              ) : (
                <div className="row" style={{ justifyContent: 'space-between' }}><span>离线时通知我</span>{todo}</div>
              )}
              {saveError && <Note kind="bad">{saveError}</Note>}
              <div className="row"><button type="button" className="btn primary" disabled={!changed || !windowOk} onClick={onSave}>保存</button>{!changed && <small className="muted">还没有改</small>}</div>
            </div>
          </Card>
          ) : d.defaultsError ? (
          <Card title="整个文件系统的设置">
            <Note kind="bad">读不到整个文件系统的设置：{d.defaultsError}。刷新页面再试；读到之前不能在这里修改。</Note>
          </Card>
          ) : (
          <Card title="整个文件系统的设置" right={todo}>
            <span className="muted">存储位置自己没设置时用的值：保留空间、判定离线的阈值、离线时是否通知；还有删副本前的核对和压缩。</span>
          </Card>
          )}
          <Card title="访问与登录" right={<Pending state="待决定">登录方案</Pending>}>
            <div className="stack" style={{ gap: 12 }}>
              <Kv label={110} rows={[['网页监听', d.access.listen || '—'], ['登录', d.access.auth ? '已设置' : '未设置'], ['WebDAV', d.access.webdav ? `已开启 · ${d.access.webdav}` : '未开启']]} />
              <Note kind="info">
                {d.access.auth
                  ? '已设置登录：所有请求（界面、接口、WebDAV）都要通过 HTTP Basic 认证。它在明文 HTTP 上不安全，请放在加密的代理之后。'
                  : '没有设置登录，只接受这台机器上的连接，但这台机器上的每个用户都能用。要让别的机器连，或者电脑是几个人共用的，请设置登录；从别的机器连时，放在加密的代理之后。'}
              </Note>
              <div className="row">
                <button type="button" className="btn" onClick={onSetAuth}>{d.access.auth ? '修改登录' : '设置登录'}</button>
                <button type="button" className="btn" onClick={onOpenAccess}>到访问方式页</button>
              </div>
              <span className="muted">现在只有一组共用的 HTTP Basic 账号；多用户、会话、令牌，以及 WebDAV 单独的应用密码、只读密码都还没定。</span>
            </div>
          </Card>
          <ServiceCard service={d.service} listen={d.access.listen} busy={registering} error={registerError} onRegister={onRegister} />
          <Card title="多机访问" right={<Pending state="待决定">是否做</Pending>}>
            <div className="stack" style={{ gap: 12 }}>
              <span className="muted">让别的机器上的程序（如容器平台的节点）通过薄客户端使用同一个文件系统。存储位置仍只被这台机器接入。</span>
              {d.nodes ? (
                <table style={{ minWidth: 0 }}>
                  <thead><tr><th>节点</th><th>角色</th><th>子树</th><th>状态</th></tr></thead>
                  <tbody>{d.nodes.map((n) => <tr key={n.name}><td>{n.name}</td><td>{n.role}</td><td>{n.subtree}</td><td>{n.status}</td></tr>)}</tbody>
                </table>
              ) : (
                <div className="row"><span className="muted">节点列表</span>{todo}</div>
              )}
              <div><Pending state="待设计">把子树交给指定节点管理（归属权、就近缓存、跨子树改名的限制）</Pending></div>
            </div>
          </Card>
          <Card title="许可">
            <div className="stack" style={{ gap: 8 }}>
              <span>FileStore 按 MIT 许可发布。<a href="/third-party-licenses.txt" target="_blank" rel="noreferrer">第三方组件的许可</a></span>
              <span className="muted">Windows 上的挂载使用 <a href="https://github.com/winfsp/winfsp" target="_blank" rel="noreferrer">WinFsp</a>：WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos</span>
            </div>
          </Card>
          <Card title="危险操作">
            <div className="row" style={{ justifyContent: 'space-between' }}>
              <div><b>停止服务</b><div className="muted">服务就是正在运行的 filestore serve 或 mount。停止时先卸载全部挂载，再退出。{d.service && afterStop(d.service)}</div></div>
              <button type="button" className="btn danger" onClick={onStop}>停止</button>
            </div>
          </Card>
        </div>
      </div>
    </div>
  )
}

/** 给文件系统起名或改名。名称只用来显示（外框、设置页），留空就是去掉名字。 */
export function FsNameDialog(p: { name: string; busy?: boolean; error?: string; onCancel: () => void; onSave: (name: string) => void }) {
  const [name, setName] = useState(p.name)
  const next = name.trim()
  return (
    <Dialog
      title={p.name ? '给文件系统改名' : '给文件系统起名'}
      foot={<><button type="button" className="btn" onClick={p.onCancel}>取消</button><button type="button" className="btn primary" disabled={p.busy || next === p.name} onClick={() => p.onSave(next)}>{p.busy ? '正在保存…' : '保存'}</button></>}
    >
      <Field label="名称" value={name} onChange={setName} placeholder="例如：家里的文件" hint="只用来显示，方便认出是哪一个文件系统；留空就是不起名字。改名不影响文件和存储位置。" />
      {p.error && <Note kind="bad">{p.error}</Note>}
    </Dialog>
  )
}

/** 改根目录的 uid:gid。check：正在填的是谁。 */
export function RootOwnerDialog(p: { now: Account; value: string; check: AccountCheck; windows?: boolean; busy?: boolean; error?: string; onChange: (v: string) => void; onCancel: () => void; onSave: () => void }) {
  const next = p.value.trim()
  const wrong = p.check && 'error' in p.check
  return (
    <Dialog
      title="修改根目录的 uid:gid"
      foot={<><button type="button" className="btn" onClick={p.onCancel}>取消</button><button type="button" className="btn primary" disabled={p.busy || !next || wrong || next === accountIds(p.now)} onClick={p.onSave}>{p.busy ? '正在保存…' : '保存'}</button></>}
    >
      <RootOwnerField value={p.value} check={p.check} onChange={p.onChange} windows={p.windows} />
      <span className="muted">只改根目录自己和以后新建的，已有的文件和目录不变；它们可以用命令行 <span className="mono">filestore file chown</span> 改。</span>
      {p.error && <Note kind="bad">{p.error}</Note>}
    </Dialog>
  )
}

/**
 * 立即备份元数据库：写到运行服务的机器上的一个文件。suggested 是先填好的路径；
 * encrypted：有存储位置启用了加密，这时备份默认也加密，可以选不加密。
 * besideDb：这个路径和元数据库在同一个目录里（没有更好的建议时），提醒换到别的盘。
 */
export function BackupDialog(p: { host: string; suggested: string; besideDb?: boolean; encrypted?: boolean; busy?: boolean; error?: string; onCancel: () => void; onBackup: (path: string, plain: boolean) => void }) {
  const [path, setPath] = useState(p.suggested)
  const [encrypt, setEncrypt] = useState(true)
  const next = path.trim()
  return (
    <Dialog
      title="备份元数据库"
      foot={<><button type="button" className="btn" onClick={p.onCancel}>取消</button><button type="button" className="btn primary" disabled={p.busy || !next} onClick={() => p.onBackup(next, p.encrypted === true && !encrypt)}>{p.busy ? '正在备份…' : '备份'}</button></>}
    >
      <div>把元数据库现在的样子完整地写成一个文件，写完后检查它是否完好。服务照常运行，不用停。</div>
      <Field label={`备份到（${p.host} 上的文件路径）`} value={path} onChange={setPath} mono hint="要写绝对路径；这个文件已经存在时不会覆盖，请换一个名字。" />
      {p.besideDb && <Note kind="warn">先填的路径和元数据库在同一个目录里。备份最好放到另一块盘上：这块盘坏了，两份会一起丢。</Note>}
      {p.encrypted && <Check label="加密这份备份" checked={encrypt} onChange={setEncrypt} hint={encrypt ? '恢复时要用主密钥。' : '拿到它的人看得到全部文件名和目录。'} />}
      <span className="muted">备份里只有文件名、目录和文件在哪些存储位置的记录，不含文件内容。</span>
      {p.error && <Note kind="bad">{p.error}</Note>}
    </Dialog>
  )
}

/** 停止常驻进程前的确认。mountCount：现在有几个挂载；service：自动启动的登记，还没有读到时不给。 */
export function StopDialog(p: { host: string; mountCount: number; service?: ServiceInfo; busy?: boolean; error?: string; onCancel: () => void; onStop: () => void }) {
  return (
    <Dialog
      title="停止服务？"
      error={p.error}
      foot={<><button type="button" className="btn" onClick={p.onCancel}>取消</button><button type="button" className="btn danger" disabled={p.busy} onClick={p.onStop}>{p.busy ? '正在停止…' : '停止'}</button></>}
    >
      <div>它会先把还没写完的数据写完{p.mountCount > 0 ? `、卸载 ${p.mountCount} 个挂载` : ''}，再退出。文件和存储位置里的数据不受影响。</div>
      <Note kind="warn">停止之后这个网页、WebDAV 和挂载都不能用了，后台的补齐和回收也停下。{afterStop(p.service)}要马上再用，得到 <b>{p.host}</b> 上启动它{startWith(p.service)}；网页上没法启动它。</Note>
    </Dialog>
  )
}

/** 停止之后用什么命令再启动。 */
function startWith(s: ServiceInfo | undefined) {
  if (s?.state === 'unsupported') return null
  if (s?.state === 'registered' && !s.otherDb && !s.missingProgram) return <>（<span className="mono">filestore service start</span>）</>
  return <>（<span className="mono">filestore serve</span> 或 <span className="mono">filestore mount</span>）</>
}

/** 自动启动：服务有没有登记给操作系统。listen：正在运行的监听的地址。 */
function ServiceCard({ service: s, listen, busy, error, onRegister }: { service?: ServiceInfo; listen: string; busy?: boolean; error?: string; onRegister: () => void }) {
  const mono = (t: string) => <span className="mono" style={{ overflowWrap: 'anywhere' }}>{t}</span>
  const body = () => {
    if (!s) return <span className="muted">正在读取…</span>
    if (s.state === 'unknown') return <Note kind="bad">看不出有没有登记自动启动：{s.reason}。</Note>
    if (s.state === 'unsupported') return <span className="muted">不能在这里登记。{s.reason}。</span>
    if (s.state === 'not-registered') {
      return (
        <>
          <span>没有登记：重启电脑后服务不会自己启动，网页、WebDAV 和自动挂载要等手工启动它才能用。</span>
          {error && <Note kind="bad">{error}</Note>}
          <div className="row"><button type="button" className="btn primary" disabled={busy} onClick={onRegister}>{busy ? '正在登记…' : '登录后自动启动'}</button></div>
          <span className="muted">只登记，从下次登录起生效，正在运行的服务不受影响。用现在的监听地址和登录设置。你已经用别的办法（例如自己写的系统服务）启动它的，不用登记。</span>
        </>
      )
    }
    if (s.otherDb) return <Note kind="warn">自动启动登记的是另一个文件系统（{mono(s.otherDb)}），不是现在这个；一个用户只能登记一个。要换成这个，先在这台机器上运行 {mono('filestore service uninstall')}。</Note>
    return (
      <>
        <Kv label={110} rows={[['什么时候', s.boot ? '开机时，不用等登录' : '登录后'], ['监听', mono(s.listen)], ['登记在', mono(s.place)], ['日志', mono(s.log)]]} />
        {s.missingProgram && <Note kind="bad">登记的程序不在了（{mono(s.missingProgram)}），启动不了。用现在的程序再运行一次 {mono('filestore service install')}。</Note>}
        {s.listen !== listen && <Note kind="info">自动启动时监听的地址和现在的（{listen}）不一样。</Note>}
        {s.bootCommand && (
          <span className="muted">要开机就启动、不等登录：停止服务，再在这台机器上运行 {mono(s.bootCommand)}。它会让你的全部用户服务都这样，不只是 FileStore。</span>
        )}
        <span className="muted">不再自动启动：在这台机器上运行 {mono('filestore service uninstall')}，由系统启动的服务会同时停止。</span>
      </>
    )
  }
  const on = s?.state === 'registered' && !s.otherDb && !s.missingProgram
  return (
    <Card title="自动启动" right={on ? <Chip kind="ok">{s.boot ? '开机时启动' : '登录后启动'}</Chip> : undefined}>
      <div className="stack" style={{ gap: 12 }}>{body()}</div>
    </Card>
  )
}

/** 元数据库的卡片里提快照的一句：按现在的设置说。 */
function snapshotNote(s: SettingsData['snapshot']): string {
  if (!s || 'error' in s) return '请定期备份，并把备份放到别处。'
  if (s.every == null) return '快照设成了不定期做，只在手动时放到各存储位置（见下面的“元数据库快照”）；请记得做，或者备份到别处。'
  return `服务每 ${span(s.every)}把快照放到各存储位置（见下面的“元数据库快照”），另外也可以备份到别处。`
}

/** 元数据库快照的卡片：设置、最近一次的结果、各存储位置上的快照、怎样恢复。 */
function SnapshotCard({ snapshot: p, now, onNow, onSettings }: { snapshot: SettingsData['snapshot']; now: number; onNow: () => void; onSettings: () => void }) {
  if (!p) {
    return (
      <Card title="元数据库快照" right={<Pending state="未实现" />}>
        <span className="muted">定期把元数据库的快照放到各存储位置，元数据库丢失后从那里恢复。</span>
      </Card>
    )
  }
  if ('error' in p) {
    return (
      <Card title="元数据库快照">
        <Note kind="bad">读不到元数据库快照的情况：{p.error}。刷新页面再试。</Note>
      </Card>
    )
  }
  const last = p.last
  const ago = (t: number) => (t > now + 60_000 ? '比现在晚，取它时时钟不准' : `${span(Math.max(0, now - t))}前`)
  const retry = p.every == null ? '现在是不定期做，不会自己再试：处理好之后再做一份。' : '过一会儿会再试。'
  const builtin = (b: boolean) => (b ? <span className="muted">（内置默认）</span> : null)
  const none = p.locations.length === 0
  // 没有要放的也是好的：那里已经有同样的，或者今天放过了。
  const same = last ? [...(last.unchanged ?? []), ...(last.recent ?? [])] : []
  const lastText = !last ? (
    <Chip kind={none ? 'mute' : 'bad'}>还没有做过</Chip>
  ) : last.written.length > 0 ? (
    <span>
      <Chip kind={last.failed.length > 0 || last.cancelled ? 'warn' : 'ok'}>{ago(last.at)}</Chip> {last.cancelled ? '已取消，' : ''}放到了 {last.written.join('、')}（{size(last.size)}）
    </span>
  ) : same.length > 0 && last.failed.length === 0 && !last.error ? (
    <span><Chip kind={last.cancelled ? 'warn' : 'ok'}>{ago(last.at)}</Chip> 不用再放</span>
  ) : last.cancelled && last.failed.length === 0 ? (
    <span>
      <Chip kind="warn">{ago(last.at)}，已取消</Chip> 还没有放到任何存储位置
    </span>
  ) : (
    <span>
      <Chip kind="bad">{ago(last.at)}，没有放成</Chip>
    </span>
  )
  return (
    <Card title="元数据库快照" right={p.running ? <Chip kind="info">正在做</Chip> : null}>
      <div className="stack" style={{ gap: 12 }}>
        <span className="muted">{p.every == null ? '不定期做：点“现在做一份快照”或用命令行时，' : `服务每 ${span(p.every)}`}取一份元数据库的一致快照，放到每个能接收新数据的存储位置（只读、排空中、离线、触到保留空间的不放），读回核对，每个存储位置留最新的几份。</span>
        <Kv
          label={110}
          rows={[
            ['间隔', <span key="e">{p.every == null ? '不定期做（只在手动时做）' : `每 ${span(p.every)}`}{builtin(p.everyBuiltin)}</span>],
            ['保留', <span key="k">每个存储位置留最新的 {p.keep} 份{builtin(p.keepBuiltin)}</span>],
            ['最近一次', lastText],
            ['最近一次成功', p.lastOk == null ? <Chip kind={none ? 'mute' : 'bad'} key="o">没有</Chip> : `${dateTime(p.lastOk)}（${ago(p.lastOk)}）`],
            ['下一次', p.running ? '正在做' : p.every == null ? '不定期做' : none || p.next == null ? '还没有存储位置，添加之后才做' : p.next <= now ? '已经到期，等服务开始' : `${dateTime(p.next)}（${span(p.next - now)}后）`],
          ]}
        />
        {last && last.error && <Note kind="bad">上一次快照没有取成：{last.error}。{retry}</Note>}
        {last && !last.error && last.written.length === 0 && same.length === 0 && !last.cancelled && <Note kind="bad">上一次快照一份也没有放成。请看下面的原因：要有至少一个启用、在线、空间够的存储位置。{retry}</Note>}
        {last && last.failed.length > 0 && (
          <Note kind={last.written.length > 0 ? 'warn' : 'bad'}>
            没放成：{last.failed.map((f) => `${f.location}（${f.reason}）`).join('；')}
          </Note>
        )}
        {last && (last.unchanged?.length ?? 0) > 0 && <span className="muted">没有变化、不用再放：{last.unchanged!.join('、')}</span>}
        {last && (last.recent?.length ?? 0) > 0 && <span className="muted">在网络上，一天最多放一份，今天放过了：{last.recent!.join('、')}</span>}
        {last && last.skipped.length > 0 && <span className="muted">这次跳过：{last.skipped.map((f) => `${f.location}（${f.reason}）`).join('；')}</span>}
        {last && last.newer.length > 0 && <Note kind="warn">{last.newer.map((n) => `${n.location} 上有 ${n.count} 份`).join('、')}序号更大的快照，没有清理：它们可能取自恢复元数据库之前，里面有现在没有的改动。确认不要了，请自己从存储位置的 metadata/ 里删；留着的话，以后从快照恢复时可能要用 --snapshot 指定用哪一份。</Note>}
        {p.locations.length > 0 && (
          <table style={{ minWidth: 0 }}>
            <thead><tr><th>存储位置</th><th>快照</th><th>最新的一份</th></tr></thead>
            <tbody>
              {p.locations.map((l) => (
                <tr key={l.location}>
                  <td>{l.location}</td>
                  {l.error != null ? (
                    <td colSpan={2} className="muted">读不出：{l.error}</td>
                  ) : (
                    <>
                      <td>{l.count > 0 ? `${l.count} 份` : <span className="muted">没有</span>}</td>
                      <td>{l.newest == null ? '—' : `${dateTime(l.newest)}（${ago(l.newest)}）`}</td>
                    </>
                  )}
                </tr>
              ))}
            </tbody>
          </table>
        )}
        <div className="row">
          <button type="button" className="btn primary" disabled={p.running || none} onClick={onNow}>{p.running ? '正在做快照…' : '现在做一份快照'}</button>
          <button type="button" className="btn" onClick={onSettings}>修改间隔和保留份数</button>
        </div>
        <Note kind="info">
          元数据库丢失时，在任一台机器上用命令行从存储位置的目录恢复：<span className="mono">filestore --db 新的元数据库路径 metadata snapshot restore --from 存储位置的目录</span>（可以给几个 --from）。它找出这个文件系统最新的、核对通过的快照写成新的元数据库。会丢失的：快照之后写入的数据、之后删除的文件的内容，以及之后被整理过的部分（反复小块改写的文件，内容没变也算）。文件系统 id：<span className="mono">{p.fsId}</span>
        </Note>
      </div>
    </Card>
  )
}

/** 改快照的间隔（按小时填，或不定期做）和每个存储位置留几份；“用内置默认”去掉整个文件系统的设置。 */
export function SnapshotSettingsDialog(p: {
  snapshot: SnapshotInfo
  /** 内置默认的间隔（毫秒）和份数，说明里用。 */
  builtin: { every: number; keep: number }
  busy?: boolean
  error?: string
  onCancel: () => void
  onSave: (v: { every: number | null | 'builtin'; keep: number | 'builtin' }) => void
}) {
  const s = p.snapshot
  const [everyBuiltin, setEveryBuiltin] = useState(s.everyBuiltin)
  const [off, setOff] = useState(s.every == null)
  const [hours, setHours] = useState(String(s.every == null ? 6 : s.every / 3600_000))
  const [keepBuiltin, setKeepBuiltin] = useState(s.keepBuiltin)
  const [keep, setKeep] = useState(String(s.keep))
  const h = Number(hours)
  const k = Number(keep)
  const hoursBad = !everyBuiltin && !off && !(Number.isInteger(h) && h >= 1)
  const keepBad = !keepBuiltin && !(Number.isInteger(k) && k >= 1 && k <= 1000)
  return (
    <Dialog
      title="元数据库快照的设置"
      foot={
        <>
          <button type="button" className="btn" onClick={p.onCancel}>取消</button>
          <button
            type="button"
            className="btn primary"
            disabled={p.busy || hoursBad || keepBad}
            onClick={() => p.onSave({ every: everyBuiltin ? 'builtin' : off ? null : h * 3600_000, keep: keepBuiltin ? 'builtin' : k })}
          >
            {p.busy ? '正在保存…' : '保存'}
          </button>
        </>
      }
    >
      <Check label={`间隔用内置默认（每 ${span(p.builtin.every)}）`} checked={everyBuiltin} onChange={setEveryBuiltin} />
      {!everyBuiltin && (
        <>
          <Check label="不定期做（只在手动时做）" hint="元数据库丢失时只能恢复到最近一次手动做的快照。" checked={off} onChange={setOff} />
          {!off && <Field label="每隔几小时做一次" value={hours} onChange={setHours} hint="至少 1 小时。从上一份成功的快照算起。隔得越久，恢复时丢失得越多：快照之后写入的、删除的、被整理过的数据都读不出来。" />}
          {hoursBad && <Note kind="bad">间隔要写成至少 1 的整数（小时）。</Note>}
        </>
      )}
      <Check label={`保留份数用内置默认（${p.builtin.keep} 份）`} checked={keepBuiltin} onChange={setKeepBuiltin} />
      {!keepBuiltin && <Field label="每个存储位置留几份" value={keep} onChange={setKeep} hint="1 到 1000。只在新的一份放好、核对通过之后才清理更早的，最后一份好的不会被删掉。" />}
      {keepBad && <Note kind="bad">保留份数要写成 1 到 1000 的整数。</Note>}
      {p.error && <Note kind="bad">{p.error}</Note>}
    </Dialog>
  )
}
