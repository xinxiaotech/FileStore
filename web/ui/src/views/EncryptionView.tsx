import { useState, type ReactNode } from 'react'
import { dateTime, size } from '../format'
import { canEncrypt, leftText, lostText, oldContentSize, STILL_OLD_LABEL, type EncryptionInfo, type ExportedKey, type LocationEncryption, type LostKeys, type TypedGroup } from '../model/encryption'
import { Bar, Card, Chip, Dialog, Field, Kv, Note, PageHead } from './parts'

export interface EncryptionViewProps {
  data: EncryptionInfo
  /** 第一次备份主密钥，或者再备份一次。 */
  onBackup: () => void
  onImport: () => void
  /** 换主密钥；leaked：旧的可能泄露了。 */
  onChange: (leaked: boolean) => void
  /** 主密钥和备份都找不回来了，换新的重新开始。 */
  onStartOver: () => void
  /** 启用或停用一个存储位置的加密。 */
  onSwitch: (l: LocationEncryption) => void
  /** 看一个存储位置的详情。 */
  onOpenLocation: (id: string) => void
  onOpenTasks: () => void
  /** 现在就合并这个存储位置，去掉上面删掉了的旧内容。 */
  onMerge: (l: LocationEncryption) => void
}

/** 加密页：主密钥、各存储位置的开关、正在换的进度，和加密挡得住什么、挡不住什么。 */
export function EncryptionView(p: EncryptionViewProps) {
  const d = p.data
  return (
    <div className="fs">
      <PageHead title="加密" lead="加密的存储位置上，拿到那块盘或那个网盘账号的人看不到文件内容和文件名。打开它们要用主密钥。" />
      <div className="grid2">
        <div className="stack">
          <MasterKeyCard {...p} />
          <LocationsCard {...p} />
          <ProgressCard {...p} />
        </div>
        <div className="stack">
          <Card title="挡得住什么">
            <div className="stack" style={{ gap: 12 }}>
              <div><b>看不到</b><div className="muted">文件内容、文件名、目录结构。{d.snapshotsEncrypted ? '新放的元数据库快照也加密，不管放到哪个存储位置。' : '有存储位置启用加密之后，元数据库快照也加密，不管放到哪个存储位置。'}</div></div>
              <div><b>仍然看得到</b><div className="muted">大约有多少数据、每份多大、什么时候写的。</div></div>
              <div><b>不防</b><div className="muted">拿走这台机器，或者能登录它的人：主密钥和元数据库都在这台机器上。要防这个，用操作系统的整盘加密。</div></div>
              <div><b>没有后门</b><div className="muted">主密钥的备份丢了、这台机器又坏了，加密的内容谁也打不开。</div></div>
            </div>
          </Card>
          <Card title="换一台机器，或者这台机器坏了">
            <div className="stack" style={{ gap: 12 }}>
              <span>需要两样：<b>主密钥的备份</b>，和放着数据的盘。</span>
              <span className="muted">在新机器上运行，按提示输入主密钥：</span>
              <span className="mono" style={{ overflowWrap: 'anywhere' }}>filestore metadata snapshot restore --from 存储位置的目录</span>
              <span className="muted">元数据库还在、只是这台机器上没有主密钥的，在这一页导入就行。</span>
            </div>
          </Card>
        </div>
      </div>
    </div>
  )
}

