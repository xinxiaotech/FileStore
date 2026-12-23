import { useId, useState, type ReactNode } from 'react'
import { dateTime, size, span } from '../format'
import { CHECK_COST_NOTE, CHECK_OFF_NOTE, checkEveryDays, checkEveryText, daysToCheckEvery, type CheckEvery } from '../model/location'
import { summarize, type BoostLevel, type MaintainAction, type PeriodicCheckInfo, type QuarantinedCopy, type QuarantineSummary, type RecoveryHold, type TasksData } from '../model/tasks'
import type { WaitingAt } from '../model/waiting'
import { Bar, Card, Check, Chip, Dialog, Kv, Note, NumberBox, PageHead, Pending } from './parts'
import { UnreadCard, WaitingCard } from './WaitingView'

export interface TasksViewProps {
  data: TasksData
  now: number
  /** 请求已经发出、还没有回音的操作：按钮暂时不能再点，免得重复提交。同组的任务在进行时照常能点，点了排在它后面；进度看“后台任务”。 */
  busy?: MaintainAction[]
  /** 手动开始、排在同组的任务后面的操作：按钮不能再点，显示“已排队”（再点也只是并进排着的那一次）。 */
  queuedActions?: MaintainAction[]
  /** 对一个任务：暂停或继续（按它现在暂停着没有）、限速（弹出对话框由调用方做）、取消。 */
  onTask: (id: string, action: 'pause' | 'limit' | 'cancel') => void
  /** 全部暂停；都暂停着时是全部继续。 */
  onPauseAll: () => void
  onMaintain: (what: MaintainAction) => void
  /** 删除被隔离的副本：选中的几份，或者 all（全部，包括没有列出的）。要先确认，确认对话框由调用方弹出。 */
  onDeleteQuarantined: (which: string[] | 'all') => void
  /** 不等存储位置上线，直接删等着的副本（对话框由调用方弹出）。 */
  onDropWaiting: (w: WaitingAt) => void
  /** 自动修复因大量丢失暂停后，用户确认照常修复这个存储位置。 */
  onResumeRepair: (location: string) => void
  /** 不等没查全的存储位置，解除恢复保护（确认对话框由调用方弹出）。 */
  onLiftHold: () => void
  onBoost: (level: BoostLevel) => void
  /** 打开一个文件的详情（受影响的文件）。 */
  onOpenFile: (path: string) => void
  /** 打开设置文件系统级定期检查周期的对话框（对话框由调用方弹出）。 */
  onSetPeriodic: () => void
}

const LEVELS: { id: BoostLevel; name: string; desc: string }[] = [
  { id: 'none', name: '关闭', desc: '正常写入：程序得知写好时，数据已经存到盘上' },
  { id: 'delay', name: '延迟落盘', desc: '程序得知写好时数据可能还在内存里，后台成批存到盘上。崩溃或断电后回到较早的一致状态，丢最近一段写入' },
  { id: 'memory', name: '纯内存', desc: '不落盘，进程退出即丢；只适合可重新生成的数据' },
]


