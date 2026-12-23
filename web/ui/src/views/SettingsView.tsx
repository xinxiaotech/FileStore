import { date, dateTime, size, span } from '../format'
import { snapshotLevel, type SettingsData, type SettingsDefaults, type SnapshotInfo } from '../model/settings'
import { durationMs, reserveText } from '../model/units'
import { useState } from 'react'
import { Card, Check, Chip, Dialog, DurationField, Field, Kv, Note, OfflineThresholdField, PageHead, Pending, ReserveField } from './parts'

export interface SettingsViewProps {
  data: SettingsData
  now: number
  /** 给文件系统起名或改名。 */
  onRename: () => void
  onBackup: () => void
  onVerify: () => void
  onRestore: () => void
  onSetAuth: () => void
  onStop: () => void
  onWebdavHelp: () => void
  /** 现在做一份元数据库快照。 */
  onSnapshotNow: () => void
  /** 改快照的间隔和保留份数。 */
  onSnapshotSettings: () => void
  /** 正在编辑的文件系统级设置，开始时等于 data.defaults；data.defaults 没有时不用给。 */
  defaults?: SettingsDefaults
  onDefaults: (d: SettingsDefaults) => void
  /** 保存文件系统级设置；没有改动时按钮不可点。 */
  onSave: () => void
}

/** 确认有效期最长几天，和服务端的一样。 */
const CONFIRM_MAX_DAYS = 30

