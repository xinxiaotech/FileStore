import { useId, useState } from 'react'
import { size, span } from '../format'
import type { BoostLevel, TasksData } from '../model/tasks'
import { Bar, Card, Check, Chip, Dialog, Kv, Note, NumberBox, PageHead, Pending } from './parts'

export interface TasksViewProps {
  data: TasksData
  now: number
  onTask: (id: string, action: 'pause' | 'limit') => void
  onPauseAll: () => void
  onMaintain: (what: 'replan' | 'compact' | 'reclaim' | 'shorten-grace' | 'check' | 'check-repair' | 'orphans') => void
  onBoost: (level: BoostLevel) => void
  /** 打开一个文件的详情（受影响的文件）。 */
  onOpenFile: (path: string) => void
}

const LEVELS: { id: BoostLevel; name: string; desc: string }[] = [
  { id: 'none', name: '关闭', desc: '正常写入：程序得知写好时，数据已经存到盘上' },
  { id: 'delay', name: '延迟落盘', desc: '程序得知写好时数据可能还在内存里，后台成批存到盘上。崩溃或断电后回到较早的一致状态，丢最近一段写入' },
  { id: 'memory', name: '纯内存', desc: '不落盘，进程退出即丢；只适合可重新生成的数据' },
]

export function TasksView({ data: d, now, onTask, onPauseAll, onMaintain, onBoost, onOpenFile }: TasksViewProps) {
  const c = d.check
  const boostName = useId()
  return (
    <div className="fs">
      <PageHead title="任务与维护" lead="后台任务在这里看进度；耗时操作都能中断、重启，重复执行不会出错。">
        <Pending state="待决定">是否能手动触发</Pending>
        <button type="button" className="btn" onClick={() => onMaintain('replan')}>重新规划</button>
        <button type="button" className="btn" onClick={() => onMaintain('compact')}>整理</button>
      </PageHead>
      <div className="stack">
        <Card title="后台任务" right={<span className="row" style={{ gap: 8 }}><Pending state="待设计">队列、暂停、限速</Pending><button type="button" className="btn small" onClick={onPauseAll} disabled={!d.running.length}>全部暂停</button></span>}>
          {d.running.map((t) => (
            <div className="progress-row" key={t.id}>
              <div><div style={{ fontWeight: 600 }}>{t.name}</div><span className="muted">{t.desc}</span></div>
              <div><Bar percent={t.percent} /><div className="muted" style={{ marginTop: 6 }}>{t.paused ? '已暂停' : t.state}</div></div>
              <div className="row" style={{ gap: 6 }}>
                <button type="button" className="btn small" onClick={() => onTask(t.id, 'pause')}>{t.paused ? '继续' : '暂停'}</button>
                <button type="button" className="btn small" onClick={() => onTask(t.id, 'limit')}>限速</button>
              </div>
            </div>
          ))}
          <div className="row" style={{ paddingTop: 12 }}>
            {d.idle.map((i) => <Chip key={i} kind="mute">{i}</Chip>)}
            {d.queued > 0 && <span className="muted">队列还有 {d.queued} 项排队</span>}
            {d.running.length === 0 && d.queued === 0 && <span className="muted">现在没有进行中的任务。</span>}
          </div>
        </Card>
        <div className="grid2">
          <Card title="回收" right={<Chip kind="info">默认只预览</Chip>}>
            <div className="stack" style={{ gap: 12 }}>
              <span className="muted">
                {`只清理已到期的旧数据。不再用的数据会多留 ${d.reclaim.graceMinutes} 分钟（宽限期），免得正在读的程序读到一半失败；正在写入和复制的数据有 ${d.reclaim.leaseMinutes} 分钟的租约保护。默认只预览，不删除。`}
              </span>
              <table style={{ minWidth: 0 }}>
                <thead><tr><th>类别</th><th>已到期</th><th>可释放</th><th>未到期（排除）</th></tr></thead>
                <tbody>{d.reclaim.rows.map((r) => <tr key={r.what}><td>{r.what}</td><td>{r.itemCount.toLocaleString()}</td><td>{size(r.bytes)}</td><td>{r.notDue.toLocaleString()}</td></tr>)}</tbody>
              </table>
              {d.running.length > 0 && (
                <Note kind="warn">{`现在有任务在跑（${d.running.map((t) => t.name).join('、')}）。执行回收前最好等它们结束；它们登记的数据还在租约内，不会被删。`}</Note>
              )}
              {d.reclaim.blocked && <Note kind="warn"><b>{d.reclaim.blocked.location} 离线</b>：其上的 {d.reclaim.blocked.itemCount} 项待删除要等它上线后才能处理。</Note>}
              <div className="row">
                <button type="button" className="btn primary" onClick={() => onMaintain('reclaim')}>执行已到期的回收</button>
                <button type="button" className="btn" onClick={() => onMaintain('shorten-grace')}>缩短宽限期</button>
              </div>
            </div>
          </Card>
          <Card title="完整性检查" right={<Chip kind={c.lostObjects > 0 ? 'bad' : c.corrupt + c.missing > 0 ? 'warn' : 'mute'}>{(c.at ? `上次 ${span(now - c.at)}前` : '从未检查') + (c.lostObjects > 0 ? ' · 有数据读不到' : c.corrupt + c.missing > 0 ? ' · 有副本要修复' : '')}</Chip>}>
            <div className="stack" style={{ gap: 12 }}>
              <span className="muted">逐个副本读出并核对大小和校验和。接入不上的副本只计数，不下结论。</span>
              <div className="grid4">
                {([['无误', c.good], ['损坏', c.corrupt], ['丢失', c.missing], ['接入不上', c.unreachable]] as const).map(([k, v]) => (
                  <div key={k}><div className="muted">{k}</div><div className="big">{v.toLocaleString()}</div></div>
                ))}
              </div>
              <span className="muted">上面按副本计。</span>
              {c.lostObjects > 0 && (
                <Note kind="bad">
                  <b>{c.lostObjects} 个 object 没有好副本</b>：它们的副本都损坏或丢失，也没有接入不上的，这部分数据已无法找回，读到会失败。先确认元数据库完好（设置页的数据库自检），再从备份找回下面这些文件、重新上传覆盖它们。
                  <ul className="note-list">{c.lostFiles.map((f) => <li key={f}><a href="#file" onClick={(e) => { e.preventDefault(); onOpenFile(f) }}>{f}</a></li>)}</ul>
                </Note>
              )}
              {c.repairable > 0 && <Note kind="info">{c.repairable} 份损坏或丢失的副本可以修复（它们的 object 另有一份好副本）：移除坏副本的记录、文件交给待删除，再由调和器补回。</Note>}
              {c.unreachable > 0 && <Note kind="warn">{`${c.unreachable.toLocaleString()} 个副本接入不上（在 ${c.unreachableLocations.join('、')} 上），没核对。等它们能访问后再查。`}</Note>}
              <div className="row">
                <button type="button" className="btn primary" onClick={() => onMaintain('check')}>检查</button>
                <button type="button" className="btn" onClick={() => onMaintain('check-repair')}>检查并修复</button>
              </div>
            </div>
          </Card>
        </div>
        <div className="grid2">
          <Card title="加速模式" right={<Pending state="待决定">范围、时限与未落盘上限</Pending>}>
            <div className="stack" style={{ gap: 12 }}>
              <Note kind="warn">临时放松持久性，换取小文件批量写入的速度（解压、编译、批量导入）。默认关闭，随时可关；关闭时先把未落盘的数据落盘并报告结果。</Note>
              <div role="radiogroup" aria-label="加速模式">
                {LEVELS.map((l) => (
                  <label className="radio" key={l.id}>
                    <input type="radio" name={boostName} checked={d.boost.level === l.id} onChange={() => onBoost(l.id)} />
                    <span><b>{l.name}</b><br /><span className="muted">{l.desc}</span></span>
                  </label>
                ))}
              </div>
              <Kv label={100} rows={[['范围', d.boost.scope ?? <Pending state="待决定" key="s">按挂载、按进程还是按目录</Pending>], ['时限', d.boost.timeLimit], ['未落盘上限', d.boost.cap]]} />
              <div className="row">
                <Chip kind={d.boost.dirtyBytes ? 'warn' : 'mute'}>{`当前未落盘 ${size(d.boost.dirtyBytes)}`}</Chip>
                <Chip kind="mute">{`最长窗口 ${d.boost.window}`}</Chip>
              </div>
            </div>
          </Card>
          <Card title="孤儿与一致性检查" right={<Pending state="待设计" />}>
            <div className="stack" style={{ gap: 12 }}>
              <span className="muted">发现元数据之外的问题：存储位置里有 object 而元数据没有记录；记录指向不存在的 blob；没有任何记录引用的 blob。</span>
              <table style={{ minWidth: 0 }}>
                <thead><tr><th>类型</th><th>发现</th><th>处理</th></tr></thead>
                <tbody>{d.orphans.map((o) => <tr key={o.kind}><td>{o.kind}</td><td>{o.found ?? '—'}</td><td>{o.handling}</td></tr>)}</tbody>
              </table>
              <div><button type="button" className="btn" onClick={() => onMaintain('orphans')}>检查</button></div>
            </div>
          </Card>
        </div>
      </div>
    </div>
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