export function TasksView({ data: d, now, busy = [], queuedActions = [], onTask, onPauseAll, onMaintain, onDeleteQuarantined, onDropWaiting, onResumeRepair, onLiftHold, onBoost, onOpenFile, onSetPeriodic }: TasksViewProps) {
  const c = d.check
  const paused = d.repairPaused
  const boostName = useId()
  const todo = <Pending state="未实现" />
  const running = d.running ?? []
  /** 一个执行按钮：这个操作正在执行时不能点，换成“正在…”。 */
  const run = (what: MaintainAction, label: string, cls = 'btn') => (
    <button type="button" className={cls} disabled={busy.includes(what) || queuedActions.includes(what)} onClick={() => onMaintain(what)}>{queuedActions.includes(what) ? `${label}（已排队）` : label}</button>
  )
  return (
    <div className="fs">
      <PageHead title="任务与维护" lead="后台任务在这里看进度；耗时操作都能中断、重启，重复执行不会出错。">
        {run('replan', '重新规划')}
        {run('compact', '整理')}
      </PageHead>
      <div className="stack">
        {d.recoveryHold && <RecoveryHoldCard hold={d.recoveryHold} now={now} checking={d.checking} onCheck={run('check', '现在检查')} onLift={onLiftHold} />}
        <Card title="后台任务" right={<button type="button" className="btn small" onClick={onPauseAll} disabled={!running.length}>{running.length > 0 && running.every((t) => t.paused) ? '全部继续' : '全部暂停'}</button>}>
          {running.map((t) => (
            <div className="progress-row" key={t.id}>
              <div><div style={{ fontWeight: 600 }}>{t.name}</div><span className="muted">{t.desc}</span></div>
              <div>{t.percent != null && <Bar percent={t.percent} label="已完成" />}<div className="muted" style={{ marginTop: t.percent != null ? 6 : 0 }}>{t.cancelling ? '正在取消…' : t.pausing ? `正在暂停：手上这一份做完就停 · ${t.state}` : t.paused ? `已暂停：停在两份之间，点“继续”接着做 · ${t.state}` : t.state}</div></div>
              <div className="row" style={{ gap: 6 }}>
                {t.cancellable && <button type="button" className="btn small" disabled={t.cancelling} onClick={() => onTask(t.id, 'cancel')}>取消</button>}
                <button type="button" className="btn small" disabled={t.cancelling} onClick={() => onTask(t.id, 'pause')}>{t.paused ? '继续' : '暂停'}</button>
                {t.limitable !== false && <button type="button" className="btn small" onClick={() => onTask(t.id, 'limit')}>限速</button>}
              </div>
            </div>
          ))}
          {d.queued.map((t) => (
            <div className="progress-row" key={t.id}>
              <div><div style={{ fontWeight: 600 }}>{t.name}</div><span className="muted">{t.desc}</span></div>
              <div className="muted">{t.state}</div>
              <div className="row" style={{ gap: 6 }}>
                <button type="button" className="btn small" onClick={() => onTask(t.id, 'cancel')}>取消</button>
              </div>
            </div>
          ))}
          {d.running == null ? (
            <div className="row"><span className="muted">进行中的任务、进度和队列</span>{todo}</div>
          ) : (
            <div className="row" style={{ paddingTop: 12 }}>
              {d.idle.map((i) => <Chip key={i} kind="mute">{i}</Chip>)}
              {running.length === 0 && d.queued.length === 0 && <span className="muted">现在没有进行中的任务。</span>}
            </div>
          )}
          {d.events && (
            <div className="sep stack" style={{ gap: 6, marginTop: 12 }}>
              <span className="muted">最近的后台事件（新的在前）</span>
              {d.events.length === 0 ? <span>还没有。</span> : (
                <ul className="note-list">{d.events.slice(-EVENTS_SHOWN).reverse().map((e, i) => <li key={d.events!.length - i}><span className="muted" title={dateTime(e.at)}>{`${span(Math.max(0, now - e.at))}前`}</span> {e.text}</li>)}</ul>
              )}
              {d.events.length > EVENTS_SHOWN && <span className="muted">{`更早的 ${d.events.length - EVENTS_SHOWN} 条没有列出。`}</span>}
            </div>
          )}
        </Card>
        {d.waiting != null && d.waiting.length > 0 && <WaitingCard waiting={d.waiting} onDrop={onDropWaiting} />}
        {d.unread != null && d.unread.count + d.unread.tooMany.length > 0 && <UnreadCard unread={d.unread} />}
        <div className="grid2">
          <Card title="回收" right={d.reclaim ? <Chip kind="info">默认只预览</Chip> : <Pending state="未实现">预览</Pending>}>
            <div className="stack" style={{ gap: 12 }}>
              <span className="muted">
                {d.reclaim
                  ? `只清理已到期的旧数据。不再用的数据会多留 ${d.reclaim.graceMinutes} 分钟（宽限期），免得正在读的程序读到一半失败；正在写入和复制的数据有 ${d.reclaim.leaseMinutes} 分钟的租约保护。默认只预览，不删除。`
                  : '只清理已到期的旧数据。不再用的数据会多留一段时间（宽限期），免得正在读的程序读到一半失败；正在写入和复制的数据有租约保护。常驻进程也会定期自己回收。'}
              </span>
              {d.reclaim ? (
                <table style={{ minWidth: 0 }}>
                  <thead><tr><th>类别</th><th>已到期</th><th>可释放</th><th>未到期（排除）</th></tr></thead>
                  <tbody>{d.reclaim.rows.map((r) => <tr key={r.what}><td>{r.what}</td><td>{r.itemCount.toLocaleString()}</td><td>{size(r.bytes)}</td><td>{r.notDue.toLocaleString()}</td></tr>)}</tbody>
                </table>
              ) : (
                <div className="row"><span className="muted">已到期和未到期的各有多少、能释放多少空间</span>{todo}</div>
              )}
              {running.length > 0 && (
                <Note kind="warn">{`现在有任务在跑（${running.map((t) => t.name).join('、')}）。执行回收前最好等它们结束；它们登记的数据还在租约内，不会被删。`}</Note>
              )}
              {d.reclaim?.blocked && <Note kind="warn"><b>{d.reclaim.blocked.location} 离线</b>：其上的 {d.reclaim.blocked.itemCount} 项待删除要等它上线后才能处理。</Note>}
              <div className="row">
                {run('reclaim', '执行已到期的回收', 'btn primary')}
                <button type="button" className="btn" onClick={() => onMaintain('shorten-grace')}>缩短宽限期</button>
              </div>
            </div>
          </Card>
          {c ? (
          <Card title="完整性检查" right={<Chip kind={c.lostObjects > 0 ? 'bad' : paused.length > 0 ? 'warn' : c.quarantinedNow > 0 ? 'info' : 'mute'}>{(c.at ? `上次 ${span(now - c.at)}前` : '从未检查') + (c.lostObjects > 0 ? ' · 有数据读不到' : paused.length > 0 ? ' · 自动修复已暂停' : c.quarantinedNow > 0 ? ' · 已自动修复' : '')}</Chip>}>
            <div className="stack" style={{ gap: 12 }}>
              <span className="muted">逐个副本读出并核对大小和校验和。损坏或丢失的副本，只要它的 object 另有一份当下核对通过的副本，就自动修复：有问题的副本被隔离，再由调和器从好副本补一份。接入不上的副本只计数，不下结论。</span>
              {c.at == null ? <span>还没有做完过一次检查。</span> : (
                <>
                  <div className="grid4">
                    {([['无误', c.good], ['损坏', c.corrupt], ['丢失', c.missing], ['接入不上', c.unreachable]] as const).map(([k, v]) => (
                      <div key={k}><div className="muted">{k}</div><div className="big">{v.toLocaleString()}</div></div>
                    ))}
                  </div>
                  <span className="muted">上面按副本计。</span>
                </>
              )}
              {c.lostObjects > 0 && (
                <Note kind="bad">
                  <b>{c.lostObjects} 个 object 没有好副本</b>：它们的副本都损坏或丢失，也没有接入不上的，这部分数据已无法找回，读到会失败。先确认元数据库完好（设置页的数据库自检），再从备份找回{c.lostFiles ? '下面这些' : '受影响的'}文件、重新上传覆盖它们。
                  {c.lostFiles
                    ? <ul className="note-list">{c.lostFiles.map((f) => <li key={f}><a href="#file" onClick={(e) => { e.preventDefault(); onOpenFile(f) }}>{f}</a></li>)}</ul>
                    : <div className="row" style={{ marginTop: 8 }}><span>受影响的文件</span>{todo}</div>}
                </Note>
              )}
              {c.quarantinedNow > 0 && <Note kind="info">{`已自动修复 ${c.quarantinedNow.toLocaleString()} 份损坏或丢失的副本：它们被隔离（不再算数，文件留着），调和器正从好副本补齐。确认后可以在下面的“被隔离的副本”里删除。`}</Note>}
              {paused.map((p) => (
                <Note kind="warn" key={p.location}>
                  {p.missing > 0 ? (
                    <>
                      <b>{`${p.location} 一次丢失了 ${p.missing.toLocaleString()} 份副本，已暂停对它的自动修复。`}</b>
                      {`一次丢这么多，多半是这个存储位置的路径、挂载或账号出了问题，不是数据真没了。它上面这些副本${p.corrupt > 0 ? `（另有 ${p.corrupt.toLocaleString()} 份损坏的）` : ''}现在没有隔离，也不会从别处补，相关的 object 也不因此判为丢失。先检查这个存储位置，修好后重新检查；确认真的丢了，再照常修复：把它们重新读一遍，仍有问题、别处有好副本的隔离掉，再从别处补一份。`}
                    </>
                  ) : (
                    <>
                      <b>{`${p.location} 的自动修复仍然暂停着，它上面 ${p.corrupt.toLocaleString()} 份损坏的副本没有隔离。`}</b>
                      {'它之前一次丢失了大量副本，因此暂停了自动修复；当时丢失的那些副本已经没有记录了，剩下这些损坏的副本也不会从别处补。重新检查一次，会按那次的结果重新判定；不想等检查，可以照常修复：把它们重新读一遍，仍有问题、别处有好副本的隔离掉，再从别处补一份。'}
                    </>
                  )}
                  <div className="row" style={{ marginTop: 8 }}>
                    <button type="button" className="btn" onClick={() => onResumeRepair(p.location)}>{`照常修复 ${p.location}`}</button>
                  </div>
                </Note>
              ))}
              {c.unreachable > 0 && <Note kind="warn">{`${c.unreachable.toLocaleString()} 个副本接入不上（在 ${c.unreachableLocations.join('、')} 上），没核对。等它们能访问后再查。`}</Note>}
              <div>{run('check', '检查', 'btn primary')}</div>
            </div>
          </Card>
          ) : (
          <Card title="完整性检查" right={todo}>
            <div className="stack" style={{ gap: 12 }}>
              <span className="muted">逐个副本读出并核对大小和校验和，做完自动修复。接入不上的副本只计数，不下结论。</span>
              <div className="row"><span className="muted">上次检查的时间和结果、受影响的文件</span>{todo}</div>
              <div>{run('check', '检查', 'btn primary')}</div>
            </div>
          </Card>
          )}
        </div>
        {d.periodic ? <PeriodicCard p={d.periodic} now={now} onSet={onSetPeriodic} /> : (
          <Card title="定期检查" right={todo}>
            <span className="muted">常驻进程按轮把最后核对时间早于周期的副本读出来核对，做完自动修复。</span>
          </Card>
        )}
        {d.quarantined == null ? (
          <Card title="被隔离的副本" right={todo}>
            <span className="muted">修复时被隔离的损坏或丢失的副本列在这里，确认没用了再删除。</span>
          </Card>
        ) : d.quarantined.length > 0 && <QuarantineCard copies={d.quarantined} total={d.quarantineTotal ?? summarize(d.quarantined)} onDelete={onDeleteQuarantined} onOpenFile={onOpenFile} />}
        <div className="grid2">
          <Card title="加速模式" right={<Pending state="待决定">范围、时限与未落盘上限</Pending>}>
            <div className="stack" style={{ gap: 12 }}>
              <Note kind="warn">临时放松持久性，换取小文件批量写入的速度（解压、编译、批量导入）。默认关闭，随时可关；关闭时先把未落盘的数据落盘并报告结果。</Note>
              {d.boost ? (
                <>
                  <div role="radiogroup" aria-label="加速模式">
                    {LEVELS.map((l) => (
                      <label className="radio" key={l.id}>
                        <input type="radio" name={boostName} checked={d.boost!.level === l.id} onChange={() => onBoost(l.id)} />
                        <span><b>{l.name}</b><br /><span className="muted">{l.desc}</span></span>
                      </label>
                    ))}
                  </div>
                  <Kv label={100} rows={[['范围', d.boost.scope ?? <Pending state="待决定" key="s">按挂载、按进程还是按目录</Pending>], ['时限', d.boost.timeLimit], ['未落盘上限', d.boost.cap]]} />
                  <div className="row">
                    <Chip kind={d.boost.dirtyBytes ? 'warn' : 'mute'}>{`当前未落盘 ${size(d.boost.dirtyBytes)}`}</Chip>
                    <Chip kind="mute">{`最长窗口 ${d.boost.window}`}</Chip>
                  </div>
                </>
              ) : (
                <div className="row"><span className="muted">开关、范围、时限和未落盘的数据</span>{todo}</div>
              )}
            </div>
          </Card>
          <Card title="孤儿与一致性检查" right={<Pending state="待设计" />}>
            <div className="stack" style={{ gap: 12 }}>
              <span className="muted">发现元数据之外的问题：存储位置里有 object 而元数据没有记录；记录指向不存在的 blob；没有任何记录引用的 blob。</span>
              {d.orphans ? (
                <table style={{ minWidth: 0 }}>
                  <thead><tr><th>类型</th><th>发现</th><th>处理</th></tr></thead>
                  <tbody>{d.orphans.map((o) => <tr key={o.kind}><td>{o.kind}</td><td>{o.found ?? '—'}</td><td>{o.handling}</td></tr>)}</tbody>
                </table>
              ) : (
                <div className="row"><span className="muted">各类问题发现了多少、怎么处理</span>{todo}</div>
              )}
              <div><button type="button" className="btn" onClick={() => onMaintain('orphans')}>检查</button></div>
            </div>
          </Card>
        </div>
      </div>
    </div>
  )
}

