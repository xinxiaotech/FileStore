import { graceText, pendingSizeText, pendingText, pendingWhenText, type PendingDelete, type PendingDeleteAt } from '../model/pendingDelete'
import { Dialog, Note } from './parts'

/** 存储位置详情里的一块：这里有多少旧数据等着删、什么时候删。held：恢复后保护期间不删。 */
export function PendingHere(p: { pending: PendingDelete; offline: boolean; graceMs: number; held: boolean; now: number; onDeleteNow: () => void }) {
  return (
    <div>
      <div className="label">等待删除的旧数据</div>
      <div>{p.held ? `${p.pending.count.toLocaleString()} 份，恢复后保护解除之后才删` : pendingText(p.pending, p.now, p.offline)}</div>
      {p.pending.problem && <Note kind="warn">{p.pending.problem.text}。</Note>}
      <div className="muted" style={{ marginTop: 4 }}>{graceText(p.graceMs)}</div>
      {!p.held && !p.offline && <div style={{ marginTop: 8 }}><button type="button" className="btn small" onClick={p.onDeleteNow}>现在就删…</button></div>}
    </div>
  )
}

/** 任务页的表：每个存储位置一行。 */
export function PendingTable(p: { rows: PendingDeleteAt[]; held: boolean; now: number }) {
  return (
    <div className="table-wrap">
      <table className="narrow" style={{ minWidth: 0 }}>
        <thead><tr><th>存储位置</th><th className="num">份数</th><th>大小</th><th>什么时候</th></tr></thead>
        <tbody>
          {p.rows.map((r) => (
            <tr key={r.locationId}>
              <td>{r.location}</td>
              <td className="num" data-label="份数">{r.count.toLocaleString()}</td>
              <td data-label="大小">{pendingSizeText(r).replace(/^共 /, '')}</td>
              <td data-label="什么时候">{p.held ? '恢复后保护解除之后' : r.problem ? `${pendingWhenText(r, p.now, r.offline)}。${r.problem.text}` : pendingWhenText(r, p.now, r.offline)}</td>
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  )
}

/** 不等宽限期，现在就删：说清会影响谁。location 不给时是全部在线的存储位置。 */
export function DeleteNowDialog(p: { location?: string; count: number; busy?: boolean; error?: string; onCancel: () => void; onConfirm: () => void }) {
  return (
    <Dialog
      title="现在就删旧数据"
      foot={
        <>
          <button type="button" className="btn" onClick={p.onCancel}>取消</button>
          <button type="button" className="btn danger-fill" disabled={p.busy} onClick={p.onConfirm}>{p.busy ? '正在开始…' : '现在就删'}</button>
        </>
      }
    >
      <span>{`${p.location ? `“${p.location}”上` : '在线的存储位置上'}等待删除的 ${p.count.toLocaleString()} 份旧数据不再等宽限期，马上删，空间随之腾出来。`}</span>
      <Note kind="warn">正在读这些旧数据的程序可能读到错误，再读一次就好。现在没有程序在读文件时，可以放心删。</Note>
      <span className="muted">只删已经没有用的：现有的文件、正在写入和复制的数据、等别的存储位置上线才能确认的副本都不受影响。</span>
      {p.error && <Note kind="bad">{p.error}</Note>}
    </Dialog>
  )
}