function MasterKeyCard({ data: d, onBackup, onImport, onChange, onStartOver }: EncryptionViewProps) {
  const { current, pending } = d
  if (d.problem) {
    return (
      <Card title="主密钥" right={<Chip kind="bad">读不出来</Chip>}>
        <Note kind="bad"><b>这台机器上存主密钥的文件读不出来：</b>{d.problem}。修好它之前，加密的存储位置打不开。</Note>
      </Card>
    )
  }
  if (!current) {
    return pending?.confirmed ? (
      <Card title="主密钥" right={<Chip kind="ok">备份好了</Chip>}>
        <div className="stack" style={{ gap: 12 }}>
          <span>主密钥（编号 <span className="mono">{pending.shortId}</span>）备份好了。在下面选要加密的存储位置，或者添加存储位置时勾上“加密”。</span>
          <div className="row"><button type="button" className="btn" onClick={onBackup}>再备份一次</button></div>
        </div>
      </Card>
    ) : (
      <Card title="主密钥" right={<Chip kind="mute">还没有用过加密</Chip>}>
        <div className="stack" style={{ gap: 12 }}>
          <span>用加密之前，先备份主密钥。以后换机器、机器坏了，都要靠它打开加密的内容。</span>
          <div className="row"><button type="button" className="btn primary" onClick={onBackup}>{pending ? '接着备份主密钥' : '备份主密钥，开始使用'}</button></div>
        </div>
      </Card>
    )
  }
  if (!current.present) {
    return (
      <Card title="主密钥" right={<Chip kind="bad">这台机器上没有</Chip>}>
        <div className="stack" style={{ gap: 12 }}>
          <Note kind="bad"><b>加密的存储位置现在打不开。</b>要导入编号 <span className="mono">{current.shortId}</span> 的主密钥。数据没有坏，导入之后就能用。</Note>
          <div className="row"><button type="button" className="btn primary" onClick={onImport}>导入主密钥</button></div>
          <div className="row" style={{ justifyContent: 'space-between' }}>
            <span className="muted">备份也找不回来了：</span>
            <button type="button" className="btn danger" onClick={onStartOver}>用新的主密钥重新开始</button>
          </div>
        </div>
      </Card>
    )
  }
  return (
    <Card title="主密钥" right={current.confirmed ? <Chip kind="ok">已备份</Chip> : <Chip kind="warn">没有备份过</Chip>}>
      <div className="stack" style={{ gap: 12 }}>
        {!current.confirmed && <Note kind="warn">还没有确认过它的备份：这台机器坏了，就打不开加密的内容。现在就备份。</Note>}
        <Kv label={90} rows={[['编号', <span className="mono" key="i">{current.shortId}</span>], ['创建于', dateTime(current.createdAt)]]} />
        {pending && !d.leak && <Note kind="info">准备好了一把新的（编号 <span className="mono">{pending.shortId}</span>），{pending.confirmed ? '也备份好了，还没有换上。' : '还没有备份，没有换上。'}点“换主密钥”接着做。</Note>}
        {d.lost && <Note kind="warn">{lostText(d.lost)}</Note>}
        {d.wanted.length > 0 && !d.lost && (
          <Note kind="warn">有的内容还要另一把主密钥（编号 {d.wanted.join('、')}）才打得开，把它也导入。</Note>
        )}
        {d.oldBackups && (
          <Note kind="info">
            {`换主密钥之前做的加密备份 ${d.oldBackups.count} 份，只有旧主密钥打得开，最近的是 `}<span className="mono" style={{ overflowWrap: 'anywhere' }}>{d.oldBackups.lastName}</span>{`（${dateTime(d.oldBackups.lastAt)}）。还要它们的话，旧主密钥的备份别扔。`}
          </Note>
        )}
        <div className="row">
          <button type="button" className={current.confirmed ? 'btn' : 'btn primary'} onClick={onBackup}>{current.confirmed ? '再备份一次' : '备份主密钥'}</button>
          <button type="button" className="btn" onClick={() => onChange(false)}>换主密钥</button>
          <button type="button" className="btn" onClick={onImport}>导入主密钥</button>
        </div>
        <div className="row" style={{ justifyContent: 'space-between' }}>
          <span className="muted">备份被人看到过、弄丢了：</span>
          <button type="button" className="btn danger" onClick={() => onChange(true)}>主密钥可能泄露了</button>
        </div>
      </div>
    </Card>
  )
}