/** 定期检查：文件系统级的周期、现在到期多少、下一轮和上一轮。 */
function PeriodicCard({ p, now, onSet }: { p: PeriodicCheckInfo; now: number; onSet: () => void }) {
  const every = p.setting ?? p.builtin
  const last = p.last
  const problems = last ? last.corrupt + last.missing : 0
  return (
    <Card title="定期检查" right={<Chip kind={every === 'off' ? 'warn' : 'mute'}>{`文件系统级：${checkEveryText(every)}`}</Chip>}>
      <div className="stack" style={{ gap: 12 }}>
        <span className="muted">常驻进程按轮把最后核对时间早于周期的副本读出来核对（从来没核对过的也算，最久没核对的先查），做完自动修复，规则和检查一样。各存储位置可以在详情里另设周期或不定期检查，没设的用这里的。离线的存储位置这一轮跳过，上线之后再查。</span>
        <Kv
          label={130}
          rows={[
            ['文件系统级周期', <span className="row" key="e">{checkEveryText(every)}<span className="muted">{p.setting == null ? '内置默认' : '文件系统级设置'}</span><button type="button" className="btn small" onClick={onSet}>设置</button></span>],
            ['现在到期', p.running ? `一轮正在核对${p.running.total > 0 ? `（已核对 ${p.running.done.toLocaleString()} / ${p.running.total.toLocaleString()} 份副本）` : ''}，它读完之前到期的份数里有它正在读的` : p.dueCount > 0 ? `${p.dueCount.toLocaleString()} 份副本，${size(p.dueBytes)}：下一轮要读这么多` : '没有'],
            ['下一轮', p.running ? `这一轮结束之后至少隔 ${span(p.gap)}，进度见上面的“后台任务”` : p.nextAt == null ? '没有要定期检查的副本' : p.nextAt <= now ? '已经到期：常驻进程每分钟看一次，看到就开始（同组的检查类任务在进行时等它结束）' : `约 ${span(p.nextAt - now)}后（两轮之间至少隔 ${span(p.gap)}）`],
            ['上一轮', last == null ? '还没有做完过一轮' : `${span(Math.max(0, now - last.at))}前：无误 ${last.good.toLocaleString()}，损坏 ${last.corrupt.toLocaleString()}，丢失 ${last.missing.toLocaleString()}，接入不上 ${last.unreachable.toLocaleString()}（按副本计）${problems > 0 ? `；隔离了 ${last.quarantined.toLocaleString()} 份` : ''}`],
          ]}
        />
        {p.offlineDueCount > 0 && <span className="muted">{`离线的存储位置上另有 ${p.offlineDueCount.toLocaleString()} 份到期的副本，这一轮跳过，上线之后再查。`}</span>}
        {last && last.lostObjects > 0 && <Note kind="bad">{`上一轮发现 ${last.lostObjects.toLocaleString()} 个 object 没有好副本：它们的副本都损坏或丢失，这部分数据已无法找回，读到会失败。先确认元数据库完好（设置页的数据库自检），再做一次完整性检查，看清范围之后从备份找回。`}</Note>}
        {last && problems > last.quarantined && <span className="muted">{`上一轮发现的有问题的副本里，${(problems - last.quarantined).toLocaleString()} 份没有隔离（没有另一份好副本，或者所在的存储位置暂停了自动修复）。`}</span>}
        {(every !== 'off' || p.nextAt != null) && <Note kind="info">{CHECK_COST_NOTE}</Note>}
        {every === 'off' && <Note kind="warn">{`文件系统级设成了不定期检查：没有另设周期的存储位置都不定期检查。${CHECK_OFF_NOTE}`}</Note>}
        <span className="muted">一轮定期检查只看到期的副本，不算“上次检查”；它发现大量丢失时同样暂停对那个存储位置的自动修复，但不解除暂停（解除要整体检查或照常修复）。</span>
      </div>
    </Card>
  )
}

