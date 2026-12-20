import { date, size, span } from '../format'
import type { SettingsData, SettingsDefaults } from '../model/settings'
import { Card, Check, Chip, Dialog, Kv, Note, OfflineThresholdField, PageHead, Pending, ReserveField } from './parts'

export interface SettingsViewProps {
  data: SettingsData
  now: number
  onBackup: () => void
  onVerify: () => void
  onRestore: () => void
  onSetAuth: () => void
  onStop: () => void
  onWebdavHelp: () => void
  /** 正在编辑的全局默认，开始时等于 data.defaults；data.defaults 没有时不用给。 */
  defaults?: SettingsDefaults
  onDefaults: (d: SettingsDefaults) => void
  /** 保存全局默认；没有改动时按钮不可点。 */
  onSave: () => void
}

export function SettingsView({ data: d, now, onBackup, onVerify, onRestore, onSetAuth, onStop, onWebdavHelp, defaults: f, onDefaults, onSave }: SettingsViewProps) {
  const changed = JSON.stringify(f) !== JSON.stringify(d.defaults)
  const m = d.metadata
  const todo = <Pending state="未实现" />
  return (
    <div className="fs">
      <PageHead title="设置" lead="文件系统本身的信息、备份、访问方式和全局默认值。" />
      <div className="grid2">
        <div className="stack">
          <Card title="文件系统">
            <Kv
              label={110}
              rows={[
                ['名称', <span key="n">{d.fs.name || '（没有起名字）'}<span className="muted" style={{ display: 'block' }}>只用来显示；起名或改名用命令行 <span className="mono">{'filestore fs name <名称>'}</span></span></span>],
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
                  ['上次备份', !m.backup ? todo : m.backup.last == null ? <Chip kind="bad" key="b">从未备份</Chip> : <span key="b"><Chip kind={now - m.backup.last > 3 * 24 * 3600_000 ? 'warn' : 'ok'}>{`${span(now - m.backup.last)}前`}</Chip> {m.backup.target && <span className="muted">→ {m.backup.target}</span>}</span>],
                ]}
              />
              <Note kind="warn">元数据库丢了，文件内容就找不回来。它不在存储位置里，请定期备份，并把备份放到别处。</Note>
              <div className="row">
                <button type="button" className="btn primary" onClick={onBackup}>立即备份</button>
                <button type="button" className="btn" onClick={onVerify}>检查元数据库</button>
                <button type="button" className="btn" onClick={onRestore}>从备份恢复</button>
              </div>
              <div className="sep stack" style={{ gap: 8 }}>
                <div className="row" style={{ justifyContent: 'space-between' }}><span>定期备份（每天）</span><Pending state="待设计" /></div>
                <div className="row" style={{ justifyContent: 'space-between' }}><span>备份到存储位置，并能在元数据库丢失后找到</span><Pending state="待设计" /></div>
              </div>
            </div>
          </Card>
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
          <Card title="全局默认">
            <div className="stack" style={{ gap: 14 }}>
              <Check
                label="保留空间用内置默认"
                hint={<>存储位置自己没设置时用全局设置；全局也不设置，就用内置默认：一个小的固定值，不是零。<Pending state="待决定">内置默认的数值，待实测</Pending></>}
                checked={f.reserve == null}
                onChange={(v) => onDefaults({ ...f, reserve: v ? null : { size: { value: 20, unit: 'GiB' }, percent: null } })}
              />
              {f.reserve != null && (
                <ReserveField label="保留空间（全局）" value={f.reserve} onChange={(v) => onDefaults({ ...f, reserve: v })} hint="存储位置自己没设置时用它。绝对值和比例都写时取较大者；只用一种就把另一种留空。填 0 表示不保留。" />
              )}
              <OfflineThresholdField value={f.offlineThreshold} onChange={(v) => onDefaults({ ...f, offlineThreshold: v })} hint={<>两个条件都满足才判定离线。短暂错误由驱动自己重试，不算离线。<Pending state="待决定">阈值，以及是否让用户设置</Pending></>} />
              <Check label="离线时通知我" checked={f.notifyOffline} onChange={(v) => onDefaults({ ...f, notifyOffline: v })} hint={<Pending state="待设计">怎么通知、多久提醒一次</Pending>} />
              <div className="row"><button type="button" className="btn primary" disabled={!changed} onClick={onSave}>保存</button></div>
            </div>
          </Card>
          ) : (
          <Card title="全局默认" right={todo}>
            <span className="muted">存储位置自己没设置时用的值：保留空间、判定离线的阈值、离线时是否通知。</span>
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