export function SettingsView({ data: d, now, onRename, onBackup, onVerify, onRestore, onSetAuth, onStop, onWebdavHelp, onSnapshotNow, onSnapshotSettings, defaults: f, onDefaults, onSave }: SettingsViewProps) {
  const changed = JSON.stringify(f) !== JSON.stringify(d.defaults)
  const window = f ? durationMs(f.confirmWindow) : 0
  const windowOk = window != null && window >= 0 && window <= CONFIRM_MAX_DAYS * 24 * 3600_000
  const m = d.metadata
  // 有近期的快照时，没有另外备份不算问题。
  const covered = d.snapshot != null && !('error' in d.snapshot) && snapshotLevel(d.snapshot, now) === 'ok'
  const todo = <Pending state="未实现" />
  return (
    <div className="fs">
      <PageHead title="设置" lead="文件系统本身的信息、备份、访问方式和文件系统级设置。" />
      <div className="grid2">
        <div className="stack">
          <Card title="文件系统">
            <Kv
              label={110}
              rows={[
                ['名称', <span key="n" className="row" style={{ gap: 8 }}>{d.fs.name || <span className="muted">（没有起名字）</span>}<button type="button" className="btn small" onClick={onRename}>{d.fs.name ? '改名' : '起名'}</button></span>],
                ['所有者', d.fs.owner == null ? '—' : <span key="o">{d.fs.owner}{d.fs.uid != null ? `（uid ${d.fs.uid}）` : ''} <span className="muted">新建的文件都归它</span></span>],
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
                  ['数据库自检', m.integrity ?? todo],
                  ['另外备份', !m.backup ? todo : m.backup.last == null ? <Chip kind={covered ? 'mute' : 'bad'} key="b">{covered ? '没有（有近期的快照）' : '从未备份'}</Chip> : <span key="b"><Chip kind={covered ? 'mute' : now - m.backup.last > 3 * 24 * 3600_000 ? 'warn' : 'ok'}>{`${span(now - m.backup.last)}前`}</Chip> {m.backup.target && <span className="muted">→ {m.backup.target}</span>}</span>],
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
        </div>
        <div className="stack">
          <Card title="访问与登录" right={<Pending state="待决定">登录方案</Pending>}>
            <div className="stack" style={{ gap: 12 }}>
              <Kv label={110} rows={[['网页监听', d.access.listen || '—'], ['登录', d.access.auth ? '已设置' : '未设置'], ['WebDAV', d.access.webdav ? `已开启 · ${d.access.webdav}` : '未开启']]} />
              <Note kind="info">
                {d.access.auth
                  ? '已设置登录：所有请求（界面、接口、WebDAV）都要通过 HTTP Basic 认证。它在明文 HTTP 上不安全，请放在加密的代理之后。'
                  : '没有设置登录时，只接受本机地址的请求，挂载、卸载、浏览服务器目录也只允许本机。监听在其他地址前请先设置登录，并放在加密代理之后。'}
              </Note>
              <div className="row">
                <button type="button" className="btn" onClick={onSetAuth}>{d.access.auth ? '修改登录' : '设置登录'}</button>
                <button type="button" className="btn" onClick={onWebdavHelp}>WebDAV 使用说明</button>
              </div>
              <span className="muted">现在只有一组共用的 HTTP Basic 账号；多用户、会话、令牌，以及 WebDAV 单独的应用密码、只读密码都还没定。</span>
            </div>
          </Card>
          {f && d.defaults ? (
          <Card title="文件系统级设置">
            <div className="stack" style={{ gap: 14 }}>
              <Check
                label="保留空间用内置默认"
                hint={`存储位置自己没设置时用文件系统级设置；这里也不设置，就用内置默认${d.builtinReserve ? `（${reserveText(d.builtinReserve)}，初值，待实测）` : ''}：一个小的固定值，不是零。`}
                checked={f.reserve == null}
                onChange={(v) => onDefaults({ ...f, reserve: v ? null : { size: { value: 20, unit: 'GiB' }, percent: null } })}
              />
              {f.reserve != null && (
                <ReserveField label="保留空间（文件系统级）" value={f.reserve} onChange={(v) => onDefaults({ ...f, reserve: v })} hint="存储位置自己没设置时用它。绝对值和比例都写时取较大者；只用一种就把另一种留空。填 0 表示不保留。" />
              )}
              <DurationField
                label="删副本前，最近多久内核对过的不再重读"
                value={f.confirmWindow}
                onChange={(v) => onDefaults({ ...f, confirmWindow: v })}
                hint={`删一份副本之前，会先确认别的副本还在、内容没坏：最近核对过的直接算，别的整份读一遍。调长些读得少，但刚坏的可能发现不了；填 0 表示每次都重读，网盘上要花流量和时间。默认 1 天，最长 ${CONFIRM_MAX_DAYS} 天。`}
              />
              {!windowOk && <Note kind="bad">{`要填 0 到 ${CONFIRM_MAX_DAYS} 天。`}</Note>}
              <Check
                label="压缩以后写入的数据"
                checked={f.compression}
                onChange={(v) => onDefaults({ ...f, compression: v })}
                hint="写入时先试着压，省得下八分之一以上才压着存；照片、视频这样压不动的原样存。压着存的数据，写和读都多用一些处理器。已有的数据不动，开或关都照样读得出来；想把以前写的也压上，在任务页点“整理”（一天之内改过的先不压）。默认开。"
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
              <div className="row"><button type="button" className="btn primary" disabled={!changed || !windowOk} onClick={onSave}>保存</button></div>
            </div>
          </Card>
          ) : d.defaultsError ? (
          <Card title="文件系统级设置">
            <Note kind="bad">读不到文件系统级设置：{d.defaultsError}。刷新页面再试；读到之前不能在这里修改。</Note>
          </Card>
          ) : (
          <Card title="文件系统级设置" right={todo}>
            <span className="muted">存储位置自己没设置时用的值：保留空间、判定离线的阈值、离线时是否通知；还有删副本前的核对和压缩。</span>
          </Card>
          )}
          <Card title="危险操作">
            <div className="row" style={{ justifyContent: 'space-between' }}>
              <div><b>停止常驻进程</b><div className="muted">先卸载全部挂载，再退出。</div></div>
              <button type="button" className="btn danger" onClick={onStop}>停止</button>
            </div>
          </Card>
        </div>
      </div>
    </div>
  )
}

/**
 * WebDAV 使用说明：地址、怎么开启、登录用哪一组。
 * address：WebDAV 的地址（没开时是开了之后的地址）；enabled：现在开着没有；auth：是否设置了登录。
 */
export function WebdavHelpDialog(p: { address: string; enabled: boolean; auth: boolean; onClose: () => void }) {
  return (
    <Dialog title="WebDAV 使用说明" tag={<Chip kind={p.enabled ? 'ok' : 'mute'}>{p.enabled ? '已开启' : '未开启'}</Chip>} foot={<button type="button" className="btn primary" onClick={p.onClose}>知道了</button>}>
      <div>不想安装挂载用的驱动时，可以把文件系统当作网络驱动器来用：系统自带的“连接到服务器”（macOS 访达）、“映射网络驱动器”（Windows 资源管理器）、文件管理器和 rclone 都能连。</div>
      <Kv
        label={70}
        rows={[
          ['地址', <span className="mono" style={{ overflowWrap: 'anywhere' }} key="a">{p.address}</span>],
          ['登录', p.auth ? '和网页用同一组用户名、密码（HTTP Basic）。' : '没有设置登录，不用填用户名和密码；这时只接受本机地址的请求。'],
        ]}
      />
      {p.enabled ? (
        <span className="muted">WebDAV 开不开由启动服务时的参数决定，不保存在元数据库里。</span>
      ) : (
        <Note kind="info">现在没有开启，上面的地址连不上。启动服务时加 <span className="mono">--webdav</span> 才有（例如 <span className="mono">filestore serve --webdav</span>）；开不开由启动参数决定，不保存在元数据库里。</Note>
      )}
      <span className="muted">WebDAV 不区分用户：新建的文件都归文件系统的所有者。</span>
    </Dialog>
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

/** 停止常驻进程前的确认。mountCount：现在有几个挂载。 */
export function StopDialog(p: { host: string; mountCount: number; busy?: boolean; onCancel: () => void; onStop: () => void }) {
  return (
    <Dialog
      title="停止常驻进程？"
      foot={<><button type="button" className="btn" onClick={p.onCancel}>取消</button><button type="button" className="btn danger" disabled={p.busy} onClick={p.onStop}>{p.busy ? '正在停止…' : '停止'}</button></>}
    >
      <div>它会先把还没写完的数据写完{p.mountCount > 0 ? `、卸载 ${p.mountCount} 个挂载` : ''}，再退出。文件和存储位置里的数据不受影响。</div>
      <Note kind="warn">停止之后这个网页、WebDAV 和挂载都不能用了，后台的补齐和回收也停下。要再用，得到 <b>{p.host}</b> 上重新启动服务（<span className="mono">filestore serve</span> 或 <span className="mono">filestore mount</span>）；网页上没法启动它。</Note>
    </Dialog>
  )
}

/** 元数据库的卡片里提快照的一句：按现在的设置说。 */
function snapshotNote(s: SettingsData['snapshot']): string {
  if (!s || 'error' in s) return '请定期备份，并把备份放到别处。'
  if (s.every == null) return '快照设成了不定期做，只在手动时放到各存储位置（见下面的“元数据库快照”）；请记得做，或者备份到别处。'
  return `常驻进程每 ${span(s.every)}把快照放到各存储位置（见下面的“元数据库快照”），另外也可以备份到别处。`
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
        <span className="muted">{p.every == null ? '不定期做：点“现在做一份快照”或用命令行时，' : `常驻进程每 ${span(p.every)}`}取一份元数据库的一致快照，放到每个能接收新数据的存储位置（只读、排空中、离线、触到保留空间的不放），读回核对，每个存储位置留最新的几份。</span>
        <Kv
          label={110}
          rows={[
            ['间隔', <span key="e">{p.every == null ? '不定期做（只在手动时做）' : `每 ${span(p.every)}`}{builtin(p.everyBuiltin)}</span>],
            ['保留', <span key="k">每个存储位置留最新的 {p.keep} 份{builtin(p.keepBuiltin)}</span>],
            ['最近一次', lastText],
            ['最近一次成功', p.lastOk == null ? <Chip kind={none ? 'mute' : 'bad'} key="o">没有</Chip> : `${dateTime(p.lastOk)}（${ago(p.lastOk)}）`],
            ['下一次', p.running ? '正在做' : p.every == null ? '不定期做' : none || p.next == null ? '还没有存储位置，添加之后才做' : p.next <= now ? '已经到期，等常驻进程开始' : `${dateTime(p.next)}（${span(p.next - now)}后）`],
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
          元数据库丢失时，在任一台机器上用命令行从存储位置的目录恢复：<span className="mono">filestore --db 新的元数据库路径 metadata recover --from 存储位置的目录</span>（可以给几个 --from）。它找出这个文件系统最新的、核对通过的快照写成新的元数据库。会丢失的：快照之后写入的数据、之后删除的文件的内容，以及之后被整理过的部分（反复小块改写的文件，内容没变也算）。文件系统 id：<span className="mono">{p.fsId}</span>
        </Note>
      </div>
    </Card>
  )
}

/** 改快照的间隔（按小时填，或不定期做）和每个存储位置留几份；“用内置默认”去掉文件系统级的设置。 */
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