/** 设置文件系统级的定期检查周期：用内置默认、每几天、不定期检查。onSave 的 null 表示用内置默认。 */
export function PeriodicCheckDialog(p: { setting: CheckEvery | null; builtin: CheckEvery; busy?: boolean; error?: string; onCancel: () => void; onSave: (setting: CheckEvery | null) => void }) {
  const [mode, setMode] = useState<'builtin' | 'every' | 'off'>(p.setting == null ? 'builtin' : p.setting === 'off' ? 'off' : 'every')
  const [days, setDays] = useState<number | null>(checkEveryDays(p.setting ?? p.builtin))
  const name = useId()
  const valid = mode !== 'every' || (days != null && Number.isInteger(days) && days >= 1)
  const save = () => p.onSave(mode === 'builtin' ? null : mode === 'off' ? 'off' : daysToCheckEvery(days ?? 1))
  return (
    <Dialog
      title="设置定期检查"
      foot={
        <>
          <button type="button" className="btn" onClick={p.onCancel}>取消</button>
          <button type="button" className="btn primary" disabled={!valid || p.busy} onClick={save}>{p.busy ? '正在保存…' : '保存'}</button>
        </>
      }
    >
      <span className="muted">文件系统级的周期：副本最后核对之后过了这么久，下一轮定期检查就把它读出来核对。存储位置自己设了周期或不定期检查的，不受这里影响。</span>
      <div role="radiogroup" aria-label="文件系统级的定期检查周期">
        <label className="radio"><input type="radio" name={name} checked={mode === 'builtin'} onChange={() => setMode('builtin')} /><span>{`用内置默认（${checkEveryText(p.builtin)}）`}</span></label>
        <label className="radio"><input type="radio" name={name} checked={mode === 'every'} onChange={() => setMode('every')} /><span>按周期检查</span></label>
        {mode === 'every' && (
          <div className="row" style={{ alignItems: 'center', gap: 8, margin: '4px 0 8px 28px' }}>每<NumberBox label="周期（天）" width={72} min={1} value={days} onChange={setDays} />天</div>
        )}
        <label className="radio"><input type="radio" name={name} checked={mode === 'off'} onChange={() => setMode('off')} /><span>不定期检查</span></label>
      </div>
      {mode !== 'off' && <Note kind="info">{CHECK_COST_NOTE}</Note>}
      {mode === 'off' && <Note kind="warn">{CHECK_OFF_NOTE}</Note>}
      {p.error && <Note kind="bad">{p.error}</Note>}
    </Dialog>
  )
}