function StateChips({ l }: { l: LocationEncryption }) {
  const left = leftText(l)
  return (
    <span className="row" style={{ gap: 6 }}>
      <Chip kind={l.encrypted ? 'ok' : 'mute'}>{l.encrypted ? '加密' : '不加密'}</Chip>
      {left && <Chip kind="info">{left}</Chip>}
      {l.oldContent && <Chip kind="warn">{l.oldContent.problem ? '有去不掉的旧内容' : '还有删掉的旧内容'}</Chip>}
      {l.leaked && <Chip kind="warn">还没有换完</Chip>}
      {l.plainSnapshots && <Chip kind="warn">有没加密的旧快照</Chip>}
      {l.unchecked && <Chip kind="warn">还没有查过</Chip>}
      {l.unopened.length > 0 && <Chip kind="warn">有打不开的密钥文件</Chip>}
      {l.plainQuarantined > 0 && <Chip kind="warn">{`${l.plainQuarantined.toLocaleString()} 份被隔离的没有加密`}</Chip>}
    </span>
  )
}

function LocationsCard({ data: d, onSwitch, onOpenLocation }: EncryptionViewProps) {
  const ready = canEncrypt(d)
  return (
    <Card title="存储位置">
      {d.locations.length === 0 ? (
        <span className="muted">还没有存储位置。添加时可以选要不要加密。</span>
      ) : (
        <div className="stack" style={{ gap: 12 }}>
          <div className="table-wrap">
            <table style={{ minWidth: 0 }}>
              <tbody>
                {d.locations.map((l) => (
                  <tr key={l.id}>
                    <td>
                      <button type="button" className="row-title row-pick" aria-label={`${l.name} 的详情`} onClick={() => onOpenLocation(l.id)}>{l.name}</button>
                      <div style={{ marginTop: 4 }}><StateChips l={l} /></div>
                    </td>
                    <td style={{ textAlign: 'right' }}>
                      <button type="button" className="btn small" aria-label={`${l.encrypted ? '停用' : '启用'}“${l.name}”的加密`} onClick={() => onSwitch(l)}>{l.encrypted ? '停用' : '启用'}</button>
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
          {!ready && !d.current && <span className="muted">第一次启用时先备份主密钥。</span>}
        </div>
      )}
    </Card>
  )
}

/** 还没有做完的事：换过来的进度、等哪些存储位置上线、泄露之后还差什么。都做完时不显示。 */
function ProgressCard({ data: d, onOpenTasks, onMerge }: EncryptionViewProps) {
  const { running, queued, last, held } = d.rewrite
  const left = d.locations.reduce((n, l) => n + l.leftCount, 0)
  const bytes = d.locations.reduce((n, l) => n + l.leftBytes, 0)
  const behind = d.locations.filter((l) => l.behind.length > 0)
  const plain = d.locations.filter((l) => l.plainSnapshots).map((l) => l.name)
  const newer = d.leak?.snapshotsNewer ?? []
  const unchecked = d.locations.filter((l) => l.unchecked).map((l) => l.name)
  const unopened = d.locations.filter((l) => l.unopened.length > 0)
  const quarantined = d.locations.filter((l) => l.plainQuarantined > 0).map((l) => l.name)
  const stuck = d.locations.filter((l) => l.leakedQuarantined > 0)
  const old = d.locations.filter((l) => l.oldContent != null)
  if (left === 0 && old.length === 0 && behind.length === 0 && plain.length === 0 && quarantined.length === 0 && unchecked.length === 0 && unopened.length === 0 && !d.leak && !running) return null
  const state = running
    ? running.paused ? '已暂停' : '正在换'
    : held ? '等恢复之后的检查做完' : queued ? '排着，等别的任务做完' : left > 0 ? '等着做' : null
  return (
    <Card title="还没有做完的" right={state && <Chip kind={running && !running.paused ? 'info' : 'warn'}>{state}</Chip>}>
      <div className="stack" style={{ gap: 12 }}>
        {d.leak && (
          <Note kind="warn">
            <b>正在换掉旧主密钥保护着的一切。</b>
            全部换完之前，拿着旧主密钥的人还打得开没有换的那些。
            {d.leak.snapshotsLeft.length > 0 && ` 旧的元数据库快照还没有换掉的：${d.leak.snapshotsLeft.join('、')}。`}
            {newer.length > 0 && ` ${newer.join('、')} 上有恢复元数据库之前留下的、序号更大的快照，不会自动删：确认不要了，删掉它们，再做一次快照。`}
            {(left > 0 || behind.length > 0 || d.leak.snapshotsLeft.length > newer.length) && ' 离线、只读的存储位置要能写入了才换得了。'}
            {d.leak.waitingDeletion > 0 && ` 有 ${d.leak.waitingDeletion.toLocaleString()} 个旧文件等着删除：过了宽限期（一般几分钟）、那里在线就删。`}
            {stuck.length > 0 && ` ${stuck.map((l) => `${l.name} 上 ${l.leakedQuarantined.toLocaleString()} 份`).join('、')}被隔离的副本还是用旧的密钥加密的，不会重写：到任务与维护页删掉它们，才换得完。`}
          </Note>
        )}
        {behind.length > 0 && (
          <Note kind="warn">
            <b>旧主密钥的备份先别扔</b>，还要用它打开：
            <ul style={{ margin: '4px 0 0', paddingLeft: 20 }}>
              {behind.map((l) => <li key={l.id}>{l.name}：{l.behind.map((w) => STILL_OLD_LABEL[w]).join('，')}。{l.unchecked ? '上线之后自动检查、更新。' : '能写入时自动更新。'}</li>)}
            </ul>
          </Note>
        )}
        {unchecked.length > 0 && <Note kind="warn">{unchecked.join('、')} 还没有整个查过：元数据库和它可能不是同一个时候的，查过之前不删、不重写上面的副本。在线时自动查。再也接不上、或者有副本一直读不出来的，移除它才不再等。</Note>}
        {unopened.map((l) => (
          <Note key={l.id} kind="warn">
            {l.name} 上有打不开的密钥文件，没有动它：
            <ul style={{ margin: '4px 0 0', paddingLeft: 20 }}>{l.unopened.map((f) => <li key={f} style={{ overflowWrap: 'anywhere' }}>{f}</li>)}</ul>
          </Note>
        ))}
        {old.map((l) => (
          <Note key={l.id} kind="warn">
            <b>{`${l.name} 上可能还有删掉了的旧内容（${oldContentSize(l.oldContent!)}）。`}</b>
            {l.leaked ? '它们没有加密，或者用可能泄露了的密钥加密。' : '它们没有加密。'}
            还留在段文件（装很多 object 的大文件）里，拿到那块盘的人直接看文件就找得到。
            {l.oldContent!.problem ? `现在去不掉：${l.oldContent!.problem.replace(/。$/, '')}。` : `旧的都换过来、删掉、完整地合并一遍之后才没有${l.oldContent!.merge ? `：${l.oldContent!.merge}。` : '，在线时在后台自动做。'}`}
            {l.oldContent!.canMerge && <div className="row" style={{ marginTop: 6 }}><button type="button" className="btn small" aria-label={`现在就合并“${l.name}”`} onClick={() => onMerge(l)}>现在就合并</button></div>}
          </Note>
        ))}
        {plain.length > 0 && <Note kind="warn">{plain.join('、')} 上可能还有没加密的旧元数据库快照，里面有全部文件名。能写入时自动换成加密的。</Note>}
        {quarantined.length > 0 && <Note kind="warn">{quarantined.join('、')} 上有启用加密之前就被隔离的副本，没有加密，也不会换过来：删掉它们之前一直在。</Note>}
        {left > 0 && <span>{`还有 ${left.toLocaleString()} 份副本（${size(bytes)}）要换过来。在后台一份份地做，期间照常读写。`}</span>}
        {running && running.total > 0 && (
          <div>
            <Bar percent={(running.done / running.total) * 100} label="已完成" />
            <div className="muted" style={{ marginTop: 6 }}>{`已处理 ${running.done.toLocaleString()} / ${running.total.toLocaleString()} 份`}</div>
          </div>
        )}
        {!running && last && left > 0 && <span className="muted">{`上一次（${dateTime(last.at)}）${last.ok ? '' : '没有做成'}：${last.message}`}</span>}
        {(running || left > 0) && <div className="row"><button type="button" className="btn small" onClick={onOpenTasks}>到任务页暂停或限速</button></div>}
      </div>
    </Card>
  )
}

const cancel = (label: string, onClick: () => void) => <button type="button" className="btn" onClick={onClick}>{label}</button>
const Failed = ({ error }: { error?: string }) => (error ? <Note kind="bad">{error}</Note> : null)

/** 主密钥的各组，每组标着是第几组。 */
function KeyGroups({ groups }: { groups: string[] }) {
  return (
    <ol className="key-groups" aria-label="主密钥">
      {groups.map((g, i) => <li key={i}><span className="muted">{i + 1}</span><span className="mono">{g}</span></li>)}
    </ol>
  )
}

/**
 * 备份主密钥：显示出来抄下，或者存成文件，然后照着备份输回两组。
 * ask：要输的是第几组；null 是以前确认过的，看完就行，不再问。keyData：还没有取到时不给。
 */
export function BackupMasterKeyDialog(p: {
  keyData?: ExportedKey
  ask: [number, number] | null
  /** 换上的是新的一把，不是第一次。 */
  replacing?: boolean
  /** 页面不是从本机打开的，也没有用 HTTPS，主密钥会明着经过网络：先问，点了才取出来。 */
  onShowAnyway?: () => void
  /** 换主密钥的请求没有收到回应，不知道换上了没有。 */
  unsure?: boolean
  busy?: boolean
  error?: string
  onSaveFile: () => void
  onCancel: () => void
  onConfirm: (typed: TypedGroup[]) => void
}) {
  const [typing, setTyping] = useState(false)
  const [text, setText] = useState(['', ''])
  const k = p.keyData
  const ask = p.ask
  const title = p.replacing ? '备份新的主密钥' : '备份主密钥'
  if (typing && ask) {
    const full = text.every((t) => t.trim().length === 5)
    return (
      <Dialog
        title={title}
        foot={<>{cancel('取消', p.onCancel)}{cancel('再看一次', () => setTyping(false))}<button type="button" className="btn primary" disabled={!full || p.busy} onClick={() => p.onConfirm(ask.map((group, i) => ({ group, text: text[i] })))}>{p.busy ? '正在核对…' : '确认'}</button></>}
      >
        {p.unsure && <Note kind="warn"><b>不知道换上了没有。</b>新旧两把主密钥的备份都留着，直到加密页写明用的是哪一把。再点一次“确认”会先看换上了没有。</Note>}
        <span>照着你<b>刚存下的备份</b>输入这两组，确认没有抄错。</span>
        {ask.map((n, i) => <Field key={n} label={`第 ${n} 组`} mono value={text[i]} onChange={(v) => setText(text.map((t, j) => (j === i ? v : t)))} placeholder="5 个字符，不分大小写" />)}
        <Failed error={p.error} />
      </Dialog>
    )
  }
  if (p.onShowAnyway) {
    return (
      <Dialog title={title} foot={<>{cancel('取消', p.onCancel)}<button type="button" className="btn danger-fill" disabled={p.busy} onClick={p.onShowAnyway}>仍然在这里显示</button></>}>
        <Note kind="bad"><b>在这里显示，主密钥会不加密地经过网络。</b>这个页面不是从本机打开的，也没有用 HTTPS：能看到这段网络的人拿得到它。</Note>
        <span>更稳妥的是在那台机器上运行 <span className="mono">filestore key backup</span>。</span>
        <Failed error={p.error} />
      </Dialog>
    )
  }
  return (
    <Dialog
      title={title}
      tag={k && <span className="muted">编号 <span className="mono">{k.shortId}</span></span>}
      foot={<>{cancel(ask ? '取消' : '关闭', p.onCancel)}{ask && <button type="button" className="btn primary" disabled={!k} onClick={() => setTyping(true)}>我存好了</button>}</>}
    >
      <Note kind="warn"><b>丢了它，机器又坏了，加密的内容谁也打不开。</b>拿到它和你的盘的人，看得到全部内容。</Note>
      <span>抄在纸上，或者存成文件放到别处。不要和加密的盘放在一起。</span>
      {k ? <KeyGroups groups={k.groups} /> : p.error ? <Failed error={p.error} /> : <span className="muted" role="status">正在取出主密钥…</span>}
      <div className="row"><button type="button" className="btn" disabled={!k} onClick={p.onSaveFile}>存成文件</button></div>
    </Dialog>
  )
}

/** 导入主密钥：输入各组，或者选存成的文件。wanted：要的是哪一把（编号）。 */
export function ImportMasterKeyDialog(p: { wanted: string[]; busy?: boolean; error?: string; onCancel: () => void; onImport: (text: string) => void }) {
  const [text, setText] = useState('')
  return (
    <Dialog
      title="导入主密钥"
      foot={<>{cancel('取消', p.onCancel)}<button type="button" className="btn primary" disabled={!text.trim() || p.busy} onClick={() => p.onImport(text)}>{p.busy ? '正在导入…' : '导入'}</button></>}
    >
      <span>输入备份的 14 组字符，或者选当时存成的文件。{p.wanted.length > 0 && <>要的是编号 <span className="mono">{p.wanted.join('、')}</span> 的。</>}</span>
      <label className="field">
        <span>主密钥</span>
        <textarea className="mono" rows={4} value={text} autoComplete="off" spellCheck={false} onChange={(e) => setText(e.target.value)} />
        <small className="hint">不分大小写，中间的 - 和空格可以不写。</small>
      </label>
      <label className="field">
        <span>或者选文件</span>
        <input type="file" accept=".txt,text/plain" onChange={(e) => void e.target.files?.[0]?.text().then(setText)} />
      </label>
      <Failed error={p.error} />
    </Dialog>
  )
}

/** 换主密钥之前的说明；offline：现在离线、之后才更新得了的加密的存储位置。 */
export function ChangeMasterKeyDialog(p: { leaked: boolean; offline: string[]; busy?: boolean; error?: string; onCancel: () => void; onNext: () => void }) {
  const items: ReactNode[] = p.leaked
    ? [
        '换一把新的主密钥，重新备份。',
        '已经加密的数据在后台全部重写一遍，数据多时要很久，网盘上会占流量。期间照常读写。',
        '旧的元数据库快照换成新的。都做完之后，程序放在存储位置上的，旧主密钥都打不开了。',
      ]
    : ['换一把新的主密钥，重新备份。', '数据不用重写，马上就好。']
  return (
    <Dialog
      title={p.leaked ? '主密钥可能泄露了' : '换主密钥'}
      foot={<>{cancel('取消', p.onCancel)}<button type="button" className={p.leaked ? 'btn danger-fill' : 'btn primary'} disabled={p.busy} onClick={p.onNext}>下一步：备份新的主密钥</button></>}
    >
      <span>接下来会：</span>
      <ol style={{ margin: 0, paddingLeft: 20 }}>{items.map((t, i) => <li key={i}>{t}</li>)}</ol>
      {p.leaked && <Note kind="warn">别人已经拷走的旧数据救不回来：拿着旧主密钥仍然打得开。</Note>}
      {!p.leaked && <Note kind="info">怀疑旧的被人看到过，不要用这个，用“主密钥可能泄露了”：这里换了之后，旧的仍然打得开别人拷走的盘。</Note>}
      {p.offline.length > 0 && <Note kind="warn">{p.offline.join('、')} 现在离线，上线之后才更新。</Note>}
      <Note kind="info">旧主密钥的备份先别扔：换了之后，这一页写明还有什么要用它打开。</Note>
      <Failed error={p.error} />
    </Dialog>
  )
}

/** 主密钥和备份都找不回来了，换新的重新开始之前的说明；lost：因此读不出来的，没有时是 null。 */
export function StartOverDialog(p: { lost: LostKeys | null; busy?: boolean; error?: string; onCancel: () => void; onNext: () => void }) {
  return (
    <Dialog
      title="用新的主密钥重新开始"
      foot={<>{cancel('取消', p.onCancel)}<button type="button" className="btn danger-fill" disabled={p.busy} onClick={p.onNext}>下一步：备份新的主密钥</button></>}
    >
      <Note kind="bad"><b>先再找一找旧主密钥的备份。</b>抄下的纸、存成的文件都行，找到了导入就能用，不用重新开始。</Note>
      {p.lost ? (
        <>
          <span>重新开始之后，下面这些仍然读不出来：</span>
          <ul style={{ margin: 0, paddingLeft: 20 }}>
            {p.lost.locations.map((l) => <li key={l.name}>{`${l.name} 上 ${l.count.toLocaleString()} 份副本（${size(l.bytes)}）`}</li>)}
            {p.lost.backups && <li>{`手动做的加密备份 ${p.lost.backups.count} 份，最近的是 `}<span className="mono" style={{ overflowWrap: 'anywhere' }}>{p.lost.backups.lastName}</span></li>}
          </ul>
          {p.lost.locations.length > 0 && (p.lost.onlyCount > 0
            ? <Note kind="warn">{`其中 ${p.lost.onlyCount.toLocaleString()} 个 object（${size(p.lost.onlyBytes)}）别处没有打得开的副本，用到它们的文件读不全。`}</Note>
            : <Note kind="info">它们在别处都有打得开的副本，会照着重写。</Note>)}
        </>
      ) : <span>没有副本是用旧的主密钥加密的。</span>}
      <Note kind="info">这些都不删，以后找到旧主密钥的备份，导入就能读。存储位置上用旧主密钥加密的旧元数据库快照，照常随新的快照换掉。</Note>
      <Failed error={p.error} />
    </Dialog>
  )
}

/** 启用或停用一个存储位置的加密。objectCount：现在有多少份副本要换过来。last：停用的是最后一个加密的，元数据库快照之后也不加密。 */
export function SwitchEncryptionDialog(p: { name: string; on: boolean; objectCount: number; network?: boolean; needsBackup?: boolean; last?: boolean; busy?: boolean; error?: string; onCancel: () => void; onConfirm: () => void }) {
  const n = p.objectCount
  return (
    <Dialog
      title={`${p.on ? '启用' : '停用'}“${p.name}”的加密`}
      foot={<>{cancel('取消', p.onCancel)}<button type="button" className="btn primary" disabled={p.busy} onClick={p.onConfirm}>{p.busy ? '正在做…' : p.needsBackup ? '下一步：备份主密钥' : p.on ? '启用' : '停用'}</button></>}
    >
      <span>{p.on ? '之后写进去的都加密。拿到它的人看不到文件内容和文件名。' : '之后写进去的不加密，拿到它的人看得到文件内容。'}</span>
      {n > 0 && <span>{`已有的 ${n.toLocaleString()} 份副本在后台一份份${p.on ? '换成加密的' : '换成不加密的'}，期间照常读写${p.network ? '。网盘上要全部下载、再上传一遍，占流量' : ''}。`}</span>}
      {p.last && <Note kind="warn"><b>它是最后一个加密的存储位置。</b>停用之后，放到各存储位置的元数据库快照也不加密，里面有全部文件名。</Note>}
      {p.on && n > 0 && (
        <Note kind="warn"><b>以前没有加密的内容，删掉之后仍可能被恢复工具找回来。</b>很在意的话，换一块新的盘、一开始就加密，再把旧盘彻底擦除。</Note>
      )}
      <Failed error={p.error} />
    </Dialog>
  )
}