/**
 * 设置一种任务的限速：每秒最多读写多少 MiB，或者不限。限速按任务种类记在文件系统的设置里，
 * 以后的同种任务也按它；前台的读写不受限。onSave 的 null 是不限。
 */
export function TaskLimitDialog(p: { kindName: string; limit: number | null; busy?: boolean; error?: string; onCancel: () => void; onSave: (bytesPerSec: number | null) => void }) {
  const [limited, setLimited] = useState(p.limit != null)
  const [mib, setMib] = useState<number | null>(p.limit != null ? Math.max(1, Math.round(p.limit / MiB)) : 20)
  const name = useId()
  const valid = !limited || (mib != null && Number.isInteger(mib) && mib >= 1)
  return (
    <Dialog
      title={`${p.kindName}的限速`}
      foot={
        <>
          <button type="button" className="btn" onClick={p.onCancel}>取消</button>
          <button type="button" className="btn primary" disabled={!valid || p.busy} onClick={() => p.onSave(limited ? (mib ?? 1) * MiB : null)}>{p.busy ? '正在保存…' : '保存'}</button>
        </>
      }
    >
      <span className="muted">{`限速按任务种类记在文件系统的设置里：进行中的${p.kindName}马上按它读写，以后的${p.kindName}也一样，常驻进程重启后仍然有效。前台的读写（打开文件、上传、挂载）不受限。`}</span>
      <div role="radiogroup" aria-label={`${p.kindName}的限速`}>
        <label className="radio"><input type="radio" name={name} checked={!limited} onChange={() => setLimited(false)} /><span>不限速</span></label>
        <label className="radio"><input type="radio" name={name} checked={limited} onChange={() => setLimited(true)} /><span>限速</span></label>
        {limited && (
          <div className="row" style={{ alignItems: 'center', gap: 8, margin: '4px 0 8px 28px' }}>每秒最多<NumberBox label="每秒最多读写（MiB）" width={72} min={1} value={mib} onChange={setMib} />MiB</div>
        )}
      </div>
      <span className="muted">算的是这个任务从存储位置读出和写入的数据量（复制一份要先读后写，算两次）；按份停顿，一份很大时会先超出、再多停一会儿。</span>
      {p.error && <Note kind="bad">{p.error}</Note>}
    </Dialog>
  )
}

const MiB = 1024 * 1024

/** 后台事件最多列出这么多条。 */
const EVENTS_SHOWN = 12

const REFILL_TEXT: Record<QuarantinedCopy['refill'], string> = { done: '已在别处补齐', waiting: '等待补齐', blocked: '删除后才能补' }
const SHOWN = 20

/** 被隔离的副本：修复时隔离，不再算数；用户确认后删除。`copies` 可以只是一部分，`total` 是全部的合计。 */
function QuarantineCard({ copies, total, onDelete, onOpenFile }: { copies: QuarantinedCopy[]; total: QuarantineSummary; onDelete: (which: string[] | 'all') => void; onOpenFile: (path: string) => void }) {
  const [picked, setPicked] = useState<Set<string>>(new Set())
  const shown = copies.slice(0, SHOWN)
  // 删掉或别处删掉之后，选中的里面不在列表里的不算。
  const chosen = shown.filter((q) => picked.has(q.id)).map((q) => q.id)
  const toggle = (id: string, on: boolean) => setPicked((s) => { const t = new Set(s); if (on) t.add(id); else t.delete(id); return t })
  return (
    <Card title="被隔离的副本" right={<Chip kind="warn">{`${total.count.toLocaleString()} 份 · 占用 ${size(total.bytes)}`}</Chip>}>
      <div className="stack" style={{ gap: 12 }}>
        <span className="muted">修复时被隔离的损坏或丢失的副本：不再算数，读取不用，文件留在存储位置里供查看。确认没用了再删除，删除时文件交给待删除，过了宽限期删掉；丢失的副本没有文件，只删记录。所属的数据被回收时，被隔离的副本随之删除。</span>
        {total.blocked > 0 && (
          <Note kind="warn">{`其中 ${total.blocked.toLocaleString()} 份所属的 object 现在只能放在被隔离的副本所在的存储位置上，而同一个 object 在一个存储位置上只能有一个文件：删除被隔离的副本后才能在那里补一份，在那之前这些文件副本不足。`}</Note>
        )}
        <div className="table-wrap">
          <table>
            <thead><tr><th aria-label="选择" /><th>存储位置</th><th>文件</th><th>问题</th><th>占用</th><th>隔离于</th><th>补齐</th></tr></thead>
            <tbody>
              {shown.map((q) => (
                <tr key={q.id}>
                  <td><input type="checkbox" aria-label={`选择 ${q.file ?? `object ${q.objectId.slice(0, 6)}`} 在 ${q.location} 上的副本`} checked={picked.has(q.id)} onChange={(e) => toggle(q.id, e.target.checked)} /></td>
                  <td>{q.location}</td>
                  <td>
                    {q.file ? <a href="#file" onClick={(e) => { e.preventDefault(); onOpenFile(q.file!) }}>{q.file}</a> : <span className="muted">没有文件指向它</span>}
                    {q.fileCount > 1 && <span className="muted">{` 等 ${q.fileCount} 个文件`}</span>}
                    <span className="muted" style={{ display: 'block' }}>object <span className="mono">{q.objectId.slice(0, 6)}</span></span>
                  </td>
                  <td><Chip kind="bad">{q.reason === 'corrupt' ? '损坏' : '丢失'}</Chip></td>
                  <td>{q.bytes == null ? '—' : size(q.bytes)}</td>
                  <td>{dateTime(q.at)}</td>
                  <td><Chip kind={q.refill === 'done' ? 'ok' : q.refill === 'waiting' ? 'info' : 'warn'}>{REFILL_TEXT[q.refill]}</Chip></td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
        {total.count > shown.length && <span className="muted">{`还有 ${(total.count - shown.length).toLocaleString()} 份没有列出；“全部删除”会一起删除。`}</span>}
        <div className="row">
          <button type="button" className="btn danger" disabled={chosen.length === 0} onClick={() => onDelete(chosen)}>{chosen.length > 0 ? `删除选中的 ${chosen.length} 份` : '删除选中的'}</button>
          <button type="button" className="btn" onClick={() => onDelete('all')}>全部删除</button>
        </div>
      </div>
    </Card>
  )
}

/** 确认删除被隔离的副本：说明删了找不回来，丢失的副本删记录后放回不会自动认回。`summary` 是要删的那一批的合计。 */
export function DeleteQuarantinedDialog(p: { summary: QuarantineSummary; busy?: boolean; error?: string; onCancel: () => void; onConfirm: () => void }) {
  const { byLocation, bytes, missing, blocked } = p.summary
  return (
    <Dialog
      title={`删除 ${p.summary.count.toLocaleString()} 份被隔离的副本`}
      foot={
        <>
          <button type="button" className="btn" onClick={p.onCancel}>取消</button>
          <button type="button" className="btn danger-fill" disabled={p.busy} onClick={p.onConfirm}>{p.busy ? '正在删除…' : '删除'}</button>
        </>
      }
    >
      <Kv label={100} rows={[['在', byLocation.map((l) => `${l.location} ${l.count.toLocaleString()} 份`).join('、')], ['释放', size(bytes)]]} />
      <span className="muted">被隔离的副本已经不算数，删除不会让任何文件的副本变少。</span>
      <Note kind="warn">{'删除后文件交给待删除，过了宽限期删掉，之后找不回来。想先人工查看坏副本的，取消后到存储位置里看。'}</Note>
      {missing > 0 && <Note kind="info">{`其中 ${missing} 份是丢失的副本，只删记录：删除后把文件放回原处，也不会自动认回；只有调和往那个存储位置补这份数据时会核对放回的文件，内容对就沿用。`}</Note>}
      {blocked > 0 && <span className="muted">{`删除后，其中 ${blocked.toLocaleString()} 份所属的 object 会在同一个存储位置补一份新的。`}</span>}
      {p.error && <Note kind="bad">{p.error}</Note>}
    </Dialog>
  )
}

/** 用更短的宽限期执行回收：必须显式确认，并说明正在读取的文件会读失败。 */
export function ShortenGraceDialog(p: { graceMinutes: number; onCancel: () => void; onConfirm: (minutes: number) => void }) {
  const [minutes, setMinutes] = useState<number | null>(1)
  const [ok, setOk] = useState(false)
  const valid = minutes != null && minutes >= 0 && minutes < p.graceMinutes
  return (
    <Dialog
      title="用更短的宽限期回收"
      foot={
        <>
          <button type="button" className="btn" onClick={p.onCancel}>取消</button>
          <button type="button" className="btn danger-fill" disabled={!valid || !ok} onClick={() => minutes != null && p.onConfirm(minutes)}>确认回收</button>
        </>
      }
    >
      <span className="muted">{`现在的宽限期是 ${p.graceMinutes} 分钟。只对这一次回收生效，不改设置。`}</span>
      <div className="row" style={{ alignItems: 'center', gap: 8 }}>
        <span>这次用</span>
        <NumberBox label="这次用的宽限期（分钟）" width={72} min={0} value={minutes} onChange={setMinutes} />
        <span>分钟</span>
      </div>
      <Note kind="bad">宽限期内的旧数据可能还有读者在读。提前删掉，正在读这些数据的程序会读失败；重新打开文件后可以再读，不会丢数据。</Note>
      <Check label="我知道正在读的文件可能会读失败" checked={ok} onChange={setOk} />
    </Dialog>
  )
}

/** 恢复保护的卡片：为什么保护着、检查到哪一步了、还在等哪些存储位置、怎样结束。 */
function RecoveryHoldCard({ hold: h, now, checking, onCheck, onLift }: { hold: RecoveryHold; now: number; checking?: boolean; onCheck: ReactNode; onLift: () => void }) {
  const from = h.origin === 'snapshot' ? '快照' : '备份'
  return (
    <Card title="恢复保护" right={<Chip kind="warn">不删除文件、不移除副本</Chip>}>
      <div className="stack" style={{ gap: 10 }}>
        <span>{`元数据库在 ${dateTime(h.since)}（${span(Math.max(0, now - h.since))}前）从${from}恢复${h.dataAt != null ? `，快照取于 ${dateTime(h.dataAt)}` : ''}。那之后副本可能搬过家，它记着的不一定对：完整性检查查过全部存储位置之前，不回收、不淘汰缓存、不移除多余的副本、不删除被隔离的副本；读写和复制照常。`}</span>
        {h.checkedAt == null ? (
          <Note kind="info">{checking ? '正在检查，进度在下面的“后台任务”里。查过全部存储位置就自动解除。' : '恢复之后的检查还没有做完过。常驻进程会自己开始，被打断了会接着查，已经核对过的不重读；取消了的话过一小时再试，也可以现在检查。请先把所有的存储位置都接上。'}</Note>
        ) : (
          <Note kind="warn">
            <b>{`这些存储位置没有查全：${h.missing.join('、')}。`}</b>
            {`上次检查（${span(Math.max(0, now - h.checkedAt))}前）时它们没有接入、离线，或者有副本读不出来。${checking ? '现在正在再检查一次。' : '接上并上线之后会自己再检查一次。'}确定不等它们了，可以解除恢复保护。`}
          </Note>
        )}
        <div className="row">
          {!checking && onCheck}
          {h.checkedAt != null && <button type="button" className="btn" onClick={onLift}>不等它们，解除保护</button>}
        </div>
      </div>
    </Card>
  )
}

/** 确认解除恢复保护：说明之后会照常删除，没查全的存储位置上的东西元数据库不知道。 */
export function LiftRecoveryHoldDialog(p: { missing: string[]; busy?: boolean; error?: string; onCancel: () => void; onConfirm: () => void }) {
  return (
    <Dialog
      title="解除恢复保护"
      foot={
        <>
          <button type="button" className="btn" onClick={p.onCancel}>取消</button>
          <button type="button" className="btn danger-fill" disabled={p.busy} onClick={p.onConfirm}>{p.busy ? '正在解除…' : '解除'}</button>
        </>
      }
    >
      <span>{`不再等 ${p.missing.join('、')}，照常回收、淘汰缓存、移除多余的副本。`}</span>
      <Note kind="warn">如果有数据只在这些存储位置上（快照或备份之后搬过去的），元数据库不知道它在那里，相关的文件会读不出来；别处记着的旧副本也可能被当成多余的移除。能接上的话，先接上再检查一次。</Note>
      {p.error && <Note kind="bad">{p.error}</Note>}
    </Dialog>
  )
}
